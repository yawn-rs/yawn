use super::context;
use super::signals::Sig;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

pub type Pending = Pin<Box<dyn Future<Output = Option<String>>>>;

/// What a route's `preload` hands the router: where some data comes from, without its type
#[derive(Clone)]
pub struct Source {
    name: Rc<str>,
    url: Rc<str>,
    #[cfg(not(target_arch = "wasm32"))]
    server: Rc<dyn Fn() -> Pending>,
}

impl Source {
    #[cfg(all(feature = "json", not(target_arch = "wasm32")))]
    fn new<F>(name: String, url: String, server: impl Fn() -> F + 'static) -> Source
    where
        F: Future<Output = Option<String>> + 'static,
    {
        Source {
            name: Rc::from(name),
            url: Rc::from(url),
            server: Rc::new(move || Box::pin(server()) as Pending),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// The text as it came, `None` until it's there: with the page on the server, from the boot
    /// copy or a preload in the browser, else fetched
    pub fn text(&self) -> Sig<Option<String>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let ask = self.server.clone();
            context::resource(&self.name, &self.url, move || ask())
        }
        #[cfg(target_arch = "wasm32")]
        context::resource(&self.name, &self.url, || std::future::ready(None::<String>))
    }

    /// Asks for it on the server before the page gets to read it
    pub fn prefetch(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let ask = self.server.clone();
            context::prefetch(&self.name, move || ask());
        }
    }

    /// Starts downloading it in the browser, so the page built a moment later finds it
    pub fn preload(&self) {
        #[cfg(target_arch = "wasm32")]
        context::preload_url(&self.name, &self.url);
    }
}

/// One piece of data a page is drawn from: the answer of a server function, read as a `T`
#[cfg(feature = "json")]
pub struct Loader<T> {
    source: Source,
    _type: std::marker::PhantomData<fn() -> T>,
}

#[cfg(feature = "json")]
impl<T> Clone for Loader<T> {
    fn clone(&self) -> Self {
        Loader { source: self.source.clone(), _type: std::marker::PhantomData }
    }
}

/// A loader whose data is the answer of a server function: `call` is the call (`|| home(id.clone())`).
/// While the page renders on the server it runs directly, with the request's cookies, and the
/// answer goes into the page; in the browser it is called over the wire when the page has no copy
/// or the copy is stale. A call that fails reads as no data.
#[cfg(feature = "json")]
pub fn loader_fn<T, F, E, E2>(name: impl Into<String>, call: impl Fn() -> F + 'static) -> Loader<T>
where
    T: yawn_bits::Bits + Clone + 'static,
    E: 'static,
    E2: 'static,
    F: Future<Output = Result<Result<T, E>, E2>> + 'static,
{
    let name = name.into();
    let call = Rc::new(call);
    #[cfg(target_arch = "wasm32")]
    {
        context::register_fetcher(
            &name,
            Rc::new(move || {
                let call = call.clone();
                Box::pin(async move {
                    match call().await {
                        Ok(Ok(value)) => {
                            let bytes: Rc<[u8]> = yawn_bits::to_vec(&value).into();
                            Some(context::CacheEntry::Value(Rc::new(value), bytes))
                        }
                        _ => None,
                    }
                })
            }),
        );
        let url = format!("fn:{name}");
        return Loader {
            source: Source { name: Rc::from(name), url: Rc::from(url) },
            _type: std::marker::PhantomData,
        };
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let server = move || {
            let req = super::ssr::request();
            let cookies = req.as_ref().map(|r| r.cookies.clone()).unwrap_or_default();
            let headers = req.map(|r| r.headers).unwrap_or_default();
            let call = call.clone();
            in_request(cookies, headers, async move { to_text(call().await) })
        };
        Loader {
            source: Source::new(name.clone(), format!("fn:{name}"), server),
            _type: std::marker::PhantomData,
        }
    }
}

#[cfg(all(feature = "json", not(target_arch = "wasm32")))]
fn to_text<T: yawn_bits::Bits, E, E2>(answer: Result<Result<T, E>, E2>) -> Option<String> {
    match answer {
        Ok(Ok(value)) => Some(base64_encode(&yawn_bits::to_vec(&value))),
        _ => None,
    }
}

#[cfg(feature = "json")]
fn from_bits_text<T: yawn_bits::Bits>(text: Option<String>) -> Option<T> {
    yawn_bits::from_slice(&base64_decode(&text?)?).ok()
}

#[cfg(feature = "json")]
const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

#[cfg(all(feature = "json", not(target_arch = "wasm32")))]
#[inline(never)]
fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        for i in 0..=chunk.len() {
            out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

#[cfg(feature = "json")]
#[inline(never)]
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes() {
        let v = B64.iter().position(|&b| b == c)? as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits & 0xff) as u8);
        }
    }
    Some(out)
}

