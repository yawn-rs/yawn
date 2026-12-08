//! Replaces the body of a component while the page runs (dev builds only).
//!
//! With `[dev] dynamic` a generated component renders through [`entry`]: when a body was
//! [`register`]ed under the component's type name it runs that one, otherwise the body compiled
//! into the app does. A module loaded later (see `yawn dev`) registers new bodies, so editing a
//! component rebuilds that module and not the app.

pub use huss_runtime::*;

/// Makes `body` the one `T` renders with from now on
pub fn register<T>(name: &str, body: fn(T) -> crate::ui::View) {
    register_raw(name, body as usize);
}

/// The body registered for `T`, if a loaded module replaced it
pub fn entry<T>(name: &str) -> Option<fn(T) -> crate::ui::View> {
    // SAFETY: only `register` stores values, and it stores a `fn(T) -> View` under the name of
    // exactly that `T`.
    entry_raw(name).map(|p| unsafe { std::mem::transmute::<usize, fn(T) -> crate::ui::View>(p) })
}

/// Builds the application again with the bodies registered now, keeping the signals' values. The
/// development client calls it after it loaded new modules.
#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
#[unsafe(no_mangle)]
pub extern "C" fn __yawn_hot_refresh() {
    crate::web::remount();
}

/// Memory for the data and stack of a module loaded later (see `yawn dev`)
#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
#[unsafe(no_mangle)]
pub extern "C" fn __yawn_alloc(size: usize, align: usize) -> *mut u8 {
    // SAFETY: the loader passes a non-zero size and a power of two alignment
    unsafe { std::alloc::alloc(std::alloc::Layout::from_size_align_unchecked(size, align)) }
}

