use std::fmt;
use std::time::Duration;

pub mod cache;

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(target_arch = "wasm32")]
mod web;

#[cfg(not(target_arch = "wasm32"))]
pub use native::install_crypto_provider;
#[cfg(not(target_arch = "wasm32"))]
use native::send;
#[cfg(target_arch = "wasm32")]
use web::send;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
            Method::Head => "HEAD",
        }
    }
}

/// Why a request failed
#[derive(Debug, Clone)]
pub enum Error {
    /// The URL isn't usable (`http://` or `https://` only)
    Url(String),
    /// Connecting, TLS or reading the response failed
    Network(String),
    /// No answer in time
    Timeout,
    /// The body isn't what [`Response::json`] or [`Response::text`] expected
    Body(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Url(m) => write!(f, "bad url: {m}"),
            Error::Network(m) => write!(f, "request failed: {m}"),
            Error::Timeout => write!(f, "request timed out"),
            Error::Body(m) => write!(f, "unreadable response: {m}"),
        }
    }
}

impl std::error::Error for Error {}

/// A request being built; nothing is sent until [`send`](RequestBuilder::send)
#[derive(Clone, Debug)]
pub struct RequestBuilder {
    pub(crate) method: Method,
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
    pub(crate) timeout: Duration,
    pub(crate) redirects: bool,
    pub(crate) cache: Option<Cache>,
    pub(crate) tags: Vec<String>,
}

/// How long the answer to a request is kept; see [`RequestBuilder::cache`]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cache {
    pub(crate) fresh: Duration,
    pub(crate) stale: Duration,
    pub(crate) authorized: bool,
    pub(crate) upstream: bool,
    pub(crate) fallback: Option<Duration>,
}

impl Cache {
    fn none() -> Cache {
        Cache {
            fresh: Duration::ZERO,
            stale: Duration::ZERO,
            authorized: false,
            upstream: false,
            fallback: None,
        }
    }

    /// Follows the `Cache-Control` header of each answer: `s-maxage` or `max-age` (less its `Age`)
    /// is the time it is fresh and `stale-while-revalidate` the time after that it may still be
    /// returned. An answer with `no-store`, `no-cache` or `private`, or one that says nothing, is
    /// not kept, unless [`fallback`](Cache::fallback) says for how long.
    pub fn upstream() -> Cache {
        Cache { upstream: true, ..Cache::none() }
    }

    /// For how long to keep an answer whose `Cache-Control` gives no time
    pub fn fallback(mut self, fresh: Duration) -> Cache {
        self.fallback = Some(fresh);
        self
    }

    /// The answer is fresh for `fresh`; after that the next request waits for a new one
    pub fn ttl(fresh: Duration) -> Cache {
        Cache { fresh, stale: Duration::ZERO, ..Cache::none() }
    }

    /// The answer is fresh for `fresh`. For `stale` after that the old answer is still returned at
    /// once while a new one is fetched in the background.
    pub fn swr(fresh: Duration, stale: Duration) -> Cache {
        Cache { fresh, stale, ..Cache::none() }
    }

    /// Also cache requests that carry an `Authorization` header. The answer is kept per header
    /// value, so one user never gets the answer meant for another.
    pub fn authorized(mut self) -> Cache {
        self.authorized = true;
        self
    }
}

pub fn get(url: impl Into<String>) -> RequestBuilder {
    RequestBuilder::new(Method::Get, url)
}
pub fn post(url: impl Into<String>) -> RequestBuilder {
    RequestBuilder::new(Method::Post, url)
}
pub fn put(url: impl Into<String>) -> RequestBuilder {
    RequestBuilder::new(Method::Put, url)
}
pub fn patch(url: impl Into<String>) -> RequestBuilder {
    RequestBuilder::new(Method::Patch, url)
}
pub fn delete(url: impl Into<String>) -> RequestBuilder {
    RequestBuilder::new(Method::Delete, url)
}

impl RequestBuilder {
    pub fn new(method: Method, url: impl Into<String>) -> Self {
        RequestBuilder {
            method,
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
            timeout: Duration::from_secs(30),
            redirects: true,
            cache: None,
            tags: Vec::new(),
        }
    }

    /// Adds a header (a second one with the same name replaces the first)
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// `Authorization: Bearer <token>`
    pub fn bearer(self, token: &str) -> Self {
        self.header("authorization", &format!("Bearer {token}"))
    }

    /// Query pairs, percent-encoded and added to the URL
    pub fn query(mut self, pairs: &[(&str, &str)]) -> Self {
        if !pairs.is_empty() {
            self.url.push(if self.url.contains('?') { '&' } else { '?' });
            self.url.push_str(&encode_pairs(pairs));
        }
        self
    }

    /// A `application/x-www-form-urlencoded` body
    pub fn form(mut self, pairs: &[(&str, &str)]) -> Self {
        self.body = encode_pairs(pairs).into_bytes();
        self.header("content-type", "application/x-www-form-urlencoded")
    }

    /// A JSON body
    pub fn json<T: serde::Serialize>(mut self, value: &T) -> Self {
        // a type that can't be serialized is a bug in the caller, surfaced on send as a bad body
        self.body = serde_json::to_vec(value).unwrap_or_default();
        self.header("content-type", "application/json")
    }

