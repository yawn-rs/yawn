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
    pub struct Lifted<T>(Option<T>);

    #[cfg(target_arch = "wasm32")]
    impl<T: Clone> Clone for Lifted<T> {
        fn clone(&self) -> Self {
            Self(self.0.clone())
        }
    }

    #[cfg(target_arch = "wasm32")]
    impl<T: Clone + Default> Lifted<T> {
        /// The value, or the default until it has arrived
        pub fn get(&self) -> T {
            self.0.clone().unwrap_or_default()
        }
    }

    /// The key of one lifted value: the expression and what it was computed from
    fn lift_key(id: &str, args: &str) -> String {
        format!("{id}:{args}")
    }

    /// The value a lift request is after, filled in if the render computes it
    #[cfg(not(target_arch = "wasm32"))]
    struct Asked {
        id: String,
        args: serde_json::Value,
        found: Option<String>,
    }

    #[cfg(not(target_arch = "wasm32"))]
    thread_local! {
        static ASKED: std::cell::RefCell<Option<Asked>> = const { std::cell::RefCell::new(None) };
    }

    /// Runs `render` and returns the value the lift `id` got from `args` in it, if it ran at all.
    ///
    /// A request never runs a lift by itself: what it can read is what the page at its address
    /// shows, behind the same guards.
    #[cfg(all(not(target_arch = "wasm32"), any(feature = "server", test)))]
    pub(crate) fn rendered_lift<R>(
        id: &str,
        args: serde_json::Value,
        render: impl FnOnce() -> R,
    ) -> (R, Option<String>) {
        struct Restore(Option<Asked>);
        impl Drop for Restore {
            fn drop(&mut self) {
                let previous = self.0.take();
                ASKED.with(|a| *a.borrow_mut() = previous);
            }
        }
        let asked = Asked { id: id.to_string(), args, found: None };
        let _restore = Restore(ASKED.with(|a| a.borrow_mut().replace(asked)));
        let out = render();
        let found = ASKED.with(|a| a.borrow_mut().as_mut().and_then(|a| a.found.take()));
        (out, found)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[doc(hidden)]
    pub fn lift_server<T, A>(id: &'static str, args: &A, f: impl FnOnce() -> T) -> Lifted<T>
    where
        T: serde::Serialize + Clone + 'static,
        A: serde::Serialize,
    {
        // the arguments are taken first: `f` may move what they were cloned from
        let args = serde_json::to_string(args);
        let val = f();
        if let (Ok(args), Ok(json)) = (args, serde_json::to_string(&val)) {
            let key = lift_key(id, &args);
            crate::ui::head::boot_text(&key, &json);
            crate::ui::ssr::lifted(&key, &json);
            ASKED.with(|a| {
                if let Some(asked) = a.borrow_mut().as_mut()
                    && asked.id == id
                    && serde_json::from_str::<serde_json::Value>(&args)
                        .is_ok_and(|v| v == asked.args)
                {
                    asked.found = Some(json);
                }
            });
        }
        Lifted(val)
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
        let body = serde_json::to_string(args).unwrap_or_else(|_| "null".to_string());
        let cache_key = lift_key(id, &body);
        let body = body.into_bytes();
        // what came with the answer for this navigation is newer than what the first page carried
        if let Some(text) =
            crate::ui::context::preloaded_lift(&cache_key).or_else(|| crate::web::boot(&cache_key))
            && let Ok(val) = serde_json::from_str::<T>(&text)
        {
            return Lifted(Some(val));
        }
        // with no route to build again there is nowhere to deliver a late value
        let Some(scope) = crate::ui::context::use_context::<super::LiftScope>() else {
            return Lifted(None);
        };
        if let Some(text) = scope.values.borrow().get(&cache_key) {
            return Lifted(text.as_deref().and_then(|t| serde_json::from_str(t).ok()));
        }
        let url = current_route_url();
        let id_str = id.to_string();
        let pending = Pending::new(scope.pending.clone());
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
                drop(pending);
                if text.is_some() {
                    scope.arrived.set(true);
                }
                // a failure is kept too, so that building again does not ask again
                scope.values.borrow_mut().insert(cache_key, text);
                // the last answer builds the route once, with everything there. With nothing
                // new it is left alone: building it again would only lose what is on screen
                if scope.pending.get() == 0 && scope.arrived.take() {
                    scope.version.update(|v| *v += 1);
                }
            },
        );
        Lifted(None)
    }

    /// One request on its way; dropped with the answer, or unanswered with its component
    #[cfg(target_arch = "wasm32")]
    struct Pending(std::rc::Rc<std::cell::Cell<u32>>);

    #[cfg(target_arch = "wasm32")]
    impl Pending {
        fn new(count: std::rc::Rc<std::cell::Cell<u32>>) -> Self {
            count.set(count.get() + 1);
            Self(count)
        }
    }

    #[cfg(target_arch = "wasm32")]
    impl Drop for Pending {
        fn drop(&mut self) {
            self.0.set(self.0.get().saturating_sub(1));
        }
    }
}

/// The lifted values of one route level, for a router: it provides this as context to what it
/// builds and builds again when [`version`](Self::version) changes, which is when a value that was
/// missing after a navigation has arrived
#[doc(hidden)]
#[derive(Clone)]
pub struct LiftScope {
    version: crate::ui::Sig<u32>,
    // only the browser waits for values
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pending: std::rc::Rc<std::cell::Cell<u32>>,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    arrived: std::rc::Rc<std::cell::Cell<bool>>,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    values: std::rc::Rc<std::cell::RefCell<std::collections::HashMap<String, Option<String>>>>,
}

impl LiftScope {
    #[allow(clippy::new_without_default)]
    pub fn new() -> LiftScope {
        LiftScope {
            version: crate::ui::signal(0),
            pending: Default::default(),
            arrived: Default::default(),
            values: Default::default(),
        }
    }

    pub fn version(&self) -> u32 {
        self.version.get()
    }

    /// Another route is being built: what was fetched for the last one is not kept
    pub fn forget(&self) {
        self.values.borrow_mut().clear();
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
pub use lift_rt::lift_server;
#[cfg(all(not(target_arch = "wasm32"), feature = "server"))]
pub(crate) use lift_rt::rendered_lift;
