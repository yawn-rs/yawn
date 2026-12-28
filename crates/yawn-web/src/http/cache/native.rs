use super::super::{Cache, Error, Method, RequestBuilder, Response, send as upstream};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;

const DEFAULT_LIMIT: usize = 64 * 1024 * 1024;

type Shared = Option<Result<Response, Error>>;

struct Entry {
    response: Response,
    stored: Instant,
    cache: Cache,
    tags: Vec<String>,
    outdated: bool,
    refreshing: bool,
    size: usize,
}

/// A fetch under way. One whose tag expires is taken out of the store, so that nothing it brings
/// is kept
struct Running {
    tags: Vec<String>,
    outdated: bool,
}

struct Store {
    entries: HashMap<String, Entry>,
    /// The fetches that requests for a key wait for
    inflight: HashMap<String, (u64, watch::Receiver<Shared>)>,
    running: HashMap<u64, Running>,
    last: u64,
    bytes: usize,
    limit: usize,
}

fn store() -> std::sync::MutexGuard<'static, Store> {
    static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
    STORE
        .get_or_init(|| {
            Mutex::new(Store {
                entries: HashMap::new(),
                inflight: HashMap::new(),
                running: HashMap::new(),
                last: 0,
                bytes: 0,
                limit: DEFAULT_LIMIT,
            })
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

impl Store {
    fn remove(&mut self, key: &str) {
        if let Some(e) = self.entries.remove(key) {
            self.bytes -= e.size;
        }
    }

    fn start(&mut self, tags: &[String]) -> u64 {
        self.last += 1;
        self.running.insert(self.last, Running { tags: tags.to_vec(), outdated: false });
        self.last
    }

    fn insert(&mut self, key: String, response: Response, cache: Cache, tags: Vec<String>) {
        let size = response.body.len()
            + response.headers.iter().map(|(n, v)| n.len() + v.len()).sum::<usize>()
            + key.len();
        self.remove(&key);
        if size > self.limit {
            return;
        }
        self.bytes += size;
        let entry = Entry {
            response,
            stored: Instant::now(),
            cache,
            tags,
            outdated: false,
            refreshing: false,
            size,
        };
        self.entries.insert(key, entry);
        while self.bytes > self.limit {
            let now = Instant::now();
            let victim = self
                .entries
                .iter()
                .min_by_key(|(_, e)| {
                    let kept = e.cache.fresh + e.cache.stale;
                    (now.duration_since(e.stored) < kept, e.stored)
                })
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => self.remove(&k),
                None => break,
            }
        }
    }
}

type Observer = Box<dyn Fn(&str, bool) + Send + Sync>;

fn observers() -> &'static Mutex<Vec<Observer>> {
    static OBSERVERS: OnceLock<Mutex<Vec<Observer>>> = OnceLock::new();
    OBSERVERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Calls `f(tag, expired)` whenever [`revalidate_tag`] (`expired` is false) or [`expire_tag`] (true)
/// is called, so that what is kept somewhere else than in this cache can follow
pub fn observe_tags(f: impl Fn(&str, bool) + Send + Sync + 'static) {
    observers().lock().unwrap_or_else(|e| e.into_inner()).push(Box::new(f));
}

fn notify(tag: &str, expired: bool) {
    for f in observers().lock().unwrap_or_else(|e| e.into_inner()).iter() {
        f(tag, expired);
    }
}

/// The next request for an answer with this tag gets the old answer at once, and a new one is
/// fetched in the background. Reaches only the cache of this process.
pub fn revalidate_tag(tag: &str) {
    notify(tag, false);
    let mut s = store();
    for e in s.entries.values_mut() {
        if e.tags.iter().any(|t| t == tag) {
            e.outdated = true;
        }
    }
    for r in s.running.values_mut() {
        if r.tags.iter().any(|t| t == tag) {
            r.outdated = true;
        }
    }
}

/// The next request for an answer with this tag waits for a new one. Reaches only the cache of this
/// process.
pub fn expire_tag(tag: &str) {
    notify(tag, true);
    let mut s = store();
    let keys: Vec<String> = s
        .entries
        .iter()
        .filter(|(_, e)| e.tags.iter().any(|t| t == tag))
        .map(|(k, _)| k.clone())
        .collect();
    for k in keys {
        s.remove(&k);
    }
    s.running.retain(|_, r| !r.tags.iter().any(|t| t == tag));
    // a request that comes now does not wait for what was asked for before
    let Store { inflight, running, .. } = &mut *s;
    inflight.retain(|_, (id, _)| running.contains_key(id));
}

/// Drops every answer
pub fn clear() {
    let mut s = store();
    s.entries.clear();
    s.inflight.clear();
    s.running.clear();
    s.bytes = 0;
}

/// The most bytes of answers the cache keeps (64 MiB until this is called). When it is full the
/// answers that are no longer fresh go first, then the oldest.
pub fn set_limit(bytes: usize) {
    let mut s = store();
    s.limit = bytes;
    while s.bytes > s.limit {
        let Some(k) = s.entries.iter().min_by_key(|(_, e)| e.stored).map(|(k, _)| k.clone()) else {
            break;
        };
        s.remove(&k);
    }
}

fn key_of(req: &RequestBuilder) -> String {
    let mut headers: Vec<String> = req
        .headers
        .iter()
        .filter(|(n, _)| !n.eq_ignore_ascii_case("user-agent"))
        .map(|(n, v)| format!("{}:{v}", n.to_ascii_lowercase()))
        .collect();
    headers.sort();
    // an answer from the end of a redirect is none for a request that must not follow one
    let followed = if req.redirects { "" } else { " no-redirect" };
    format!("{} {}{followed}\n{}", req.method.as_str(), req.url, headers.join("\n"))
}

fn cacheable(req: &RequestBuilder, cache: &Cache) -> bool {
    matches!(req.method, Method::Get | Method::Head)
        && (cache.authorized
            || !req.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("authorization")))
}

