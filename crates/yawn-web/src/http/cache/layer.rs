use super::native::{cached, forget};
use crate::http::{Cache, Error, Response};
use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response as AxumResponse;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio_stream::StreamExt;
use tower_layer::Layer;
use tower_service::Service;

/// The largest response that is kept; a larger one goes through as it is
const BODY_LIMIT: usize = 16 * 1024 * 1024;

/// Why an answer goes to the request that asked for it and to no other
const NOT_SHARED: &str = "the response is not one to keep";

/// Keeps the whole response of a route, for `GET` and `HEAD` requests: `router.layer(ResponseCache::new(...))`.
/// Requests that arrive together wait for one run of the route, and a response that is stale is
/// returned while a new one is made in the background. A request for a `Range` goes to the route,
/// and an answer marked `private`, `no-store` or `no-cache` is not kept. Requests with an `Authorization` or `Cookie`
/// header are not served from the cache and answers that set a cookie are not kept, unless the
/// [`Cache`] is [`authorized`](Cache::authorized).
#[derive(Clone, Debug)]
pub struct ResponseCache {
    cache: Cache,
    tags: Vec<String>,
}

impl ResponseCache {
    pub fn new(cache: Cache) -> Self {
        ResponseCache { cache, tags: Vec::new() }
    }

    /// Names the responses, so that [`revalidate_tag`](super::revalidate_tag) and
    /// [`expire_tag`](super::expire_tag) can reach them
    pub fn tag(mut self, tag: &str) -> Self {
        self.tags.push(tag.to_string());
        self
    }
}

impl<S> Layer<S> for ResponseCache {
    type Service = ResponseCacheService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ResponseCacheService { inner, config: self.clone() }
    }
}

#[derive(Clone, Debug)]
pub struct ResponseCacheService<S> {
    inner: S,
    config: ResponseCache,
}

fn key_of(req: &Request<Body>, authorized: bool) -> String {
    let mut key = format!("{} {}", req.method(), req.uri());
    let mut names =
        vec![header::HOST, header::ACCEPT, header::ACCEPT_ENCODING, header::ACCEPT_LANGUAGE];
    if authorized {
        names.extend([header::AUTHORIZATION, header::COOKIE]);
    }
    for name in names {
        for value in req.headers().get_all(&name) {
            key.push('\n');
            key.push_str(name.as_str());
            key.push(':');
            key.push_str(&String::from_utf8_lossy(value.as_bytes()));
        }
    }
    key
}

fn private(req: &Request<Body>) -> bool {
    req.headers().contains_key(header::AUTHORIZATION) || req.headers().contains_key(header::COOKIE)
}

/// Whether an answer is good for another request with the same key
fn shareable(res: &AxumResponse) -> bool {
    // parts of a body, and answers to what one browser already has
    if matches!(res.status().as_u16(), 206 | 304 | 412 | 416) {
        return false;
    }
    let listed = |name: header::HeaderName| {
        let values = res.headers().get_all(name).iter().filter_map(|v| v.to_str().ok());
        values.flat_map(|v| v.split(',')).map(|v| v.trim().to_ascii_lowercase()).collect::<Vec<_>>()
    };
    let forbidden = listed(header::CACHE_CONTROL)
        .iter()
        .any(|d| matches!(d.split('=').next(), Some("private" | "no-store" | "no-cache")));
    // the key has these, or a request that sends them is not served from the cache
    let varies_by_more = listed(header::VARY).iter().any(|name| {
        !matches!(
            name.as_str(),
            "" | "accept"
                | "accept-encoding"
                | "accept-language"
                | "host"
                | "cookie"
                | "authorization"
        )
    });
    !forbidden && !varies_by_more && !res.headers().contains_key(header::SET_COOKIE)
}

/// The response as it is kept, or whole and unread when it is over [`BODY_LIMIT`]
async fn stored(res: AxumResponse) -> Result<Result<Response, AxumResponse>, Error> {
    let (parts, body) = res.into_parts();
    let mut rest = body.into_data_stream();
    let mut chunks: Vec<Bytes> = Vec::new();
    let mut size = 0;
    while let Some(chunk) = rest.next().await {
        let chunk = chunk.map_err(|e| Error::Body(e.to_string()))?;
        size += chunk.len();
        chunks.push(chunk);
        if size > BODY_LIMIT {
            let read = tokio_stream::iter(chunks.into_iter().map(Ok));
            let body = Body::from_stream(read.chain(rest));
            return Ok(Err(AxumResponse::from_parts(parts, body)));
        }
    }
    let headers = parts
        .headers
        .iter()
        .filter_map(|(n, v)| Some((n.as_str().to_string(), v.to_str().ok()?.to_string())))
        .collect();
    Ok(Ok(Response { status: parts.status.as_u16(), headers, body: chunks.concat() }))
}

