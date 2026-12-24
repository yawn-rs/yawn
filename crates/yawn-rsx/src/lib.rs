//! The `.rsx` compiler.
//!
//! An `.rsx` file is Rust plus `component` items whose `view` is declarative markup:
//!
//! ```text
//! use crate::stepper::Stepper;
//!
//! component Counter() {
//!     let count = signal(0);
//!     <view>
//!         <button on:click={move || count.update(|c| *c += 1)}>"clicked {count} times"</button>
//!     </view>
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
pub mod blocks;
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
    /// CSS from the file's `<style>` blocks, one commented section per component
    pub css: String,
    /// Whether the file declares server functions, so that its module has `__yawn_server_fns`
    pub server_fns: bool,
    /// Where the `js { }` constructs are in the source
    pub js: Vec<std::ops::Range<usize>>,
}

/// The CSS of a `<style>` block: what is written in it for `css`, what `grass` makes of it for
/// `scss` and `sass`
fn style_css(
    source: &str,
    span: &std::ops::Range<usize>,
    lang: ast::StyleLang,
) -> Result<String, Diagnostic> {
    let text = &source[span.clone()];
    let syntax = match lang {
        ast::StyleLang::Css => return Ok(text.trim().to_string()),
        ast::StyleLang::Scss => grass::InputSyntax::Scss,
        ast::StyleLang::Sass => grass::InputSyntax::Sass,
    };
    let text = if lang == ast::StyleLang::Sass { dedent(text) } else { text.to_string() };
    let options =
        grass::Options::default().input_syntax(syntax).style(grass::OutputStyle::Expanded);
    grass::from_string(text, &options).map(|css| css.trim().to_string()).map_err(|e| {
        let message = e.to_string();
        let first = message.lines().next().unwrap_or("").trim_start_matches("Error: ").to_string();
        Diagnostic::new(first, span.clone()).label("this style does not compile")
    })
}

/// `text` without the indentation all its lines share, which the indented syntax needs
fn dedent(text: &str) -> String {
    let lines: Vec<&str> = text.lines().skip_while(|l| l.trim().is_empty()).collect();
    let indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    lines.iter().map(|l| l.get(indent..).unwrap_or("")).collect::<Vec<_>>().join("\n")
}

/// The selectors of the `<style>` blocks of a file that match no element of their component.
/// A file that does not parse has none, its error comes from [`compile`].
pub fn style_warnings(source: &str, path: &str) -> Vec<Diagnostic> {
    let Ok(file) = parser::parse(source) else { return Vec::new() };
    let mut out = Vec::new();
    for item in &file.items {
        if let ast::Item::Component(c) = item
            && let Some(span) = &c.style
            && c.style_lang == ast::StyleLang::Css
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

/// What a desktop window leaves out of a file: there is no JavaScript in it
pub fn desktop_warnings(source: &str, path: &str) -> Vec<Diagnostic> {
    let mut js = compile(source, path).map(|c| c.js).unwrap_or_default();
    js.sort_by_key(|s| s.start);
    js.dedup();
    js.into_iter()
        .map(|at| {
            Diagnostic::new("this `js` block does nothing on the desktop", at)
                .label("needs a browser")
                .help("a desktop window runs Rust only; write it in Rust, or keep it for the browser with `if !yawn::ui::host::is_desktop()`")
        })
        .collect()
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
    let (rust, map, js) = codegen::generate(source, &file, path, known)?;
    let mut css = String::new();
    for item in &file.items {
        if let ast::Item::Component(c) = item
            && let Some(span) = &c.style
        {
            let attr = scope::attribute(path, &c.name);
            let scoped = scope::scope(&style_css(source, span, c.style_lang)?, &attr);
            css.push_str(&format!("/* {path}: {} */\n{scoped}\n", c.name));
        }
    }
    let server_fns = file.items.iter().any(|i| matches!(i, ast::Item::ServerFn(_)));
    Ok(Compiled { rust, map, css, server_fns, js })
}