/// Drops what is kept under `key`
#[cfg(feature = "server")]
pub(super) fn forget(key: &str) {
    store().remove(key);
}

fn storable(res: &Response) -> bool {
    // a part of a body is not the body
    res.ok() && res.status != 206 && res.header("set-cookie").is_none()
}

/// A status that says the upstream could not answer now, not that what it answered before is gone
fn passing(status: u16) -> bool {
    status >= 500 || matches!(status, 304 | 408 | 429)
}

fn seconds(value: &str) -> Option<Duration> {
    value.trim().trim_matches('"').parse::<u64>().ok().map(Duration::from_secs)
}

/// What to keep an answer by: `cache` as it is, or what the `Cache-Control` of the answer says
fn resolve(cache: &Cache, res: &Response) -> Option<Cache> {
    if !cache.upstream {
        return Some(cache.clone());
    }
    let (mut max, mut shared, mut swr) = (None, None, Duration::ZERO);
    for directive in res.header("cache-control").unwrap_or("").split(',') {
        let directive = directive.trim().to_ascii_lowercase();
        let (name, value) = directive.split_once('=').unwrap_or((directive.as_str(), ""));
        match name {
            "no-store" | "no-cache" | "private" => return None,
            "max-age" => max = seconds(value),
            "s-maxage" => shared = seconds(value),
            "stale-while-revalidate" => swr = seconds(value).unwrap_or_default(),
            _ => {}
        }
    }
    let age = res.header("age").and_then(seconds).unwrap_or_default();
    let kept = match shared.or(max) {
        Some(fresh) => Cache {
            fresh: fresh.saturating_sub(age),
            stale: swr,
            upstream: false,
            fallback: None,
            ..cache.clone()
        },
        None => Cache { fresh: cache.fallback?, upstream: false, fallback: None, ..cache.clone() },
    };
    (kept.fresh + kept.stale > Duration::ZERO).then_some(kept)
}

/// One fetch of a key, until it is dropped: with its answer, or by a panic on the way to one
struct Flight {
    key: String,
    id: u64,
}

impl Drop for Flight {
    fn drop(&mut self) {
        let mut s = store();
        if s.inflight.get(&self.key).is_some_and(|(id, _)| *id == self.id) {
            s.inflight.remove(&self.key);
        }
        if s.running.remove(&self.id).is_some()
            && let Some(e) = s.entries.get_mut(&self.key)
        {
            e.refreshing = false;
        }
    }
}

enum Plan {
    Fresh(Response),
    Stale(Response, Option<Flight>),
    Wait(watch::Receiver<Shared>, Option<(watch::Sender<Shared>, Flight)>),
}

fn plan(key: &str, tags: &[String]) -> Plan {
    let mut s = store();
    let now = Instant::now();
    if let Some(e) = s.entries.get_mut(key) {
        let age = now.duration_since(e.stored);
        if !e.outdated && age < e.cache.fresh {
            return Plan::Fresh(e.response.clone());
        }
        if e.outdated || age < e.cache.fresh + e.cache.stale {
            let start = !e.refreshing;
            e.refreshing = true;
            let response = e.response.clone();
            let flight = start.then(|| Flight { key: key.to_string(), id: s.start(tags) });
            return Plan::Stale(response, flight);
        }
        s.remove(key);
    }
    if let Some((_, rx)) = s.inflight.get(key) {
        return Plan::Wait(rx.clone(), None);
    }
    let (tx, rx) = watch::channel(None);
    let id = s.start(tags);
    s.inflight.insert(key.to_string(), (id, rx.clone()));
    Plan::Wait(rx, Some((tx, Flight { key: key.to_string(), id })))
}