    /// A raw body; set `Content-Type` yourself
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Whether an answer of 301, 302, 303, 307 or 308 is followed to its `Location`, up to 10
    /// times; on by default. A `POST` answered with 301 or 302, and any request but a `HEAD`
    /// answered with 303, goes on as a `GET` without the body. `Authorization`, `Cookie`,
    /// `Proxy-Authorization` and `Host` are not sent on to another origin.
    ///
    /// Turn it off for a URL that came from outside and was checked, against a list of allowed
    /// hosts for instance: a redirect leads past the check. Does nothing in the browser, which
    /// follows redirects itself.
    pub fn follow_redirects(mut self, follow: bool) -> Self {
        self.redirects = follow;
        self
    }

    /// Keeps the answer on the server, so that the next requests for the same URL and headers do
    /// not reach the upstream. Only `GET` and `HEAD` requests with a 2xx answer are kept, and
    /// requests that arrive together wait for one answer. A request with an `Authorization` header
    /// is kept only with [`Cache::authorized`]. Does nothing in the browser, which has its own cache.
    pub fn cache(mut self, cache: Cache) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Names the answer, so that [`cache::revalidate_tag`] and [`cache::expire_tag`] can reach it
    pub fn tag(mut self, tag: &str) -> Self {
        self.tags.push(tag.to_string());
        self
    }

    pub async fn send(self) -> Result<Response, Error> {
        if !(self.url.starts_with("https://")
            || self.url.starts_with("http://")
            || cfg!(target_arch = "wasm32"))
        {
            return Err(Error::Url(format!("{} (http:// or https:// only)", self.url)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.cache.is_some() {
            return cache::send(self).await;
        }
        send(self).await
    }
}

/// A base URL with the headers, timeout and cache that its requests share
#[derive(Clone, Debug)]
pub struct Client {
    base: String,
    headers: Vec<(String, String)>,
    timeout: Duration,
    redirects: bool,
    cache: Option<Cache>,
}

impl Client {
    pub fn new(base: impl Into<String>) -> Client {
        Client {
            base: base.into(),
            headers: Vec::new(),
            timeout: Duration::from_secs(30),
            redirects: true,
            cache: None,
        }
    }

    /// Adds a header to every request (a second one with the same name replaces the first)
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// `Authorization: Bearer <token>` on every request
    pub fn bearer(self, token: &str) -> Self {
        self.header("authorization", &format!("Bearer {token}"))
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// See [`RequestBuilder::follow_redirects`]
    pub fn follow_redirects(mut self, follow: bool) -> Self {
        self.redirects = follow;
        self
    }

    /// Caches the answers of every request, see [`RequestBuilder::cache`]
    pub fn cache(mut self, cache: Cache) -> Self {
        self.cache = Some(cache);
        self
    }

    /// A request below the base URL; a `path` that is a whole URL is used as it is
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let url = if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else if path.is_empty() {
            self.base.clone()
        } else {
            format!("{}/{}", self.base.trim_end_matches('/'), path.trim_start_matches('/'))
        };
        let mut req = RequestBuilder::new(method, url);
        req.headers = self.headers.clone();
        req.timeout = self.timeout;
        req.redirects = self.redirects;
        req.cache = self.cache.clone();
        req
    }

    pub fn get(&self, path: &str) -> RequestBuilder {
        self.request(Method::Get, path)
    }
    pub fn post(&self, path: &str) -> RequestBuilder {
        self.request(Method::Post, path)
    }
    pub fn put(&self, path: &str) -> RequestBuilder {
        self.request(Method::Put, path)
    }
    pub fn patch(&self, path: &str) -> RequestBuilder {
        self.request(Method::Patch, path)
    }
    pub fn delete(&self, path: &str) -> RequestBuilder {
        self.request(Method::Delete, path)
    }
}

/// An answer, body included
#[derive(Clone, Debug)]
pub struct Response {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl Response {
    pub fn status(&self) -> u16 {
        self.status
    }

    /// Status 200-299
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// First header with this name (case-insensitive)
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn bytes(&self) -> &[u8] {
        &self.body
    }

    pub fn text(&self) -> Result<String, Error> {
        String::from_utf8(self.body.clone()).map_err(|e| Error::Body(e.to_string()))
    }

    pub fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T, Error> {
        serde_json::from_slice(&self.body).map_err(|e| Error::Body(e.to_string()))
    }

    /// The response itself when the status is 2xx, otherwise an error naming the status
    pub fn error_for_status(self) -> Result<Response, Error> {
        if self.ok() { Ok(self) } else { Err(Error::Network(format!("status {}", self.status))) }
    }
}

fn encode_pairs(pairs: &[(&str, &str)]) -> String {
    let mut s = form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        s.append_pair(k, v);
    }
    s.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_query_form_and_headers() {
        let r = get("https://x.test/a")
            .query(&[("q", "a b&c")])
            .query(&[("n", "1")])
            .header("Accept", "x")
            .header("accept", "y");
        assert_eq!(r.url, "https://x.test/a?q=a+b%26c&n=1");
        assert_eq!(r.headers, vec![("accept".to_string(), "y".to_string())]);
        let r = post("https://x.test").form(&[("code", "é=")]).bearer("t");
        assert_eq!(r.body, b"code=%C3%A9%3D");
        assert!(
            r.headers
                .iter()
                .any(|(n, v)| n == "content-type" && v == "application/x-www-form-urlencoded")
        );
        assert!(r.headers.iter().any(|(n, v)| n == "authorization" && v == "Bearer t"));
    }

    #[test]
    fn response_accessors() {
        let r = Response {
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: br#"{"a":1}"#.to_vec(),
        };
        assert!(r.ok());
        assert_eq!(r.header("content-type"), Some("application/json"));
        assert_eq!(r.json::<serde_json::Value>().unwrap()["a"], 1);
        assert!(Response { status: 404, ..r }.error_for_status().is_err());
    }
}
