use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::marker::PhantomData;

#[cfg(all(target_arch = "wasm32", feature = "link-trap"))]
#[link(wasm_import_module = "__yawn_server_only")]
unsafe extern "C" {
    #[link_name = "trap"]
    fn import_trap() -> !;
}

#[cfg(all(not(target_arch = "wasm32"), feature = "link-trap"))]
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn __yawn_client_only_trap() -> ! {
    panic!("browser-only code was reached by the server build")
}

#[inline(never)]
#[cold]
#[track_caller]
pub fn trap() -> ! {
    #[cfg(all(target_arch = "wasm32", feature = "link-trap"))]
    unsafe {
        import_trap()
    }
    #[cfg(all(not(target_arch = "wasm32"), feature = "link-trap"))]
    {
        __yawn_client_only_trap()
    }
    #[cfg(not(feature = "link-trap"))]
    panic!("code for the other side (server or browser) was reached")
}

#[repr(transparent)]
pub struct ServerOnly<const ID: u64, T: ?Sized = ()>(u8, PhantomData<T>);

#[repr(transparent)]
pub struct ServerConst<const ID: u64>(u8);

impl<const ID: u64> ServerConst<ID> {
    pub const SENTINEL: Self = Self(0);
}

pub trait ServerOnlyTrait<const ID: u64> {}

impl<const ID: u64, const OTHER: u64, T: ?Sized> ServerOnlyTrait<ID> for ServerOnly<OTHER, T> {}

impl<const ID: u64, T: ?Sized> Default for ServerOnly<ID, T> {
    fn default() -> Self {
        trap()
    }
}

impl<const ID: u64, T: ?Sized> Clone for ServerOnly<ID, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<const ID: u64, T: ?Sized> Copy for ServerOnly<ID, T> {}

impl<const ID: u64, T: ?Sized> fmt::Debug for ServerOnly<ID, T> {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        unreachable!()
    }
}

impl<const ID: u64, T: ?Sized> fmt::Display for ServerOnly<ID, T> {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        unreachable!()
    }
}

impl<const ID: u64, T: ?Sized> core::error::Error for ServerOnly<ID, T> {}

impl<const ID: u64, T: ?Sized> PartialEq for ServerOnly<ID, T> {
    fn eq(&self, _: &Self) -> bool {
        unreachable!()
    }
}

impl<const ID: u64, T: ?Sized> Eq for ServerOnly<ID, T> {}

impl<const ID: u64, T: ?Sized> PartialOrd for ServerOnly<ID, T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<const ID: u64, T: ?Sized> Ord for ServerOnly<ID, T> {
    fn cmp(&self, _: &Self) -> Ordering {
        unreachable!()
    }
}

impl<const ID: u64, T: ?Sized> Hash for ServerOnly<ID, T> {
    fn hash<H: Hasher>(&self, _: &mut H) {
        unreachable!()
    }
}

impl<const ID: u64, T: ?Sized> Iterator for ServerOnly<ID, T> {
    type Item = Self;
    fn next(&mut self) -> Option<Self> {
        unreachable!()
    }
}

impl<const ID: u64, T: ?Sized> core::future::Future for ServerOnly<ID, T> {
    type Output = Self;
    fn poll(
        self: core::pin::Pin<&mut Self>,
        _: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Self> {
        unreachable!()
    }
}

impl<const ID: u64> Default for ServerConst<ID> {
    fn default() -> Self {
        trap()
    }
}

impl<const ID: u64> fmt::Debug for ServerConst<ID> {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        trap()
    }
}

impl<const ID: u64> fmt::Display for ServerConst<ID> {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        trap()
    }
}

impl<const ID: u64> PartialEq for ServerConst<ID> {
    fn eq(&self, _: &Self) -> bool {
        trap()
    }
}

impl<const ID: u64> Hash for ServerConst<ID> {
    fn hash<H: Hasher>(&self, _: &mut H) {
        trap()
    }
}

#[cfg(any(
    feature = "json",
    feature = "config",
    feature = "dynamic",
    feature = "server",
    feature = "postcard",
    feature = "http"
))]
mod serde_impls {
    use super::{ServerOnly, trap};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    impl<const ID: u64, T: ?Sized> Serialize for ServerOnly<ID, T> {
        fn serialize<S: Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            unreachable!()
        }
    }

    impl<'de, const ID: u64, T: ?Sized> Deserialize<'de> for ServerOnly<ID, T> {
        fn deserialize<D: Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
            trap()
        }
    }
}

/// Runs `f` on the server; the browser gets `R::default()`
pub fn server_only<R: Default>(f: impl FnOnce() -> R) -> R {
    server_or(f, R::default)
}

/// Runs `server` on the server and `client` in the browser
pub fn server_or<R>(server: impl FnOnce() -> R, client: impl FnOnce() -> R) -> R {
    #[cfg(target_arch = "wasm32")]
    {
        drop(server);
        client()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        drop(client);
        server()
    }
}

/// Request header identifying an automatically lifted server expression call.
#[doc(hidden)]
pub const LIFT_HEADER: &str = "x-yawn-lift";

#[cfg(any(feature = "json", feature = "server", feature = "http"))]
mod lift_rt {
    #[cfg(target_arch = "wasm32")]
    use super::LIFT_HEADER;

    /// A value produced by an automatically lifted server expression inside a component.
    ///
    /// On the server (SSR), the value is computed synchronously and written into the page's boot
    /// payload (`head::boot_text`). In the browser, it hydrates synchronously from boot data on
    /// initial load, or fetches via `POST <current-route>` (carrying `x-yawn-lift`) on SPA
    /// navigation and updates reactively.
    #[cfg(not(target_arch = "wasm32"))]
    pub struct Lifted<T>(T);