async fn fetch<Fut>(
    flight: Flight,
    cache: Cache,
    tags: Vec<String>,
    work: Fut,
) -> Result<Response, Error>
where
    Fut: std::future::Future<Output = Result<Response, Error>>,
{
    let result = work.await;
    let key = &flight.key;
    let mut s = store();
    // not there when its tag expired while it was under way: what it brought is from before
    if let Some(run) = s.running.remove(&flight.id) {
        match &result {
            Ok(r) if storable(r) => match resolve(&cache, r) {
                Some(kept) => {
                    s.insert(key.clone(), r.clone(), kept, tags);
                    if let Some(e) = s.entries.get_mut(key) {
                        e.outdated = run.outdated;
                    }
                }
                None => s.remove(key),
            },
            Ok(r) if !passing(r.status) => s.remove(key),
            _ => {
                if let Some(e) = s.entries.get_mut(key) {
                    e.refreshing = false;
                }
            }
        }
    }
    drop(s);
    drop(flight);
    result
}

/// The answer kept under `key`, or what `make` produces: one `make` at a time for a key, and in
/// the background when the kept answer is stale
pub(super) async fn cached<F, Fut>(
    key: String,
    cache: Cache,
    tags: Vec<String>,
    make: F,
) -> Result<Response, Error>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Response, Error>> + Send + 'static,
{
    match plan(&key, &tags) {
        Plan::Fresh(r) => Ok(r),
        Plan::Stale(r, refresh) => {
            if let Some(flight) = refresh {
                tokio::spawn(fetch(flight, cache, tags, make()));
            }
            Ok(r)
        }
        Plan::Wait(mut rx, lead) => {
            if let Some((tx, flight)) = lead {
                let work = fetch(flight, cache, tags, make());
                tokio::spawn(async move {
                    let _ = tx.send(Some(work.await));
                });
            }
            loop {
                if let Some(result) = rx.borrow().clone() {
                    return result;
                }
                if rx.changed().await.is_err() {
                    return Err(Error::Network("the request for this answer was dropped".into()));
                }
            }
        }
    }
}

pub(in super::super) async fn send(req: RequestBuilder) -> Result<Response, Error> {
    let Some(cache) = req.cache.clone() else { return upstream(req).await };
    if !cacheable(&req, &cache) {
        return upstream(req).await;
    }
    let (key, tags) = (key_of(&req), req.tags.clone());
    cached(key, cache, tags, move || upstream(req)).await
}

#[cfg(test)]
mod tests {
    use super::super::super::*;
    use super::{Entry, Store, expire_tag, observe_tags, revalidate_tag};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn server(status: u16, delay: u64) -> (String, Arc<AtomicUsize>) {
        server_with(status, delay, "").await
    }

