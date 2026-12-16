//! The answers [`RequestBuilder::cache`](super::RequestBuilder::cache) keeps, and how to drop them

#[cfg(all(not(target_arch = "wasm32"), feature = "server"))]
mod layer;
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(all(not(target_arch = "wasm32"), feature = "server"))]
pub use layer::ResponseCache;
#[cfg(not(target_arch = "wasm32"))]
pub(super) use native::send;
#[cfg(not(target_arch = "wasm32"))]
pub use native::{clear, expire_tag, observe_tags, revalidate_tag, set_limit};

/// The next request for an answer with this tag gets the old answer at once, and a new one is
/// fetched in the background. Reaches only the cache of this process.
#[cfg(target_arch = "wasm32")]
pub fn revalidate_tag(_tag: &str) {}

/// The next request for an answer with this tag waits for a new one. Reaches only the cache of this
/// process.
#[cfg(target_arch = "wasm32")]
pub fn expire_tag(_tag: &str) {}

/// Drops every answer
#[cfg(target_arch = "wasm32")]
pub fn clear() {}

/// The most bytes of answers the cache keeps (64 MiB until this is called)
#[cfg(target_arch = "wasm32")]
pub fn set_limit(_bytes: usize) {}

/// Calls `f(tag, expired)` whenever `revalidate_tag` (`expired` is false) or `expire_tag` (true) is
/// called
#[cfg(target_arch = "wasm32")]
pub fn observe_tags(_f: impl Fn(&str, bool) + Send + Sync + 'static) {}
