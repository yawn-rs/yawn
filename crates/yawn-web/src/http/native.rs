use super::{Error, Method, RequestBuilder, Response};
use http_body_util::{BodyExt, Full};
use hyper::Uri;
use hyper::body::{Bytes, Incoming};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

type Hyper = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// Makes `ring` the process-wide rustls provider, so nothing else that builds a TLS config panics
/// for lack of one
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn client() -> &'static Hyper {
    static CLIENT: OnceLock<Hyper> = OnceLock::new();
    CLIENT.get_or_init(|| {
        // the provider is given explicitly, so this works whatever else is linked in
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default TLS versions")
        .with_root_certificates(rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
        .with_no_client_auth();
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(Duration::from_secs(10)));
        http.set_nodelay(true);
        let https = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .wrap_connector(http);
        Client::builder(hyper_util::rt::TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(60))
            .build(https)
    })
}

/// How many redirects one request follows
const MAX_REDIRECTS: usize = 10;

pub(super) async fn send(mut req: RequestBuilder) -> Result<Response, Error> {
    let timeout = req.timeout;
    let work = async {
        for _ in 0..=MAX_REDIRECTS {
            let res = exchange(&req).await?;
            let status = res.status().as_u16();
            let next = match status {
                301 | 302 | 303 | 307 | 308 if req.redirects => res
                    .headers()
                    .get("location")
                    .and_then(|l| l.to_str().ok())
                    .and_then(|l| resolve(&req.url, l)),
                _ => None,
            };
            let Some(next) = next else { return read(res).await };
            redirect(&mut req, status, next);
        }
        Err(Error::Network("too many redirects".into()))
    };
    tokio::time::timeout(timeout, work).await.map_err(|_| Error::Timeout)?
}

/// One request and the head of its answer
async fn exchange(req: &RequestBuilder) -> Result<hyper::Response<Incoming>, Error> {
    let mut builder = hyper::Request::builder().method(req.method.as_str()).uri(req.url.as_str());
    let mut has_agent = false;
    for (n, v) in &req.headers {
        has_agent |= n.eq_ignore_ascii_case("user-agent");
        builder = builder.header(n.as_str(), v.as_str());
    }
    if !has_agent {
        builder = builder.header("user-agent", concat!("yawn/", env!("CARGO_PKG_VERSION")));
    }
    let request = builder
        .body(Full::new(Bytes::from(req.body.clone())))
        .map_err(|e| Error::Url(e.to_string()))?;
    client().request(request).await.map_err(|e| Error::Network(chain(&e)))
}