fn served(res: Response) -> AxumResponse {
    let mut out =
        AxumResponse::builder().status(StatusCode::from_u16(res.status).unwrap_or(StatusCode::OK));
    for (n, v) in &res.headers {
        out = out.header(n.as_str(), v.as_str());
    }
    out.body(Body::from(res.body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response_lite())
}

trait IntoResponseLite {
    fn into_response_lite(self) -> AxumResponse;
}

impl IntoResponseLite for StatusCode {
    fn into_response_lite(self) -> AxumResponse {
        let mut r = AxumResponse::new(Body::empty());
        *r.status_mut() = self;
        r
    }
}

impl<S> Service<Request<Body>> for ResponseCacheService<S>
where
    S: Service<Request<Body>, Response = AxumResponse, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = AxumResponse;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<AxumResponse, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let ready = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, ready);
        let config = self.config.clone();
        Box::pin(async move {
            let kept = matches!(*req.method(), Method::GET | Method::HEAD)
                && (config.cache.authorized || !private(&req))
                && !req.headers().contains_key(header::RANGE);
            if !kept {
                return inner.call(req).await;
            }
            let key = key_of(&req, config.cache.authorized);
            // taken by the run that makes the answer for everyone; a request still has its own
            // after one that only waited
            let own = Arc::new(Mutex::new(Some((inner, req))));
            let oversize = Arc::new(Mutex::new(None));
            let (take, keep) = (own.clone(), oversize.clone());
            let own_key = key.clone();
            let answer = cached(key, config.cache, config.tags, move || async move {
                let Some((mut inner, req)) = take.lock().unwrap_or_else(|e| e.into_inner()).take()
                else {
                    return Err(Error::Body("the request was already answered".into()));
                };
                let res = match inner.call(req).await {
                    Ok(res) => res,
                    Err(never) => match never {},
                };
                let whole = if shareable(&res) {
                    match stored(res).await? {
                        Ok(kept) => return Ok(kept),
                        Err(whole) => whole,
                    }
                } else {
                    // what was kept before is no longer what the route says, unless it only
                    // failed this time
                    if !res.status().is_server_error() {
                        forget(&own_key);
                    }
                    res
                };
                *keep.lock().unwrap_or_else(|e| e.into_inner()) = Some(whole);
                Err(Error::Body(NOT_SHARED.into()))
            })
            .await;
            Ok(match answer {
                Ok(r) => served(r),
                Err(Error::Body(why)) if why == NOT_SHARED => {
                    let made = oversize.lock().unwrap_or_else(|e| e.into_inner()).take();
                    let own = own.lock().unwrap_or_else(|e| e.into_inner()).take();
                    match (made, own) {
                        (Some(whole), _) => whole,
                        (None, Some((mut inner, req))) => inner.call(req).await?,
                        (None, None) => StatusCode::BAD_GATEWAY.into_response_lite(),
                    }
                }
                Err(_) => StatusCode::BAD_GATEWAY.into_response_lite(),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::routing::get;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tower::ServiceExt;

    fn app(cache: Cache, hits: Arc<AtomicUsize>, tag: &str) -> Router {
        Router::new()
            .route(
                "/rss",
                get(move || {
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    async move {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        ([("content-type", "text/xml")], format!("feed {n}"))
                    }
                }),
            )
            .layer(ResponseCache::new(cache).tag(tag))
    }

    async fn body(app: &Router, uri: &str, extra: &[(&str, &str)]) -> (StatusCode, String, bool) {
        let mut req = Request::builder().uri(uri);
        for (n, v) in extra {
            req = req.header(*n, *v);
        }
        let res = app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let ct = res.headers().get("content-type").is_some_and(|v| v == "text/xml");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap(), ct)
    }

    #[tokio::test]
    async fn a_response_too_large_to_keep_goes_through_whole() {
        let size = BODY_LIMIT + 3;
        let app = Router::new()
            .route("/big", get(move || async move { vec![7u8; size] }))
            .layer(ResponseCache::new(Cache::ttl(Duration::from_secs(5))));
        let all: Vec<_> = (0..3)
            .map(|_| {
                let app = app.clone();
                tokio::spawn(async move {
                    let req = Request::builder().uri("/big").body(Body::empty()).unwrap();
                    let res = app.oneshot(req).await.unwrap();
                    let status = res.status();
                    let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
                    (status, body.len())
                })
            })
            .collect();
        for t in all {
            assert_eq!(t.await.unwrap(), (StatusCode::OK, size));
        }
    }

    #[tokio::test]
    async fn a_response_is_made_once_and_keeps_its_headers() {
        let hits = Arc::new(AtomicUsize::new(0));
        let app = app(Cache::ttl(Duration::from_millis(400)), hits.clone(), "t-once");
        let all: Vec<_> = (0..5)
            .map(|_| {
                let app = app.clone();
                tokio::spawn(async move { body(&app, "/rss?a=1", &[]).await })
            })
            .collect();
        for t in all {
            assert_eq!(t.await.unwrap(), (StatusCode::OK, "feed 1".to_string(), true));
        }
        assert_eq!(body(&app, "/rss?a=1", &[]).await.1, "feed 1");
        assert_eq!(body(&app, "/rss?a=2", &[]).await.1, "feed 2");
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert_eq!(body(&app, "/rss?a=1", &[]).await.1, "feed 3");
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_stale_response_is_returned_while_a_new_one_is_made() {
        let hits = Arc::new(AtomicUsize::new(0));
        let app =
            app(Cache::swr(Duration::from_millis(100), Duration::from_secs(5)), hits, "t-swr");
        assert_eq!(body(&app, "/rss?s=1", &[]).await.1, "feed 1");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(body(&app, "/rss?s=1", &[]).await.1, "feed 1");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(body(&app, "/rss?s=1", &[]).await.1, "feed 2");
    }

    #[tokio::test]
    async fn a_request_with_credentials_goes_to_the_route() {
        let hits = Arc::new(AtomicUsize::new(0));
        let app = app(Cache::ttl(Duration::from_secs(5)), hits.clone(), "t-cred");
        assert_eq!(body(&app, "/rss?c=1", &[("cookie", "a=b")]).await.1, "feed 1");
        assert_eq!(body(&app, "/rss?c=1", &[("cookie", "a=b")]).await.1, "feed 2");
        assert_eq!(body(&app, "/rss?c=1", &[]).await.1, "feed 3");
        assert_eq!(body(&app, "/rss?c=1", &[]).await.1, "feed 3");
        let hits = Arc::new(AtomicUsize::new(0));
        let app = self::app(Cache::ttl(Duration::from_secs(5)).authorized(), hits, "t-auth");
        let uri = "/rss?c=2";
        assert_eq!(body(&app, uri, &[("cookie", "a=b")]).await.1, "feed 1");
        assert_eq!(body(&app, uri, &[("cookie", "a=b")]).await.1, "feed 1");
        assert_eq!(body(&app, uri, &[("cookie", "c=d")]).await.1, "feed 2");
    }

    #[tokio::test]
    async fn a_part_or_a_private_answer_is_not_given_to_others() {
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        let app = Router::new()
            .route(
                "/file",
                get(move |req: Request<Body>| {
                    let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
                    let part = req.headers().contains_key("range");
                    async move {
                        let status =
                            if part { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK };
                        (status, format!("file {n}"))
                    }
                }),
            )
            .route(
                "/me",
                get(move || {
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    async move { ([("cache-control", "private, no-store")], format!("me {n}")) }
                }),
            )
            .layer(ResponseCache::new(Cache::ttl(Duration::from_secs(5))));
        assert_eq!(body(&app, "/file?r=1", &[("range", "bytes=0-3")]).await.1, "file 1");
        assert_eq!(body(&app, "/file?r=1", &[]).await.1, "file 2");
        assert_eq!(body(&app, "/file?r=1", &[]).await.1, "file 2");
        assert_eq!(body(&app, "/file?r=1", &[("accept-encoding", "br")]).await.1, "file 3");
        assert_eq!(body(&app, "/me?r=1", &[]).await.1, "me 4");
        assert_eq!(body(&app, "/me?r=1", &[]).await.1, "me 5");
    }

    #[tokio::test]
    async fn a_tag_reaches_the_responses() {
        let hits = Arc::new(AtomicUsize::new(0));
        let app = app(Cache::ttl(Duration::from_secs(5)), hits, "rss-layer-test");
        assert_eq!(body(&app, "/rss?t=1", &[]).await.1, "feed 1");
        super::super::expire_tag("rss-layer-test");
        assert_eq!(body(&app, "/rss?t=1", &[]).await.1, "feed 2");
    }
}
