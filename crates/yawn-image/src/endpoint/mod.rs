mod codec;
mod config;
mod store;

use axum::body::Body;
use axum::extract::{Query, State as Extract};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use codec::Out;
use config::Config;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use store::{Meta, Store, hash, now};
use tokio::sync::{OnceCell, Semaphore};
use yawn::http::Cache;
use yawn::server::axum;

const MAX_SOURCE: usize = 64 << 20;

#[derive(Debug, Clone)]
enum Fail {
    Bad(String),
    Missing,
    Upstream(String),
    Broken(String),
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        let (status, text) = match self {
            Fail::Bad(t) => (StatusCode::BAD_REQUEST, t),
            Fail::Missing => (StatusCode::NOT_FOUND, "no such image".into()),
            Fail::Upstream(t) => (StatusCode::BAD_GATEWAY, t),
            Fail::Broken(t) => (StatusCode::UNPROCESSABLE_ENTITY, t),
        };
        (status, [(header::CACHE_CONTROL, "no-store")], text).into_response()
    }
}

type Done = Arc<(Meta, Vec<u8>)>;
type Flights = Mutex<HashMap<String, Arc<OnceCell<Result<Done, Fail>>>>>;

struct State {
    config: Config,
    store: Store,
    flights: Flights,
    workers: Semaphore,
    blurring: Mutex<HashSet<String>>,
}

static STATE: OnceLock<Arc<State>> = OnceLock::new();

impl State {
    fn new(config: Config) -> Arc<State> {
        let workers = std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1));
        let store = Store::open(config.cache_dir.clone(), config.cache_size);
        Arc::new(State {
            config,
            store,
            flights: Mutex::new(HashMap::new()),
            workers: Semaphore::new(workers),
            blurring: Mutex::new(HashSet::new()),
        })
    }

    async fn flight<F: Future<Output = Result<Done, Fail>>>(
        &self,
        key: &str,
        f: F,
    ) -> Result<Done, Fail> {
        let cell = self
            .flights
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(OnceCell::new()))
            .clone();
        let result = cell.get_or_init(|| f).await.clone();
        let mut flights = self.flights.lock().unwrap_or_else(|e| e.into_inner());
        if flights.get(key).is_some_and(|c| Arc::ptr_eq(c, &cell)) {
            flights.remove(key);
        }
        result
    }

    /// The file of `assets/` a source URL stands for
    fn local(&self, source: &str) -> Option<PathBuf> {
        if !source.starts_with("/assets/") {
            return None;
        }
        let served = yawn::assets::resolve(source);
        let rel = served.strip_prefix("/assets/")?;
        let rel = rel.split(['?', '#']).next()?;
        let mut path = self.config.assets.clone();
        for part in rel.split('/') {
            if part.is_empty() || part == ".." || part == "." || part.contains(['\\', ':']) {
                return None;
            }
            path.push(part);
        }
        Some(path)
    }

    fn local_fingerprint(&self, source: &str) -> Result<Option<String>, Fail> {
        if !source.starts_with("/assets/") {
            return Ok(None);
        }
        let path = self.local(source).ok_or_else(|| Fail::Bad("not a file of assets".into()))?;
        let meta = std::fs::metadata(&path).map_err(|_| Fail::Missing)?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        Ok(Some(format!("{modified}-{}", meta.len())))
    }

    async fn load(&self, source: &str, tags: &[String]) -> Result<Loaded, Fail> {
        if source.starts_with("/assets/") {
            let path =
                self.local(source).ok_or_else(|| Fail::Bad("not a file of assets".into()))?;
            let bytes = tokio::fs::read(&path).await.map_err(|_| Fail::Missing)?;
            let fingerprint = self.local_fingerprint(source)?.unwrap_or_default();
            return Ok(Loaded { bytes, fingerprint, max_age: None });
        }
        if !self.config.allows(source) {
            return Err(Fail::Bad("this URL is not in [images] remote".into()));
        }
        let mut request = yawn::http::get(source)
            .header("accept", "image/*")
            .timeout(Duration::from_secs(20))
            // a redirect would lead past [images] remote
            .follow_redirects(false)
            .cache(Cache::upstream().fallback(self.config.min_ttl));
        for t in tags {
            request = request.tag(t);
        }
        let response = request.send().await.map_err(|e| Fail::Upstream(e.to_string()))?;
        match response.status() {
            404 | 410 => return Err(Fail::Missing),
            _ if !response.ok() => {
                return Err(Fail::Upstream(format!("the source answered {}", response.status())));
            }
            _ => {}
        }
        if response.bytes().len() > MAX_SOURCE {
            return Err(Fail::Upstream("the source is too large".into()));
        }
        let max_age = response.header("cache-control").and_then(max_age);
        let bytes = response.bytes().to_vec();
        let fingerprint = {
            use sha2::{Digest, Sha256};
            Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect()
        };
        Ok(Loaded { bytes, fingerprint, max_age })
    }

    fn fresh_for(&self, max_age: Option<Duration>) -> u64 {
        self.config.min_ttl.as_secs().max(max_age.map_or(0, |d| d.as_secs()))
    }

    async fn make(&self, key: &str, v: &Variant) -> Result<Done, Fail> {
        let loaded = self.load(&v.source, &v.tags).await?;
        if let Some((mut meta, bytes)) = self.store.get(key).await
            && meta.fingerprint == loaded.fingerprint
        {
            meta.created = now();
            meta.fresh = self.fresh_for(loaded.max_age);
            meta.outdated = false;
            meta.tags = v.tags.clone();
            self.store.update(key, |m| *m = meta.clone());
            return Ok(Arc::new((meta, bytes)));
        }
        let _permit = self.workers.acquire().await.map_err(|e| Fail::Broken(e.to_string()))?;
        let (width, quality, out) = (v.width, v.quality, v.out);
        let source = loaded.bytes;
        let made = tokio::task::spawn_blocking(move || codec::make(&source, width, quality, out))
            .await
            .map_err(|e| Fail::Broken(e.to_string()))?
            .map_err(Fail::Broken)?;
        let meta = Meta {
            mime: made.mime.to_string(),
            etag: format!("\"{}\"", &hash(&[key, &now().to_string()])[..16]),
            created: now(),
            fresh: self.fresh_for(loaded.max_age),
            last_used: now(),
            len: made.bytes.len() as u64,
            source: v.source.clone(),
            fingerprint: loaded.fingerprint,
            tags: v.tags.clone(),
            outdated: false,
        };
        self.store.put(key, meta.clone(), &made.bytes);
        Ok(Arc::new((meta, made.bytes)))
    }
}

