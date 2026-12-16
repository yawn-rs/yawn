//! `<Image>`: images of `assets/` and of other servers, resized by the application's own server and
//! sent in the format the browser accepts.
//!
//! ```ignore
//! <Image src={asset("hero.jpg")} width={1200} height={600} alt="..." />
//! ```
//!
//! Serve the images from `src/server.rs`:
//!
//! ```ignore
//! pub fn configure(app: yawn::server::App) -> yawn::server::App {
//!     app.merge(yawn_image::router())
//! }
//! ```
//!
//! What may be fetched and sent is set in the `[images]` section of `Yawn.toml`.

yawn::rsx_modules!();

mod layout;
mod source;

#[cfg(not(target_arch = "wasm32"))]
mod endpoint;

pub use crate::image::Image;
pub use crate::source::Source;
#[cfg(not(target_arch = "wasm32"))]
pub use endpoint::router;