async fn read(res: hyper::Response<Incoming>) -> Result<Response, Error> {
    let status = res.status().as_u16();
    let headers = res
        .headers()
        .iter()
        .map(|(n, v)| (n.as_str().to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
        .collect();
    let body =
        res.into_body().collect().await.map_err(|e| Error::Network(chain(&e)))?.to_bytes().to_vec();
    Ok(Response { status, headers, body })
}

/// Turns `req` into the request that follows its answer of `status`
fn redirect(req: &mut RequestBuilder, status: u16, next: String) {
    let get = match status {
        301 | 302 => req.method == Method::Post,
        303 => req.method != Method::Head,
        _ => false,
    };
    if get {
        req.method = Method::Get;
        req.body = Vec::new();
        req.headers.retain(|(n, _)| !is_one_of(n, &["content-type", "content-length"]));
    }
    if origin(&req.url) != origin(&next) {
        let private = ["authorization", "cookie", "proxy-authorization", "host"];
        req.headers.retain(|(n, _)| !is_one_of(n, &private));
    }
    req.url = next;
}

fn is_one_of(name: &str, names: &[&str]) -> bool {
    names.iter().any(|n| name.eq_ignore_ascii_case(n))
}

/// Scheme, host and port
fn origin(url: &str) -> Option<(String, String, u16)> {
    let uri: Uri = url.parse().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let port = uri.port_u16().unwrap_or(if scheme == "https" { 443 } else { 80 });
    let host = uri.host()?.to_ascii_lowercase();
    Some((scheme, host, port))
}

/// The URL a `Location` header of an answer from `base` points at, if it is one that can be asked
fn resolve(base: &str, location: &str) -> Option<String> {
    let location = location.split('#').next().unwrap_or_default().trim();
    let base: Uri = base.parse().ok()?;
    let (scheme, authority) = (base.scheme_str()?, base.authority()?.as_str());
    let has_scheme = location.split_once(':').is_some_and(|(s, _)| {
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    });
    let url = if has_scheme {
        location.to_string()
    } else if location.starts_with("//") {
        format!("{scheme}:{location}")
    } else {
        let (path, query) = match location.find('?') {
            Some(i) => location.split_at(i),
            None => (location, ""),
        };
        let path = if path.starts_with('/') {
            without_dots(path)
        } else if path.is_empty() {
            base.path().to_string()
        } else {
            let folder = base.path().rsplit_once('/').map_or("", |(folder, _)| folder);
            without_dots(&format!("{folder}/{path}"))
        };
        let query = match (location.is_empty(), base.query()) {
            (true, Some(q)) => format!("?{q}"),
            _ => query.to_string(),
        };
        format!("{scheme}://{authority}{path}{query}")
    };
    origin(&url).filter(|(s, ..)| s == "http" || s == "https").map(|_| url)
}

/// `path` with its `.` and `..` segments applied
fn without_dots(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut parts = path.split('/').skip(1).peekable();
    while let Some(part) = parts.next() {
        let last = parts.peek().is_none();
        match part {
            "." | ".." => {
                if part == ".." {
                    out.pop();
                }
                if last {
                    out.push("");
                }
            }
            _ => out.push(part),
        }
    }
    format!("/{}", out.join("/"))
}

fn chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        s.push_str(": ");
        s.push_str(&c.to_string());
        cur = c.source();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::super::*;

    #[tokio::test]
    async fn talks_plain_http_and_reads_json() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = s.read(&mut buf).await.unwrap();
            let seen = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            let body = format!(
                "{{\"auth\":{},\"post\":{}}}",
                seen.contains("authorization: bearer tok"),
                seen.starts_with("post /p")
            );
            s.write_all(format!("HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        });
        let res = post(format!("http://{addr}/p"))
            .bearer("tok")
            .form(&[("a", "b")])
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 201);
        assert_eq!(res.header("Content-Type"), Some("application/json"));
        let v: serde_json::Value = res.json().unwrap();
        assert_eq!((v["auth"].as_bool(), v["post"].as_bool()), (Some(true), Some(true)));
    }

    /// Answers `/loop` with a redirect to itself, `/to/<status>?<url>` with that redirect and
    /// anything else with the head and body of the request it got
    async fn redirecting() -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = s.read(&mut buf).await.unwrap();
                    let seen = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = seen.split(' ').nth(1).unwrap_or_default();
                    let to = match path.strip_prefix("/to/").and_then(|p| p.split_once('?')) {
                        Some((status, url)) => Some((status, url)),
                        None => (path == "/loop").then_some(("302", "loop")),
                    };
                    let answer = match to {
                        Some((status, url)) => format!(
                            "HTTP/1.1 {status} X\r\nlocation: {url}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        ),
                        None => format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{seen}",
                            seen.len()
                        ),
                    };
                    s.write_all(answer.as_bytes()).await.unwrap();
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn follows_redirects() {
        let (addr, other) = (redirecting().await, redirecting().await);
        let ask = async |r: RequestBuilder| {
            r.bearer("tok").send().await.unwrap().text().unwrap().to_lowercase()
        };
        let form =
            |status: u16| post(format!("http://{addr}/to/{status}?/end")).form(&[("a", "b")]);
        for status in [301, 302, 303] {
            let seen = ask(form(status)).await;
            assert!(seen.starts_with("get /end ") && !seen.contains("a=b"), "{seen}");
            assert!(seen.contains("authorization: bearer tok"), "{seen}");
        }
        for status in [307, 308] {
            let seen = ask(form(status)).await;
            assert!(seen.starts_with("post /end ") && seen.ends_with("a=b"), "{seen}");
        }
        let seen = ask(get(format!("http://{addr}/to/302?http://{other}/end"))).await;
        assert!(seen.starts_with("get /end ") && !seen.contains("authorization"), "{seen}");

        let kept = get(format!("http://{addr}/to/302?/end")).follow_redirects(false);
        assert_eq!(kept.send().await.unwrap().status(), 302);
        let elsewhere = get(format!("http://{addr}/to/302?ftp://x/y"));
        assert_eq!(elsewhere.send().await.unwrap().status(), 302);
        let looping = get(format!("http://{addr}/loop")).send().await;
        assert!(matches!(looping, Err(Error::Network(m)) if m == "too many redirects"));
    }

    #[test]
    fn resolves_a_location() {
        let at = |l| super::resolve("https://x.test/a/b/c?q=1", l);
        for (location, url) in [
            ("http://y.test/z#f", "http://y.test/z"),
            ("//y.test/z", "https://y.test/z"),
            ("/z/./w/../v", "https://x.test/z/v"),
            ("d", "https://x.test/a/b/d"),
            ("../d?r=2", "https://x.test/a/d?r=2"),
            ("..", "https://x.test/a/"),
            ("?r=2", "https://x.test/a/b/c?r=2"),
            ("", "https://x.test/a/b/c?q=1"),
        ] {
            assert_eq!(at(location).as_deref(), Some(url), "{location:?}");
        }
        assert_eq!(at("mailto:a@b.test"), None);
    }

    #[tokio::test]
    async fn refuses_other_schemes_and_reports_a_dead_port() {
        assert!(matches!(get("ftp://x").send().await, Err(Error::Url(_))));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        assert!(matches!(get(format!("http://{addr}/")).send().await, Err(Error::Network(_))));
    }

    #[tokio::test]
    #[ignore]
    async fn real_https() {
        let res = get("https://discord.com/api/v10/gateway").send().await.unwrap();
        assert_eq!(res.status(), 200);
        assert!(res.text().unwrap().contains("wss://"));
    }
}