struct Loaded {
    bytes: Vec<u8>,
    fingerprint: String,
    max_age: Option<Duration>,
}

fn max_age(cache_control: &str) -> Option<Duration> {
    let mut found = None;
    for part in cache_control.split(',') {
        let part = part.trim().to_ascii_lowercase();
        if let Some(v) = part.strip_prefix("s-maxage=").or_else(|| part.strip_prefix("max-age="))
            && let Ok(n) = v.trim_matches('"').parse::<u64>()
        {
            found = Some(Duration::from_secs(n));
        }
    }
    found
}

struct Variant {
    source: String,
    width: u32,
    quality: u8,
    out: Out,
    tags: Vec<String>,
}

#[derive(Deserialize)]
struct Params {
    url: String,
    w: u32,
    q: Option<u8>,
    tag: Option<String>,
}

fn respond(
    meta: &Meta,
    bytes: Vec<u8>,
    request: &HeaderMap,
    how: &'static str,
    swr: u64,
) -> Response {
    let mut headers = HeaderMap::new();
    let mut put = |name: header::HeaderName, value: String| {
        if let Ok(v) = HeaderValue::from_str(&value) {
            headers.insert(name, v);
        }
    };
    put(header::CONTENT_TYPE, meta.mime.clone());
    put(header::ETAG, meta.etag.clone());
    put(header::VARY, "Accept".into());
    put(
        header::CACHE_CONTROL,
        format!("public, max-age={}, stale-while-revalidate={swr}", meta.remaining()),
    );
    put(header::X_CONTENT_TYPE_OPTIONS, "nosniff".into());
    put(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; img-src data:; style-src 'unsafe-inline'; sandbox".into(),
    );
    put(header::HeaderName::from_static("x-yawn-image"), how.into());
    let matches = request
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == meta.etag));
    if matches {
        return (StatusCode::NOT_MODIFIED, headers).into_response();
    }
    (StatusCode::OK, headers, Body::from(bytes)).into_response()
}

async fn handle(
    Extract(state): Extract<Arc<State>>,
    Query(p): Query<Params>,
    request: HeaderMap,
) -> Response {
    match serve(&state, p, &request).await {
        Ok(r) => r,
        Err(f) => f.into_response(),
    }
}

