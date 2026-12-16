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