    #[cfg(not(target_arch = "wasm32"))]
    impl<T: Clone> Clone for Lifted<T> {
        fn clone(&self) -> Self {
            Self(self.0.clone())
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl<T: Clone> Lifted<T> {
        pub fn get(&self) -> T {
            self.0.clone()
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub struct Lifted<T: 'static> {
        ready: Option<T>,
        sig: Option<crate::ui::Sig<Option<T>>>,
    }

    #[cfg(target_arch = "wasm32")]
    impl<T: Clone + 'static> Clone for Lifted<T> {
        fn clone(&self) -> Self {
            Self { ready: self.ready.clone(), sig: self.sig }
        }
    }

    #[cfg(target_arch = "wasm32")]
    impl<T: Clone + Default + 'static> Lifted<T> {
        pub fn get(&self) -> T {
            if let Some(v) = &self.ready {
                return v.clone();
            }
            if let Some(sig) = self.sig {
                return sig.get().unwrap_or_default();
            }
            T::default()
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[doc(hidden)]
    pub fn lift_server<T: serde::Serialize + Clone + 'static>(
        id: &'static str,
        f: impl FnOnce() -> T,
    ) -> Lifted<T> {
        let val = f();
        if let Ok(json) = serde_json::to_string(&val) {
            crate::ui::head::boot_text(id, &json);
        }
        Lifted(val)
    }

    #[cfg(target_arch = "wasm32")]
    thread_local! {
        static LIFT_CACHE: std::cell::RefCell<std::collections::HashMap<String, String>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
    }

    #[cfg(target_arch = "wasm32")]
    fn current_route_url() -> String {
        let Some(w) = crate::dom::window() else {
            return "/".to_string();
        };
        let loc = w.location();
        let path = loc.pathname().unwrap_or_else(|_| "/".to_string());
        let search = loc.search().unwrap_or_default();
        if search.is_empty() { path } else { format!("{path}{search}") }
    }

    #[cfg(target_arch = "wasm32")]
    #[doc(hidden)]
    pub fn lift_client<T, A>(id: &'static str, args: &A) -> Lifted<T>
    where
        T: serde::de::DeserializeOwned + Clone + Default + 'static,
        A: serde::Serialize,
    {
        if let Some(text) = crate::web::boot(id)
            && let Ok(val) = serde_json::from_str::<T>(&text)
        {
            return Lifted { ready: Some(val), sig: None };
        }
        let body = serde_json::to_vec(args).unwrap_or_else(|_| b"null".to_vec());
        let cache_key = format!("{id}:{}", String::from_utf8_lossy(&body));
        if let Some(text) = LIFT_CACHE.with(|c| c.borrow().get(&cache_key).cloned())
            && let Ok(val) = serde_json::from_str::<T>(&text)
        {
            return Lifted { ready: Some(val), sig: None };
        }
        let sig = crate::ui::signals::signal_always(None::<T>);
        let url = current_route_url();
        let id_str = id.to_string();
        crate::ui::context::spawn(
            async move {
                let headers = vec![
                    (LIFT_HEADER.to_string(), id_str),
                    ("content-type".to_string(), "application/json".to_string()),
                ];
                let req = crate::dom::FetchRequest {
                    url: &url,
                    method: "POST",
                    headers: &headers,
                    body: &body,
                    timeout_ms: 30_000,
                };
                match crate::dom::fetch_bytes(req).await {
                    Ok(res) if (200..300).contains(&res.status) => String::from_utf8(res.body).ok(),
                    _ => None,
                }
            },
            move |text| {
                if let Some(text) = text {
                    LIFT_CACHE.with(|c| c.borrow_mut().insert(cache_key, text.clone()));
                    if let Ok(val) = serde_json::from_str::<T>(&text) {
                        sig.set(Some(val));
                    }
                }
            },
        );
        Lifted { ready: None, sig: Some(sig) }
    }

    #[cfg(not(target_arch = "wasm32"))]
    type LiftHandler = fn(&[u8]) -> Result<String, String>;

    #[cfg(not(target_arch = "wasm32"))]
    static LIFTS: std::sync::LazyLock<
        std::sync::RwLock<std::collections::HashMap<&'static str, LiftHandler>>,
    > = std::sync::LazyLock::new(Default::default);

    #[cfg(not(target_arch = "wasm32"))]
    #[doc(hidden)]
    pub fn register_lift(id: &'static str, f: LiftHandler) {
        if let Ok(mut map) = LIFTS.write() {
            map.insert(id, f);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[doc(hidden)]
    pub fn run_lift(id: &str, body: &[u8]) -> Option<Result<String, String>> {
        let handler = LIFTS.read().ok()?.get(id).copied()?;
        Some(handler(body))
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[doc(hidden)]
    pub fn encode_lift<T: serde::Serialize>(val: &T) -> Result<String, String> {
        serde_json::to_string(val).map_err(|e| e.to_string())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[doc(hidden)]
    pub fn decode_lift<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
        serde_json::from_slice(bytes).map_err(|e| e.to_string())
    }
}

#[cfg(any(feature = "json", feature = "server", feature = "http"))]
pub use lift_rt::Lifted;
#[cfg(all(
    target_arch = "wasm32",
    any(feature = "json", feature = "server", feature = "http")
))]
pub use lift_rt::lift_client;
#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "json", feature = "server", feature = "http")
))]
pub use lift_rt::{decode_lift, encode_lift, lift_server, register_lift, run_lift};