/// Runs `f` as the request that is being rendered, so a server function called while rendering can
#[cfg(all(feature = "json", feature = "server", not(target_arch = "wasm32")))]
async fn in_request<F: Future>(cookies: String, headers: Vec<(String, String)>, f: F) -> F::Output {
    use axum::http::{HeaderName, HeaderValue, header::COOKIE};
    let mut parts = axum::http::Request::new(()).into_parts().0;
    for (k, v) in headers {
        if let (Ok(name), Ok(value)) =
            (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(&v))
        {
            parts.headers.append(name, value);
        }
    }
    if !cookies.is_empty() && !parts.headers.contains_key(COOKIE) {
        if let Ok(value) = HeaderValue::from_str(&cookies) {
            parts.headers.insert(COOKIE, value);
        }
    }
    crate::fns::with_request(parts, f).await
}

#[cfg(all(feature = "json", not(target_arch = "wasm32"), not(feature = "server")))]
async fn in_request<F: Future>(
    _cookies: String,
    _headers: Vec<(String, String)>,
    f: F,
) -> F::Output {
    f.await
}

#[cfg(all(feature = "json", target_arch = "wasm32"))]
#[inline(never)]
fn decode_entry<T: yawn_bits::Bits + Clone + 'static>(
    entry: Option<context::CacheEntry>,
) -> Option<T> {
    match entry? {
        context::CacheEntry::Value(v, bytes) => {
            v.downcast_ref::<T>().cloned().or_else(|| yawn_bits::from_slice::<T>(&bytes).ok())
        }
        context::CacheEntry::Text(s) => from_bits_text::<T>(Some(s)),
    }
}

#[cfg(feature = "json")]
impl<T: yawn_bits::Bits + Clone + 'static> Loader<T> {
    /// The data, `None` until it's there or when it doesn't parse as a `T`
    pub fn read(&self) -> Sig<Option<T>> {
        #[cfg(target_arch = "wasm32")]
        {
            let entry = context::resource_entry(self.source.name(), self.source.url());
            let out = super::signals::signal_always(decode_entry::<T>(entry.peek()));
            let first = std::cell::Cell::new(true);
            super::signals::effect(move || {
                let latest = entry.get();
                if !first.replace(false) {
                    out.set(decode_entry::<T>(latest));
                }
            });
            out
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let text = self.source.text();
            let out = super::signals::signal_always(from_bits_text::<T>(text.peek()));
            let first = std::cell::Cell::new(true);
            super::signals::effect(move || {
                let latest = text.get();
                if !first.replace(false) {
                    out.set(from_bits_text::<T>(latest));
                }
            });
            out
        }
    }
}

#[cfg(feature = "json")]
impl<T> Loader<T> {
    pub fn source(&self) -> Source {
        self.source.clone()
    }
}

#[cfg(feature = "json")]
impl<T> From<Loader<T>> for Source {
    fn from(loader: Loader<T>) -> Source {
        loader.source
    }
}

#[cfg(all(test, feature = "json"))]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trips_every_length() {
        for n in 0..70u32 {
            let bytes: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(base64_decode(&base64_encode(&bytes)).as_deref(), Some(&bytes[..]), "{n}");
        }
        assert_eq!(base64_decode("a b"), None);
    }

    #[test]
    fn bits_text_round_trips_a_value() {
        let text = to_text::<Vec<String>, (), ()>(Ok(Ok(vec!["a".into(), "żółć".into()])));
        assert_eq!(
            from_bits_text::<Vec<String>>(text),
            Some(vec!["a".to_string(), "żółć".to_string()])
        );
        assert_eq!(from_bits_text::<Vec<String>>(Some("!!".into())), None);
    }
}
