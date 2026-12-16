//! The `.rsx` compiler.
//!
//! An `.rsx` file is Rust plus `component` items whose `view` is declarative markup:
//!
//! ```text
//! use crate::stepper::Stepper;
//!
//! component Counter() {
//!     let count = signal(0);
//!     view {
//!         <button on:click={move || count.update(|c| *c += 1)}>"clicked {count} times"</button>
//!     }
//! }
//! ```
//!
//! [`compile`] turns one file into a Rust module (plus a [`SourceMap`] so rustc errors can be
//! shown at their `.rsx` location); [`project::compile_project`] does it for every `.rsx` in a
//! project and writes the generated modules. The output only calls the target-agnostic
//! `yawn::ui` runtime, so the same components can later be rendered on the server.

pub mod api;
pub mod assets;
pub mod ast;
pub mod codegen;
pub mod diag;
pub mod ext_impl;
pub use huss_transform as hotfn;
pub mod manifest;
pub mod mirror;
pub mod parser;
pub mod project;
pub mod routes;
pub mod scan;
pub mod scope;
pub mod sourcemap;
pub mod split;
pub mod split_nodes;
pub mod vendor;

pub use diag::Diagnostic;
pub use sourcemap::SourceMap;

/// Result of compiling one `.rsx` file
#[derive(Debug, Clone)]
pub struct Compiled {
    pub rust: String,
    pub map: SourceMap,
    /// CSS from the file's `style { }` blocks, one commented section per component
    pub css: String,
    /// Whether the file declares server functions, so that its module has `__yawn_server_fns`
    pub server_fns: bool,
}

/// The selectors of the `style { }` blocks of a file that match no element of their component.
/// A file that does not parse has none, its error comes from [`compile`].
pub fn style_warnings(source: &str, path: &str) -> Vec<Diagnostic> {
    let Ok(file) = parser::parse(source) else { return Vec::new() };
    let mut out = Vec::new();
    for item in &file.items {
        if let ast::Item::Component(c) = item
            && let Some(span) = &c.style
        {
            let css = &source[span.clone()];
            let lead = css.len() - css.trim_start().len();
            let used = scope::used(&c.view, source);
            let attr = scope::attribute(path, &c.name);
            for miss in scope::scope_checked(css.trim(), &attr, Some(&used)).1 {
                let at = span.start + lead + scope::locate(&css[lead..], &miss);
                out.push(
                    Diagnostic::new(
                        format!("`{miss}` matches no element of `{}`", c.name),
                        at..at + miss.len(),
                    )
                    .label("no such element in this component")
                    .help("a selector reaches the elements of its own component; `:global(...)` reaches the rest"),
                );
            }
        }
    }
    out
}

/// Compiles the text of one `.rsx` file
pub fn compile(source: &str, path: &str) -> Result<Compiled, Diagnostic> {
    compile_with(source, path, &codegen::Registry::new())
}

/// [`compile`] for a file of a project: `known` says which props of the project's components may be
/// left out, so that `<Switch />` can omit them
pub fn compile_with(
    source: &str,
    path: &str,
    known: &codegen::Registry,
) -> Result<Compiled, Diagnostic> {
    let file = parser::parse(source)?;
    let (rust, map) = codegen::generate(source, &file, path, known)?;
    let mut css = String::new();
    for item in &file.items {
        if let ast::Item::Component(c) = item
            && let Some(span) = &c.style
        {
            let attr = scope::attribute(path, &c.name);
            let scoped = scope::scope(source[span.clone()].trim(), &attr);
            css.push_str(&format!("/* {path}: {} */\n{scoped}\n", c.name));
        }
    }
    let server_fns = file.items.iter().any(|i| matches!(i, ast::Item::ServerFn(_)));
    Ok(Compiled { rust, map, css, server_fns })
}