async fn serve(state: &Arc<State>, p: Params, request: &HeaderMap) -> Result<Response, Fail> {
    let config = &state.config;
    if !config.widths.contains(&p.w) {
        return Err(Fail::Bad(format!("width {} is not in [images] widths", p.w)));
    }
    let quality = p.q.unwrap_or_else(|| config.quality());
    if !config.qualities.contains(&quality) {
        return Err(Fail::Bad(format!("quality {quality} is not in [images] quality")));
    }
    if !p.url.starts_with("/assets/") && !config.allows(&p.url) {
        return Err(Fail::Bad("this URL is not in [images] remote".into()));
    }
    let tags: Vec<String> = p
        .tag
        .iter()
        .flat_map(|t| t.split(','))
        .map(str::trim)
        .filter(|t| !t.is_empty() && t.len() <= 64)
        .take(8)
        .map(String::from)
        .collect();
    let accept = request.get(header::ACCEPT).and_then(|v| v.to_str().ok()).unwrap_or("");
    let out = codec::negotiate(accept, &config.formats);
    let variant = Variant { source: p.url, width: p.w, quality, out, tags };
    let key = hash(&["v2", &variant.source, &p.w.to_string(), &quality.to_string(), out.label()]);
    let swr = config.min_ttl.as_secs();
    let local = state.local_fingerprint(&variant.source)?;
    if let Some((meta, bytes)) = state.store.get(&key).await
        && local.as_ref().is_none_or(|f| *f == meta.fingerprint)
    {
        state.store.touch(&key);
        if meta.is_fresh() {
            return Ok(respond(&meta, bytes, request, "hit", swr));
        }
        let (state, key) = (state.clone(), key.clone());
        tokio::spawn(async move {
            let (s, k) = (state.clone(), key.clone());
            let _ = state.flight(&key, async move { s.make(&k, &variant).await }).await;
        });
        return Ok(respond(&meta, bytes, request, "stale", swr));
    }
    let done = state.flight(&key, state.make(&key, &variant)).await?;
    Ok(respond(&done.0, done.1.clone(), request, "miss", swr))
}

fn blur_key(source: &str, fingerprint: &str) -> String {
    format!("blur-{}", &hash(&["blur2", source, fingerprint])[..32])
}

fn store_blur(state: &State, key: &str, source: &str, fingerprint: &str, data: &str) {
    state.store.put(
        key,
        Meta {
            mime: "text/plain".into(),
            etag: String::new(),
            created: now(),
            fresh: u64::MAX / 4,
            last_used: now(),
            len: 0,
            source: source.to_string(),
            fingerprint: fingerprint.to_string(),
            tags: Vec::new(),
            outdated: false,
        },
        data.as_bytes(),
    );
}

/// The small copy of a source for the page to show until the image has loaded. For a file of
/// `assets/` it is made at once; for another server the source is fetched in the background and the
/// copy is in the pages after that.
pub(crate) fn blur(source: &str) -> Option<String> {
    let state = STATE.get()?;
    if source.starts_with("/assets/") {
        let fingerprint = state.local_fingerprint(source).ok()??;
        let key = blur_key(source, &fingerprint);
        if let Some(bytes) = state.store.peek(&key) {
            return String::from_utf8(bytes).ok();
        }
        let bytes = std::fs::read(state.local(source)?).ok()?;
        let data = codec::blur(&bytes).ok()?;
        store_blur(state, &key, source, &fingerprint, &data);
        return Some(data);
    }
    let key = blur_key(source, "");
    if let Some(bytes) = state.store.peek(&key) {
        return String::from_utf8(bytes).ok();
    }
    if !state.config.allows(source) {
        return None;
    }
    let handle = tokio::runtime::Handle::try_current().ok()?;
    if !state.blurring.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone()) {
        return None;
    }
    let (state, source) = (state.clone(), source.to_string());
    handle.spawn(async move {
        if let Ok(loaded) = state.load(&source, &[]).await
            && let Ok(Ok(data)) =
                tokio::task::spawn_blocking(move || codec::blur(&loaded.bytes)).await
        {
            store_blur(&state, &key, &source, "", &data);
        }
        state.blurring.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
    });
    None
}

pub(crate) fn settings() -> crate::layout::Settings {
    STATE.get().map(|s| s.config.settings()).unwrap_or_default()
}

fn router_with(state: Arc<State>) -> axum::Router {
    axum::Router::new().route(crate::layout::ENDPOINT, axum::routing::get(handle)).with_state(state)
}

/// The route of the images: `/_yawn/image`. What it may fetch and send is set in the `[images]`
/// section of `Yawn.toml`.
pub fn router() -> axum::Router {
    let serve = yawn::server::ServeConfig::from_env().unwrap_or_else(|e| panic!("yawn-image: {e}"));
    let assets = match (&serve.public, serve.dev) {
        (Some(public), false) => public.join("assets"),
        _ => serve.assets.clone(),
    };
    let config = Config::new(&serve.project, serve.root.clone(), assets)
        .unwrap_or_else(|e| panic!("yawn-image: {e}"));
    let state = State::new(config);
    let _ = STATE.set(state.clone());
    let state = STATE.get().cloned().unwrap_or(state);
    let observed = state.clone();
    yawn::http::cache::observe_tags(move |tag, expired| observed.store.on_tag(tag, expired));
    router_with(state)
}

#[cfg(test)]
mod tests;
