//! The language server of `.rsx` files: rust-analyzer behind a source map, plus HTML and CSS
//! completion. `yawn lsp` and the `yawn-lsp` binary both run [`server::run`].

mod complete;
mod context;
mod format;
mod index;
mod js;
mod mask;
mod mirror;
mod ontype;
mod position;
pub mod server;
mod symbols;
mod tailwind;
mod trace;
mod web;