    async fn server_with(
        status: u16,
        delay: u64,
        extra: &'static str,
    ) -> (String, Arc<AtomicUsize>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = l.accept().await else { return };
                let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    let body = n.to_string();
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(reply.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    async fn text(req: RequestBuilder) -> String {
        req.send().await.unwrap().text().unwrap()
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[tokio::test]
    async fn a_fresh_answer_does_not_reach_the_upstream() {
        let (url, hits) = server(200, 0).await;
        let get = || get(format!("{url}/fresh")).cache(Cache::ttl(ms(300)));
        assert_eq!(text(get()).await, "1");
        assert_eq!(text(get()).await, "1");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        tokio::time::sleep(ms(350)).await;
        assert_eq!(text(get()).await, "2");
    }

    #[tokio::test]
    async fn requests_that_arrive_together_wait_for_one_answer() {
        let (url, hits) = server(200, 150).await;
        let all: Vec<_> = (0..8)
            .map(|_| tokio::spawn(text(get(format!("{url}/together")).cache(Cache::ttl(ms(500))))))
            .collect();
        for t in all {
            assert_eq!(t.await.unwrap(), "1");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_stale_answer_is_returned_while_a_new_one_is_fetched() {
        let (url, hits) = server(200, 0).await;
        let get = || get(format!("{url}/swr")).cache(Cache::swr(ms(100), ms(2000)));
        assert_eq!(text(get()).await, "1");
        tokio::time::sleep(ms(150)).await;
        assert_eq!(text(get()).await, "1");
        tokio::time::sleep(ms(100)).await;
        assert_eq!(text(get()).await, "2");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn an_answer_past_its_stale_time_is_waited_for() {
        let (url, _) = server(200, 0).await;
        let get = || get(format!("{url}/gone")).cache(Cache::swr(ms(50), ms(50)));
        assert_eq!(text(get()).await, "1");
        tokio::time::sleep(ms(150)).await;
        assert_eq!(text(get()).await, "2");
    }

    #[tokio::test]
    async fn a_tag_revalidates_or_expires() {
        let (url, _) = server(200, 0).await;
        let get =
            |p: &str| get(format!("{url}/{p}")).cache(Cache::ttl(ms(5000))).tag("posts-tag-test");
        assert_eq!(text(get("a")).await, "1");
        assert_eq!(text(get("b")).await, "2");
        revalidate_tag("posts-tag-test");
        assert_eq!(text(get("a")).await, "1");
        tokio::time::sleep(ms(100)).await;
        assert_eq!(text(get("a")).await, "3");
        expire_tag("posts-tag-test");
        assert_eq!(text(get("b")).await, "4");
        revalidate_tag("another-tag");
        assert_eq!(text(get("b")).await, "4");
    }

    #[tokio::test]
    async fn only_get_and_head_without_credentials_are_kept() {
        let (url, hits) = server(200, 0).await;
        let cache = || Cache::ttl(ms(5000));
        for _ in 0..2 {
            text(post(format!("{url}/p")).cache(cache())).await;
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        for _ in 0..2 {
            text(get(format!("{url}/auth")).bearer("a").cache(cache())).await;
        }
        assert_eq!(hits.load(Ordering::SeqCst), 4);
        assert_eq!(
            text(get(format!("{url}/auth2")).bearer("a").cache(cache().authorized())).await,
            "5"
        );
        assert_eq!(
            text(get(format!("{url}/auth2")).bearer("a").cache(cache().authorized())).await,
            "5"
        );
        assert_eq!(
            text(get(format!("{url}/auth2")).bearer("b").cache(cache().authorized())).await,
            "6"
        );
    }

    #[tokio::test]
    async fn an_answer_that_is_not_2xx_is_not_kept() {
        let (url, hits) = server(500, 0).await;
        for _ in 0..2 {
            let res = get(format!("{url}/err")).cache(Cache::ttl(ms(5000))).send().await.unwrap();
            assert_eq!(res.status(), 500);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_refresh_drops_an_answer_that_is_gone_and_keeps_one_that_only_failed() {
        for (status, gone) in [(404, true), (410, true), (503, false), (429, false)] {
            let key = format!("refresh-{status}");
            let answer = move |status: u16| async move {
                Ok(Response { status, headers: Vec::new(), body: vec![status as u8] })
            };
            let cache = Cache::swr(ms(20), ms(5000));
            let ask =
                |next| super::cached(key.clone(), cache.clone(), Vec::new(), move || answer(next));
            assert_eq!(ask(200).await.unwrap().status, 200);
            tokio::time::sleep(ms(40)).await;
            assert_eq!(ask(status).await.unwrap().status, 200, "the stale answer is served once");
            tokio::time::sleep(ms(40)).await;
            let expected = if gone { status } else { 200 };
            assert_eq!(ask(status).await.unwrap().status, expected, "{status}");
        }
    }

    #[tokio::test]
    async fn a_panic_on_the_way_to_an_answer_does_not_block_the_key() {
        async fn answer() -> Result<Response, Error> {
            Ok(Response { status: 200, headers: Vec::new(), body: b"ok".to_vec() })
        }
        let ask = || {
            super::cached("panics".into(), Cache::ttl(ms(5000)), Vec::new(), || async {
                if true {
                    panic!("on purpose");
                }
                answer().await
            })
        };
        assert!(ask().await.is_err());
        let after = super::cached("panics".into(), Cache::ttl(ms(5000)), Vec::new(), answer);
        assert_eq!(after.await.unwrap().status, 200);
    }

    #[tokio::test]
    async fn what_was_asked_for_before_its_tag_expired_is_not_kept() {
        let (url, hits) = server(200, 150).await;
        let get = || get(format!("{url}/late")).cache(Cache::ttl(ms(5000))).tag("late-tag");
        let before = tokio::spawn(text(get()));
        tokio::time::sleep(ms(50)).await;
        expire_tag("late-tag");
        assert_eq!(text(get()).await, "2", "a request after it does not wait for the old one");
        assert_eq!(before.await.unwrap(), "1");
        assert_eq!(text(get()).await, "2");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn observers_are_told_of_the_tags_that_are_revalidated_and_expired() {
        let heard = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = heard.clone();
        observe_tags(move |tag, expired| {
            if tag == "observed-tag" {
                seen.lock().unwrap().push(expired);
            }
        });
        revalidate_tag("observed-tag");
        expire_tag("observed-tag");
        revalidate_tag("another-tag");
        assert_eq!(*heard.lock().unwrap(), [false, true]);
    }

    #[test]
    fn the_answers_that_are_no_longer_fresh_go_first_when_the_limit_is_reached() {
        let answer = |n: usize| Response { status: 200, headers: Vec::new(), body: vec![0; n] };
        let mut s = Store {
            entries: Default::default(),
            inflight: Default::default(),
            running: Default::default(),
            last: 0,
            bytes: 0,
            limit: 400,
        };
        s.insert("a".into(), answer(100), Cache::ttl(Duration::from_millis(1)), Vec::new());
        std::thread::sleep(Duration::from_millis(5));
        s.insert("b".into(), answer(100), Cache::ttl(Duration::from_secs(60)), Vec::new());
        s.insert("c".into(), answer(100), Cache::ttl(Duration::from_secs(60)), Vec::new());
        s.insert("d".into(), answer(100), Cache::ttl(Duration::from_secs(60)), Vec::new());
        let mut kept: Vec<_> = s.entries.keys().cloned().collect();
        kept.sort();
        assert_eq!(kept, ["b", "c", "d"]);
        assert!(s.bytes <= 400);
        s.insert("e".into(), answer(1000), Cache::ttl(Duration::from_secs(60)), Vec::new());
        assert!(!s.entries.contains_key("e"));
        let _: Option<&Entry> = s.entries.get("b");
    }

    #[tokio::test]
    async fn the_cache_control_of_the_answer_decides_how_long_it_is_kept() {
        let (url, hits) = server_with(200, 0, "cache-control: public, max-age=1\r\n").await;
        let get = || get(format!("{url}/upstream")).cache(Cache::upstream());
        assert_eq!(text(get()).await, "1");
        assert_eq!(text(get()).await, "1");
        tokio::time::sleep(ms(1100)).await;
        assert_eq!(text(get()).await, "2");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn an_answer_that_forbids_it_or_says_nothing_is_kept_only_by_the_fallback() {
        for header in [
            "cache-control: no-store\r\n",
            "cache-control: private, max-age=60\r\n",
            "cache-control: no-cache\r\n",
            "",
        ] {
            let (url, hits) = server_with(200, 0, header).await;
            for _ in 0..2 {
                text(get(format!("{url}/x")).cache(Cache::upstream())).await;
            }
            assert_eq!(hits.load(Ordering::SeqCst), 2, "{header}");
        }
        let (url, hits) = server_with(200, 0, "").await;
        for _ in 0..2 {
            text(get(format!("{url}/y")).cache(Cache::upstream().fallback(ms(5000)))).await;
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn age_and_stale_while_revalidate_are_taken_from_the_answer() {
        let answer = |cc: &str, age: &str| Response {
            status: 200,
            headers: vec![("cache-control".into(), cc.into()), ("age".into(), age.into())],
            body: Vec::new(),
        };
        let kept = super::resolve(
            &Cache::upstream(),
            &answer("s-maxage=100, max-age=10, stale-while-revalidate=30", "40"),
        )
        .unwrap();
        assert_eq!((kept.fresh, kept.stale), (Duration::from_secs(60), Duration::from_secs(30)));
        let kept = super::resolve(&Cache::upstream(), &answer("max-age=10", "40"));
        assert!(kept.is_none());
        let kept = super::resolve(&Cache::ttl(ms(5)), &answer("no-store", "0")).unwrap();
        assert_eq!(kept.fresh, ms(5));
    }

    #[tokio::test]
    async fn an_answer_that_sets_a_cookie_is_not_kept() {
        let (url, hits) = server_with(200, 0, "set-cookie: a=b\r\n").await;
        for _ in 0..2 {
            text(get(format!("{url}/c")).cache(Cache::ttl(ms(5000)))).await;
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_client_joins_its_base_and_passes_its_settings_on() {
        let c =
            Client::new("http://x.test/api/").header("A", "1").bearer("t").cache(Cache::ttl(ms(1)));
        let r = c.get("/posts");
        assert_eq!(r.url, "http://x.test/api/posts");
        assert_eq!(r.headers.len(), 2);
        assert!(r.cache.is_some());
        assert_eq!(c.get("").url, "http://x.test/api/");
        assert_eq!(c.get("https://y.test/z").url, "https://y.test/z");
        assert_eq!(c.post("a/b").method, Method::Post);
    }
}
