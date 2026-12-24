use crate::ast::*;
use crate::diag::{Diagnostic, LineIndex};
use crate::parser::validate_expr;
use crate::scan;
use crate::sourcemap::{LineOrigin, SourceMap};

type Result<T> = std::result::Result<T, Diagnostic>;

const RT: &str = "__rt";

struct Writer<'a> {
    src: &'a str,
    index: LineIndex,
    text: String,
    lines: Vec<LineOrigin>,
    col: usize,
    indent: usize,
    default_origin: (u32, u32),
    /// Where the `js` constructs are in the source
    js: Vec<Span>,
}

impl<'a> Writer<'a> {
    fn new(src: &'a str) -> Self {
        let mut w = Writer {
            src,
            index: LineIndex::new(src),
            text: String::new(),
            lines: Vec::new(),
            col: 0,
            indent: 0,
            default_origin: (1, 1),
            js: Vec::new(),
        };
        w.start_line();
        w
    }

    fn start_line(&mut self) {
        self.lines.push(LineOrigin {
            src_line: self.default_origin.0,
            src_col: self.default_origin.1,
            gen_col: 0,
            exact: false,
        });
    }

    fn origin(&mut self, offset: usize) {
        let (l, c) = self.index.position(self.src, offset);
        self.default_origin = (l as u32, c as u32);
        let cur = self.lines.last_mut().unwrap();
        if !cur.exact && self.col == self.indent * 4 {
            cur.src_line = l as u32;
            cur.src_col = c as u32;
        }
    }

    fn raw(&mut self, s: &str) {
        for (i, piece) in s.split('\n').enumerate() {
            if i > 0 {
                self.newline_raw();
            }
            self.text.push_str(piece);
            self.col += piece.chars().count();
        }
    }

    fn newline_raw(&mut self) {
        self.text.push('\n');
        self.col = 0;
        self.start_line();
    }

    fn nl(&mut self) {
        self.newline_raw();
        let pad = "    ".repeat(self.indent);
        self.text.push_str(&pad);
        self.col = pad.len();
    }

    /// Copies Rust text from the source. A `js { }` inside it becomes a call that runs the
    /// JavaScript, the text around it is copied unchanged.
    fn verbatim(&mut self, range: &Span) {
        let mut found = Vec::new();
        if self.src[range.clone()].contains("js") {
            let limited = &self.src[..range.end];
            let mut i = range.start;
            while i < range.end {
                let Ok((kind, end)) = scan::token(limited, i) else { break };
                if kind == scan::Kind::Js
                    && let Ok(Some(js)) = scan::js_at(limited, i)
                {
                    found.push((i, js));
                }
                i = end;
            }
        }
        let mut at = range.start;
        for (start, js) in found {
            if start > at {
                self.verbatim_plain(&(at..start));
            }
            self.js.push(start..start + 2);
            let suffix = JsSuffix::after(&self.src[js.end..range.end]);
            let code = js_code(self.src, &js, suffix.awaited);
            let call = format!("::yawn::js::{}({}, {})", suffix.function(), code.block, code.args);
            let rest = self.src[js.end..range.end].trim_start();
            if suffix.open {
                self.raw(&format!("({call})"));
            } else if rest.is_empty() || rest.starts_with([';', '}', ')', ',', ']']) {
                self.raw(&call);
            } else {
                self.raw(&format!("{{ {call} }}"));
            }
            at = js.end;
        }
        if at < range.end {
            self.verbatim_plain(&(at..range.end));
        }
    }

    fn verbatim_plain(&mut self, range: &Span) {
        let text = &self.src[range.clone()];
        let (l, c) = self.index.position(self.src, range.start);
        for (i, piece) in text.split('\n').enumerate() {
            if i > 0 {
                self.newline_raw();
                *self.lines.last_mut().unwrap() = LineOrigin {
                    src_line: l as u32 + i as u32,
                    src_col: 1,
                    gen_col: 1,
                    exact: true,
                };
            } else {
                *self.lines.last_mut().unwrap() = LineOrigin {
                    src_line: l as u32,
                    src_col: c as u32,
                    gen_col: self.col as u32 + 1,
                    exact: true,
                };
            }
            self.text.push_str(piece);
            self.col += piece.chars().count();
        }
    }
}

struct Gen<'a> {
    src: &'a str,
    w: Writer<'a>,
    counter: usize,
    loops: Vec<String>,
    params: Vec<String>,
    locals: Vec<String>,
    known: &'a Registry,
    path: &'a str,
    /// The attribute that marks the elements of the component being generated, when it has a
    /// `<style>` block
    scope: Option<String>,
}

/// The props each component of the project may leave out, by component name
/// What a call site needs to know of a component: which props may be left out, and which take any
/// value that converts to their type
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Known {
    pub defaults: Vec<String>,
    pub into: Vec<String>,
}

impl Known {
    pub fn defaults(defaults: Vec<String>) -> Known {
        Known { defaults, into: Vec::new() }
    }
}

pub type Registry = std::collections::BTreeMap<String, Known>;

/// Whether the type of `expr` is decided by where it goes, so that converting it would leave it
/// without one: closures, `.into()`, `None`, `Default::default()`...
fn needs_its_target(expr: &str) -> bool {
    let e = expr.trim();
    e.starts_with('|')
        || e.starts_with("move |")
        || e.starts_with("move|")
        || e.starts_with("async")
        || e == "None"
        || e.starts_with("Default::default")
        || e.starts_with("vec![]")
        || e.ends_with("::new()")
        || e.ends_with("::default()")
        || [
            ".into()",
            ".try_into()",
            ".parse()",
            ".collect()",
            ".default()",
            ".unwrap_or_default()",
        ]
        .iter()
        .any(|t| e.ends_with(t))
}

pub fn generate(
    src: &str,
    file: &File,
    source_path: &str,
    known: &Registry,
) -> Result<(String, SourceMap, Vec<Span>)> {
    let mut g = Gen {
        src,
        w: Writer::new(src),
        counter: 0,
        loops: Vec::new(),
        params: Vec::new(),
        locals: Vec::new(),
        known,
        path: source_path,
        scope: None,
    };
    g.w.raw(&format!(
        "// @generated by yawn-rsx from {source_path}. Do not edit; changes are overwritten."
    ));
    g.w.nl();
    g.w.raw("#[allow(unused_imports)]");
    g.w.nl();
    g.w.raw("use ::yawn::ui::prelude::*;");
    g.w.nl();
    g.w.raw(&format!("#[allow(unused_imports)]\nuse ::yawn::ui::rt as {RT};\n"));
    for item in &file.items {
        match item {
            Item::Rust(range) => g.w.verbatim(range),
            Item::Component(c) => g.component(c)?,
            Item::ServerFn(f) => g.server_fn(f)?,
        }
    }
    g.server_routes(file);
    g.w.raw("\n");
    let map = SourceMap { source: source_path.to_string(), lines: g.w.lines };
    Ok((g.w.text, map, g.w.js))
}

impl Gen<'_> {
    /// Two functions of one signature: the server's runs the body, the client's sends the
    /// arguments to it. Both return `Result`, so a component that calls one compiles for SSR too.
    fn server_fn(&mut self, f: &ServerFn) -> Result<()> {
        self.scope = None;
        self.w.origin(f.name_span.start);
        // `-> View` or `-> Result<View, E>` declares markup: what is sent and returned is its `Html`
        let ret_text = f.ret.as_ref().map(|t| self.src[t.clone()].trim().to_string());
        let ret_emit = ret_text
            .as_ref()
            .map(|t| if returns_view(t) { t.replacen("View", "Html", 1) } else { t.clone() });
        for server in [true, false] {
            if !self.w.text.ends_with('\n') {
                self.w.raw("\n");
            }
            // `Ok(body)` keeps a body that doesn't match the return type an error, `()` included
            let attrs = if server {
                "#[cfg(not(target_arch = \"wasm32\"))]\n#[allow(clippy::unit_arg, clippy::redundant_closure, unused_parens, unused_braces)]"
            } else {
                "#[cfg(target_arch = \"wasm32\")]"
            };
            self.w.raw(&format!("{attrs}\npub async fn {}(", f.name));
            for (i, p) in f.params.iter().enumerate() {
                if i > 0 {
                    self.w.raw(", ");
                }
                // the client only forwards the arguments: a `mut` would be unused there
                self.w.verbatim(if server { &p.span } else { &p.decl });
            }
            self.w.raw(") -> ::core::result::Result<");
            match (&f.ret, &ret_emit) {
                (Some(t), Some(e)) if e.as_str() == self.src[t.clone()].trim() => {
                    self.w.verbatim(t)
                }
                (Some(_), Some(e)) => self.w.raw(e),
                _ => self.w.raw("()"),
            }
            self.w.raw(", ::yawn::fns::Error> {");
            if server {
                // taken from the request before the body runs: the body's own `?` is not ours
                for e in &f.extractors {
                    self.w.raw(&format!(" let {} = match ::yawn::fns::extract::<", e.name));
                    self.w.verbatim(&e.ty);
                    self.w.raw(">().await { ::core::result::Result::Ok(v) => v, ::core::result::Result::Err(e) => return ::core::result::Result::Err(e) };");
                }
                match &f.view {
                    Some(v) => {
                        let plain = ret_emit.as_deref().is_some_and(|t| t.starts_with("Html"));
                        self.w.raw(" ::core::result::Result::Ok(async move {");
                        self.w.verbatim(&v.setup);
                        let root = self.fresh("__f");
                        self.w.raw(if plain {
                            " ::yawn::fns::Html::render_with(move || {"
                        } else {
                            " ::core::result::Result::Ok(::yawn::fns::Html::render_with(move || {"
                        });
                        self.w.raw(&format!(" let mut {root} = {RT}::Frag::new();"));
                        self.children(&v.nodes, &format!("&mut {root}"))?;
                        self.w.raw(&format!(" {root}.finish() }})"));
                        if !plain {
                            self.w.raw(")");
                        }
                        self.w.raw(" }.await) }");
                    }
                    None => {
                        self.w.raw(" ::core::result::Result::Ok(async move ");
                        self.w.verbatim(&f.body);
                        self.w.raw(".await) }");
                    }
                }
            } else {
                let args: String = f.params.iter().map(|p| format!("{}, ", p.name)).collect();
                self.w.raw(&format!(
                    " ::yawn::fns::call::<::yawn::fns::codec::{}, _, _>(::yawn::fns::Method::{}, ::core::module_path!(), \"{}\", &({args})).await }}",
                    f.encoding.marker(),
                    f.method.variant(),
                    f.name
                ));
            }
        }
        self.w.raw("\n");
        if f.encoding == Encoding::Bits {
            self.pipelined(f);
        }
        Ok(())
    }

    /// `name_p`: the call as a [`Pending`](yawn::fns::Pending) whose arguments may be pieces of the
    /// answers of earlier calls. In the browser it joins the batch of the tick; on the server it
    /// runs the function where it is.
    fn pipelined(&mut self, f: &ServerFn) {
        let ret_emit = f.ret.as_ref().map(|t| {
            let t = self.src[t.clone()].trim();
            if returns_view(t) { t.replacen("View", "Html", 1) } else { t.to_string() }
        });
        let w = &mut self.w;
        for server in [true, false] {
            w.raw(if server {
                "#[cfg(not(target_arch = \"wasm32\"))]\n"
            } else {
                "#[cfg(target_arch = \"wasm32\")]\n"
            });
            w.raw(&format!("pub fn {}_p(", f.name));
            for (i, p) in f.params.iter().enumerate() {
                if i > 0 {
                    w.raw(", ");
                }
                w.raw(&format!("{}: impl ::yawn::fns::IntoArg<", p.name));
                w.verbatim(&p.ty);
                w.raw(">");
            }
            w.raw(") -> ::yawn::fns::Pending<");
            match &ret_emit {
                Some(t) => w.raw(t),
                None => w.raw("()"),
            }
            w.raw("> {");
            if server {
                for p in &f.params {
                    w.raw(&format!(" let {} = ::yawn::fns::IntoArg::<", p.name));
                    w.verbatim(&p.ty);
                    w.raw(&format!(">::value({});", p.name));
                }
                w.raw(" ::yawn::fns::pending(async move {");
                for p in &f.params {
                    w.raw(&format!(" let {} = {}.await?;", p.name, p.name));
                }
                let args: Vec<&str> = f.params.iter().map(|p| p.name.as_str()).collect();
                w.raw(&format!(" {}({}).await }}) }}", f.name, args.join(", ")));
            } else {
                // `mut` only when parts get added, so a fn with no args doesn't warn
                let binding = if f.params.is_empty() { "args" } else { "mut args" };
                w.raw(&format!(" let {binding} = ::yawn::fns::ArgBuilder::new::<("));
                for p in &f.params {
                    w.verbatim(&p.ty);
                    w.raw(", ");
                }
                w.raw(")>();");
                for p in &f.params {
                    w.raw(" ::yawn::fns::IntoArg::<");
                    w.verbatim(&p.ty);
                    w.raw(&format!(">::part({}, &mut args);", p.name));
                }
                w.raw(" ::yawn::fns::pipe::<");
                match &ret_emit {
                    Some(t) => w.raw(t),
                    None => w.raw("()"),
                }
                w.raw(&format!(
                    ">(::yawn::fns::Method::{}, ::core::module_path!(), \"{}\", args) }}",
                    f.method.variant(),
                    f.name
                ));
            }
            w.raw("\n");
        }
    }

    /// `__yawn_server_fns`, which adds the file's server functions to the server's routes. The
    /// client's call builds the same URL from the same `module_path!()`.
    fn server_routes(&mut self, file: &File) {
        let names: Vec<(String, Method, Encoding)> = file
            .items
            .iter()
            .filter_map(|i| {
                if let Item::ServerFn(f) = i {
                    Some((f.name.clone(), f.method, f.encoding))
                } else {
                    None
                }
            })
            .collect();
        if names.is_empty() {
            return;
        }
        let w = &mut self.w;
        w.raw("\n#[cfg(not(target_arch = \"wasm32\"))]\n#[doc(hidden)]\n#[allow(clippy::let_and_return)]\npub fn __yawn_server_fns(r: ::yawn::server::axum::Router) -> ::yawn::server::axum::Router {");
        for (name, method, encoding) in names {
            w.raw(&format!(
                "\n    let r = ::yawn::fns::route::<::yawn::fns::codec::{}, _, _>(r, &::yawn::fns::url(::core::module_path!(), \"{name}\"), ::yawn::fns::Method::{}, {name});",
                encoding.marker(),
                method.variant()
            ));
        }
        w.raw("\n    r\n}");
    }

    fn fresh(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}{}", self.counter)
    }

    fn component(&mut self, c: &Component) -> Result<()> {
        self.scope = c.style.as_ref().map(|_| crate::scope::attribute(self.path, &c.name));
        let w = &mut self.w;
        w.origin(c.name_span.start);
        // Doc comments and attributes written above `component` end up on the struct.
        if !w.text.ends_with('\n') {
            w.raw("\n");
        }
        if c.params.is_empty() {
            w.raw("#[derive(Default)]\n");
        }
        w.raw(&format!("pub struct {}", c.name));
        if let Some(g) = &c.generics {
            w.verbatim(g);
        }
        where_clause(w, c);
        w.raw(" {");
        w.indent += 1;
        for p in &c.params {
            w.nl();
            w.origin(p.span.start);
            w.raw("pub ");
            w.verbatim(&p.decl);
            w.raw(",");
        }
        w.indent -= 1;
        w.nl();
        w.origin(c.name_span.start);
        w.raw("}\n\n");
        if c.params.iter().any(|p| p.default.is_some()) {
            w.raw("#[allow(non_snake_case, clippy::all)]\n");
            impl_head(w, c, "");
            w.raw("\n");
            for p in &c.params {
                if let Some(d) = &p.default {
                    // the marker ties `Self` to the props being built: `List::__default_sep()`
                    // alone leaves the `T` of `List<T>` unknown when `sep` doesn't mention it
                    w.raw(&format!(
                        "    #[doc(hidden)]\n    pub fn __default_{}(_: ::core::marker::PhantomData<Self>) -> ",
                        p.name
                    ));
                    w.verbatim(&p.ty);
                    w.raw(" { ");
                    w.origin(d.start);
                    w.verbatim(d);
                    w.raw(" }\n");
                }
            }
            w.raw("}\n\n");
        }
        w.raw("#[allow(unused_parens, unused_braces, unused_mut, clippy::all)]\n");
        // the registry is filled at startup, before any `T` is known. The code of `List<u8>` is
        // in whatever renders it, and a side module with that code swaps it
        let dynamic = dynamic() && c.generics.is_none() && c.where_clause.is_none();
        if dynamic {
            w.raw(&format!(
                "impl {} {{\n    #[doc(hidden)]\n    pub fn __yawn_body(self) -> ::yawn::ui::View {{\n        {BODY_BEGIN}",
                c.name
            ));
        } else {
            impl_head(w, c, "::yawn::ui::Component for ");
            w.raw("\n    fn render(self) -> ::yawn::ui::View {");
        }
        w.indent = 2;
        if !c.params.is_empty() {
            w.nl();
            let names: Vec<_> = c.params.iter().map(|p| p.name.as_str()).collect();
            w.raw(&format!("let Self {{ {} }} = self;", names.join(", ")));
        }
        w.nl();
        w.verbatim(&c.setup);
        w.nl();
        let outer_params = self.params.len();
        let outer_locals = self.locals.len();
        if c.generics.is_none() {
            for p in &c.params {
                let ty = &self.src[p.ty.clone()];
                if !ty.contains("Children")
                    && !ty.contains("Attrs")
                    && !ty.contains("Fn")
                    && !ty.contains("dyn ")
                    && !ty.contains("impl ")
                    && !ty.contains("Box<")
                {
                    self.params.push(p.name.clone());
                }
            }
        }
        self.locals.extend(setup_locals(&self.src[c.setup.clone()]));
        let root = self.fresh("__f");
        self.w.raw(&format!("let mut {root} = {RT}::Frag::new();"));
        self.children(&c.view, &format!("&mut {root}"))?;
        self.params.truncate(outer_params);
        self.locals.truncate(outer_locals);
        self.w.nl();
        self.w.raw(&format!("{root}.finish()"));
        if dynamic {
            self.w.nl();
            self.w.raw(BODY_END);
        }
        self.w.indent = 1;
        self.w.nl();
        self.w.raw("}");
        self.w.indent = 0;
        self.w.nl();
        self.w.raw("}\n");
        if dynamic {
            let name = &c.name;
            let mut sig: u64 = 0xcbf29ce484222325;
            for p in &c.params {
                for b in p.name.as_bytes() {
                    sig ^= *b as u64;
                    sig = sig.wrapping_mul(0x100000001b3);
                }
                sig ^= b':' as u64;
                sig = sig.wrapping_mul(0x100000001b3);
                for b in self.src[p.ty.start..p.ty.end].bytes().filter(|b| !b.is_ascii_whitespace())
                {
                    sig ^= b as u64;
                    sig = sig.wrapping_mul(0x100000001b3);
                }
                sig ^= b',' as u64;
                sig = sig.wrapping_mul(0x100000001b3);
            }
            let key = format!("concat!(module_path!(), \"::{name}#{sig:016x}\")");
            self.w.raw(&format!(
                "\n#[allow(unused_parens, unused_braces, unused_mut, clippy::all)]\nimpl {name} {{\n    #[doc(hidden)]\n    pub fn __yawn_register() {{\n        ::yawn::dynamic::register::<Self>({key}, Self::__yawn_body);\n    }}\n}}\n\n#[cfg(target_os = \"linux\")]\n#[allow(non_upper_case_globals)]\n#[used]\n#[unsafe(link_section = \".init_array\")]\nstatic __YAWN_REGISTER_{name}: extern \"C\" fn() = {{\n    extern \"C\" fn register() {{\n        {name}::__yawn_register();\n    }}\n    register\n}};\n\n#[cfg(target_os = \"macos\")]\n#[allow(non_upper_case_globals)]\n#[used]\n#[unsafe(link_section = \"__DATA,__mod_init_func\")]\nstatic __YAWN_REGISTER_MAC_{name}: extern \"C\" fn() = {{\n    extern \"C\" fn register() {{\n        {name}::__yawn_register();\n    }}\n    register\n}};\n\n#[allow(unused_parens, unused_braces, unused_mut, clippy::all)]\nimpl ::yawn::ui::Component for {name} {{\n    fn render(self) -> ::yawn::ui::View {{\n        match ::yawn::dynamic::entry::<Self>({key}) {{\n            Some(f) => f(self),\n            None => Self::__yawn_body(self),\n        }}\n    }}\n}}\n"
            ));
        }
        Ok(())
    }

    fn spans_of(nodes: &[Node], out: &mut Vec<Span>) {
        for n in nodes {
            match n {
                Node::Expr(s) => out.push(s.clone()),
                Node::Text(t) => Self::text_spans(t, out),
                Node::Slot(..) => {}
                Node::Element(e) => {
                    for a in &e.attrs {
                        match &a.value {
                            AttrValue::Flag => {}
                            AttrValue::Text(t) => Self::text_spans(t, out),
                            AttrValue::Expr(s) => out.push(s.clone()),
                        }
                    }
                    Self::spans_of(&e.children, out);
                }
                Node::If(i) => {
                    out.push(i.cond.clone());
                    Self::spans_of(&i.then, out);
                    if let Some(o) = &i.otherwise {
                        Self::spans_of(o, out);
                    }
                }
                Node::Match(m) => {
                    out.push(m.scrutinee.clone());
                    for a in &m.arms {
                        out.extend(a.guard.clone());
                        Self::spans_of(&a.body, out);
                    }
                }
                Node::For(f) => {
                    out.push(f.iter.clone());
                    out.push(f.key.clone());
                    Self::spans_of(&f.body, out);
                }
            }
        }
    }

    fn slots_of(nodes: &[Node], out: &mut Vec<String>) {
        for n in nodes {
            match n {
                Node::Slot(_, name) => {
                    let s = name.clone().unwrap_or_else(|| "children".to_string());
                    if !out.contains(&s) {
                        out.push(s);
                    }
                }
                Node::Element(e) => Self::slots_of(&e.children, out),
                Node::If(i) => {
                    Self::slots_of(&i.then, out);
                    if let Some(o) = &i.otherwise {
                        Self::slots_of(o, out);
                    }
                }
                Node::Match(m) => {
                    for a in &m.arms {
                        Self::slots_of(&a.body, out);
                    }
                }
                Node::For(f) => Self::slots_of(&f.body, out),
                Node::Expr(_) | Node::Text(_) => {}
            }
        }
    }

    fn cloned_with_slots(
        &mut self,
        spans: &[Span],
        slots: &[String],
        body: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let mut used = self.used_loops(spans);
        for v in self.used_locals(spans) {
            if !used.contains(&v) {
                used.push(v);
            }
        }
        for s in slots {
            if !used.contains(s) {
                used.push(s.clone());
            }
        }
        if used.is_empty() {
            return body(self);
        }
        let lets: String =
            used.iter().map(|v| format!("let {v} = ::core::clone::Clone::clone(&{v}); ")).collect();
        self.w.raw(&format!("{{ {lets}"));
        body(self)?;
        self.w.raw(" }");
        Ok(())
    }

    fn text_spans(t: &Text, out: &mut Vec<Span>) {
        for p in &t.parts {
            if let Part::Interp { expr, .. } = p {
                out.push(expr.clone());
            }
        }
    }

    fn used_loops(&self, spans: &[Span]) -> Vec<String> {
        self.loops
            .iter()
            .filter(|v| spans.iter().any(|s| scan::mentions(&self.src[s.clone()], v)))
            .cloned()
            .collect()
    }

    /// The setup locals the spans mention anywhere (`!list.is_empty()`, `list.len()`, `{list}`), so the closure made for them
    /// takes a copy and the local stays usable for the next one.
    fn used_locals(&self, spans: &[Span]) -> Vec<String> {
        self.locals
            .iter()
            .filter(|v| {
                spans.iter().any(|s| {
                    let text = &self.src[s.clone()];
                    // A span that declares its own `let v` is talking about that one; the setup's may be gone by then (moved into a handler).
                    scan::mentions(text, v) && !scan::binds(text, v)
                })
            })
            .cloned()
            .collect()
    }

    fn is_cloneable_ident(&self, span: &Span) -> bool {
        let name = self.src[span.clone()].trim();
        !name.is_empty()
            && (self.locals.iter().any(|v| v == name)
                || self.params.iter().any(|v| v == name)
                || self.loops.iter().any(|v| v == name))
    }

    fn cloned(&mut self, spans: &[Span], body: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let mut used = self.used_loops(spans);
        for v in self.used_locals(spans) {
            if !used.contains(&v) {
                used.push(v);
            }
        }
        if used.is_empty() {
            return body(self);
        }
        let lets: String =
            used.iter().map(|v| format!("let {v} = ::core::clone::Clone::clone(&{v}); ")).collect();
        self.w.raw(&format!("{{ {lets}"));
        body(self)?;
        self.w.raw(" }");
        Ok(())
    }

    fn cloned_with_params(
        &mut self,
        spans: &[Span],
        body: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let mut used = self.used_loops(spans);
        for v in self.used_locals(spans) {
            if !used.contains(&v) {
                used.push(v);
            }
        }
        for v in &self.params {
            if !used.contains(v) && spans.iter().any(|s| scan::mentions(&self.src[s.clone()], v)) {
                used.push(v.clone());
            }
        }
        if used.is_empty() {
            return body(self);
        }
        let lets: String =
            used.iter().map(|v| format!("let {v} = ::core::clone::Clone::clone(&{v}); ")).collect();
        self.w.raw(&format!("{{ {lets}"));
        body(self)?;
        self.w.raw(" }");
        Ok(())
    }

    /// The `js` construct that is all of `span`
    fn whole_js(&self, span: &Span) -> Option<scan::Js> {
        let text = self.src.get(..span.end)?;
        let start =
            span.start + (self.src[span.clone()].len() - self.src[span.clone()].trim_start().len());
        let js = scan::js_at(text, start).ok().flatten()?;
        (self.src[js.end..span.end].trim().is_empty()).then_some(js)
    }

    fn expr(&mut self, span: &Span) -> Result<()> {
        let plain = validate_expr(self.src, span.clone())?;
        self.w.raw(if plain { "(" } else { "{" });
        self.w.verbatim(span);
        self.w.raw(if plain { ")" } else { "}" });
        Ok(())
    }

    fn format(&mut self, t: &Text) -> Result<()> {
        let mut fmt = String::new();
        for p in &t.parts {
            match p {
                Part::Lit(s) => fmt.push_str(&self.src[s.clone()]),
                Part::Interp { spec: None, .. } => fmt.push_str("{}"),
                Part::Interp { spec: Some(s), .. } => {
                    fmt.push_str(&format!("{{:{}}}", &self.src[s.clone()]))
                }
            }
        }
        self.w.raw(&format!("::std::format!(\"{fmt}\""));
        for p in &t.parts {
            if let Part::Interp { expr, .. } = p {
                self.w.raw(", ");
                self.expr(expr)?;
            }
        }
        self.w.raw(")");
        Ok(())
    }

    fn static_str(&mut self, t: &Text) {
        let lit = self.src[t.span.clone()].replace("{{", "{").replace("}}", "}");
        self.w.raw(&lit);
    }

    fn children(&mut self, nodes: &[Node], sink: &str) -> Result<()> {
        for n in nodes {
            self.node(n, sink)?;
        }
        Ok(())
    }

    fn node(&mut self, node: &Node, sink: &str) -> Result<()> {
        match node {
            Node::Text(t) => {
                self.w.nl();
                self.w.origin(t.span.start);
                self.w.raw(&format!("{RT}::add({sink}, "));
                if t.is_static() {
                    self.w.raw(&format!("{RT}::text_lit("));
                    self.static_str(t);
                    self.w.raw(")");
                } else {
                    let mut spans = Vec::new();
                    Self::text_spans(t, &mut spans);
                    self.w.raw(&format!("{RT}::text_fmt("));
                    self.cloned(&spans, |g| {
                        g.w.raw("move || ");
                        g.format(t)
                    })?;
                    self.w.raw(")");
                }
                self.w.raw(");");
            }
            Node::Expr(span) => {
                self.w.nl();
                self.w.origin(span.start);
                self.w.raw(&format!("{RT}::add({sink}, {RT}::dyn_child("));
                self.cloned(std::slice::from_ref(span), |g| {
                    g.w.raw("move || ");
                    g.expr(span)
                })?;
                self.w.raw("));");
            }
            Node::Slot(span, name) => {
                self.w.nl();
                self.w.origin(span.start);
                self.w.raw(&format!(
                    "{RT}::add({sink}, {}.view());",
                    name.as_deref().unwrap_or("children")
                ));
            }
            Node::If(i) => {
                self.w.nl();
                self.w.origin(i.span.start);
                self.if_node(i, sink)?;
            }
            Node::Match(m) => {
                self.w.nl();
                self.w.origin(m.span.start);
                self.match_node(m, sink)?;
            }
            Node::For(f) => {
                self.w.nl();
                self.w.origin(f.span.start);
                self.for_node(f, sink)?;
            }
            Node::Element(e) if e.is_component => self.component_use(e, sink)?,
            Node::Element(e) => self.element(e, sink)?,
        }
        Ok(())
    }

    fn builder(&mut self, nodes: &[Node]) -> Result<()> {
        let f = self.fresh("__f");
        self.w.raw("move || {");
        self.w.indent += 1;
        self.w.nl();
        self.w.raw(&format!("let mut {f} = {RT}::Frag::new();"));
        self.children(nodes, &format!("&mut {f}"))?;
        self.w.nl();
        self.w.raw(&format!("{f}.finish()"));
        self.w.indent -= 1;
        self.w.nl();
        self.w.raw("}");
        Ok(())
    }

    fn if_node(&mut self, i: &If, sink: &str) -> Result<()> {
        if let Some((pat, value)) = &i.binding {
            return self.if_let_node(i, pat, value, sink);
        }
        self.w.raw(&format!("{RT}::add({sink}, {RT}::show("));
        self.w.indent += 1;
        self.w.nl();
        self.cloned(std::slice::from_ref(&i.cond), |g| {
            g.w.raw("move || ");
            g.expr(&i.cond)
        })?;
        self.w.raw(",");
        self.w.nl();
        let mut spans = Vec::new();
        let mut slots = Vec::new();
        Self::spans_of(&i.then, &mut spans);
        Self::slots_of(&i.then, &mut slots);
        self.cloned_with_slots(&spans, &slots, |g| g.builder(&i.then))?;
        self.w.raw(",");
        self.w.nl();
        match &i.otherwise {
            None => self.w.raw(&format!("|| {RT}::View::empty()")),
            Some(nodes) => {
                let mut spans = Vec::new();
                let mut slots = Vec::new();
                Self::spans_of(nodes, &mut spans);
                Self::slots_of(nodes, &mut slots);
                self.cloned_with_slots(&spans, &slots, |g| g.builder(nodes))?;
            }
        }
        self.w.indent -= 1;
        self.w.nl();
        self.w.raw("));");
        Ok(())
    }

    fn if_let_node(&mut self, i: &If, pat: &Span, value: &Span, sink: &str) -> Result<()> {
        let key = self.fresh("__v");
        let mut spans = Vec::new();
        let mut slots = Vec::new();
        Self::spans_of(&i.then, &mut spans);
        Self::slots_of(&i.then, &mut slots);
        if let Some(o) = &i.otherwise {
            Self::spans_of(o, &mut spans);
            Self::slots_of(o, &mut slots);
        }
        self.w.raw(&format!("{RT}::add({sink}, "));
        self.cloned_with_slots(&spans, &slots, |g| {
            g.w.raw(&format!("{RT}::switch("));
            g.w.indent += 1;
            g.w.nl();
            g.cloned(std::slice::from_ref(value), |g| {
                g.w.raw("move || ");
                g.expr(value)
            })?;
            g.w.raw(",");
            g.w.nl();
            g.w.raw(&format!("move |{key}| "));
            g.w.raw("if let ");
            g.w.verbatim(pat);
            g.w.raw(&format!(" = {key} "));
            let outer = g.loops.len();
            g.loops.extend(pattern_vars(&g.src[pat.clone()]));
            g.block(&i.then)?;
            g.loops.truncate(outer);
            g.w.raw(" else ");
            match &i.otherwise {
                None => g.w.raw(&format!("{{ {RT}::View::empty() }}")),
                Some(nodes) => g.block(nodes)?,
            }
            g.w.indent -= 1;
            g.w.nl();
            g.w.raw(")");
            Ok(())
        })?;
        self.w.raw(");");
        Ok(())
    }

    fn match_node(&mut self, m: &Match, sink: &str) -> Result<()> {
        let key = self.fresh("__v");
        let mut spans = Vec::new();
        let mut slots = Vec::new();
        for a in &m.arms {
            spans.extend(a.guard.clone());
            Self::spans_of(&a.body, &mut spans);
            Self::slots_of(&a.body, &mut slots);
        }
        self.w.raw(&format!("{RT}::add({sink}, "));
        self.cloned_with_slots(&spans, &slots, |g| {
            g.w.raw(&format!("{RT}::switch("));
            g.w.indent += 1;
            g.w.nl();
            g.cloned(std::slice::from_ref(&m.scrutinee), |g| {
                g.w.raw("move || ");
                g.expr(&m.scrutinee)
            })?;
            g.w.raw(",");
            g.w.nl();
            g.w.raw(&format!("move |{key}| match {key} {{"));
            g.w.indent += 1;
            for a in &m.arms {
                g.w.nl();
                g.w.verbatim(&a.pat);
                if let Some(guard) = &a.guard {
                    g.w.raw(" if ");
                    g.expr(guard)?;
                }
                g.w.raw(" => ");
                let outer = g.loops.len();
                g.loops.extend(pattern_vars(&g.src[a.pat.clone()]));
                g.block(&a.body)?;
                g.loops.truncate(outer);
                g.w.raw(",");
            }
            g.w.indent -= 1;
            g.w.nl();
            g.w.raw("}");
            g.w.indent -= 1;
            g.w.nl();
            g.w.raw(")");
            Ok(())
        })?;
        self.w.raw(");");
        Ok(())
    }

    fn block(&mut self, nodes: &[Node]) -> Result<()> {
        let f = self.fresh("__f");
        self.w.raw("{");
        self.w.indent += 1;
        self.w.nl();
        self.w.raw(&format!("let mut {f} = {RT}::Frag::new();"));
        self.children(nodes, &format!("&mut {f}"))?;
        self.w.nl();
        self.w.raw(&format!("{f}.finish()"));
        self.w.indent -= 1;
        self.w.nl();
        self.w.raw("}");
        Ok(())
    }

    fn for_node(&mut self, f: &For, sink: &str) -> Result<()> {
        let (pat, iter, key) = (&f.pat, &f.iter, &f.key);
        let vars = pattern_vars(&self.src[pat.clone()]);
        let used_key = self.used_loops(std::slice::from_ref(key));
        let mut spans = Vec::new();
        let mut slots = Vec::new();
        Self::spans_of(&f.body, &mut spans);
        Self::slots_of(&f.body, &mut slots);
        let outer = self.loops.len();
        let mut hoisted: Vec<String> = self.loops[..outer]
            .iter()
            .filter(|v| spans.iter().any(|s| scan::mentions(&self.src[s.clone()], v)))
            .cloned()
            .collect();
        for s in slots {
            if !hoisted.contains(&s) {
                hoisted.push(s);
            }
        }
        let mut key_overlap = Vec::new();
        for v in &used_key {
            if hoisted.contains(v) {
                key_overlap.push(v.clone());
            } else {
                hoisted.push(v.clone());
            }
        }
        self.w.raw(&format!("{RT}::add({sink}, "));
        if !hoisted.is_empty() {
            let lets: String = hoisted
                .iter()
                .map(|v| format!("let {v} = ::core::clone::Clone::clone(&{v}); "))
                .collect();
            self.w.raw(&format!("{{ {lets}"));
        }
        self.w.raw(&format!("{RT}::each("));
        self.w.indent += 1;
        self.w.nl();
        let used = self.used_loops(std::slice::from_ref(iter));
        self.cloned(std::slice::from_ref(iter), |g| {
            // The closure runs on every change of the list, but `into_iter` consumes: hand it a copy.
            let again: String = used
                .iter()
                .map(|v| format!("let {v} = ::core::clone::Clone::clone(&{v}); "))
                .collect();
            g.w.raw(&format!("move || {{ {again}::std::iter::IntoIterator::into_iter("));
            g.expr(iter)?;
            g.w.raw(").collect::<::std::vec::Vec<_>>() }");
            Ok(())
        })?;
        self.w.raw(",");
        self.w.nl();
        if !key_overlap.is_empty() {
            let lets: String = key_overlap
                .iter()
                .map(|v| format!("let {v} = ::core::clone::Clone::clone(&{v}); "))
                .collect();
            self.w.raw(&format!("{{ {lets}"));
        }
        self.w.raw("move |");
        self.w.verbatim(pat);
        self.w.raw("| ");
        let uses: String = vars.iter().map(|v| format!("&{v}, ")).collect();
        self.w.raw(&format!("{{ let _ = ({uses}); "));
        self.expr(key)?;
        self.w.raw(" }");
        if !key_overlap.is_empty() {
            self.w.raw(" }");
        }
        self.w.raw(",");
        self.w.nl();
        self.loops.extend(vars);
        let fr = self.fresh("__f");
        self.w.raw("move |");
        self.w.verbatim(pat);
        self.w.raw("| {");
        self.w.indent += 1;
        self.w.nl();
        self.w.raw(&format!("let mut {fr} = {RT}::Frag::new();"));
        self.children(&f.body, &format!("&mut {fr}"))?;
        self.w.nl();
        self.w.raw(&format!("{fr}.finish()"));
        self.w.indent -= 1;
        self.w.nl();
        self.w.raw("}");
        self.loops.truncate(outer);
        self.w.indent -= 1;
        self.w.nl();
        self.w.raw(")");
        if !hoisted.is_empty() {
            self.w.raw(" }");
        }
        self.w.raw(");");
        Ok(())
    }

    fn element(&mut self, e: &Element, sink: &str) -> Result<()> {
        if let Some(html) = self.static_html(e) {
            self.w.nl();
            self.w.origin(e.name_span.start);
            self.w.raw(&format!("{RT}::add({sink}, {RT}::template({html:?}));"));
            return Ok(());
        }
        if let Some(sk) = self.skeleton(e) {
            return self.skeleton_code(e, sk, sink);
        }
        let id = self.fresh("__e");
        self.w.nl();
        self.w.origin(e.name_span.start);
        self.w.raw(&format!("let {id} = {RT}::element(\"{}\");", e.name));
        if let Some(scope) = &self.scope {
            self.w.nl();
            self.w.raw(&format!("{RT}::attr({id}, \"{scope}\", \"\");"));
        }
        for a in spread_last(&e.attrs) {
            self.w.nl();
            self.w.origin(a.name_span.start);
            self.attr(&id, a)?;
        }
        self.children(&e.children, &id)?;
        self.w.nl();
        self.w.origin(e.name_span.start);
        self.w.raw(&format!("{RT}::add({sink}, {id});"));
        Ok(())
    }

    fn skeleton(&self, e: &Element) -> Option<Skeleton> {
        let mut sk = Skeleton { html: String::new(), paths: vec![Vec::new()] };
        self.skeleton_element(e, &mut Vec::new(), &mut Vec::new(), &mut sk)?;
        // a bare element with nothing literal in it is cheaper to create directly
        let bare =
            sk.html == format!("<{}></{}>", e.name, e.name) || sk.html == format!("<{}>", e.name);
        (sk.paths.len() > 1 || !bare).then_some(sk)
    }

    fn markup_attr(&self, a: &Attr) -> Option<String> {
        let name = a.name.as_str();
        if name.is_empty()
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            || name == "slot"
        {
            return None;
        }
        match &a.value {
            AttrValue::Flag => Some(String::new()),
            AttrValue::Text(t) => self.static_text(t).filter(|v| !v.starts_with("/assets/")),
            AttrValue::Expr(_) => None,
        }
    }

    fn is_hole(&self, e: &Element) -> bool {
        e.attrs.iter().any(|a| self.markup_attr(a).is_none())
            || e.children.iter().any(|c| match c {
                Node::Element(c) => c.is_component,
                Node::Text(t) => !t.is_static(),
                _ => true,
            })
    }

    fn skeleton_element<'e>(
        &self,
        e: &'e Element,
        ancestors: &mut Vec<&'e str>,
        path: &mut Vec<u8>,
        sk: &mut Skeleton,
    ) -> Option<()> {
        let name = e.name.as_str();
        let valid_name = name.starts_with(|c: char| c.is_ascii_lowercase())
            && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if e.is_component || !valid_name || !html_nesting_is_stable(name, ancestors) {
            return None;
        }
        let void = yawn_void(name);
        if void && !e.children.is_empty() {
            return None;
        }
        if !path.is_empty() && self.is_hole(e) {
            sk.paths.push(path.clone());
        }
        let out = &mut sk.html;
        out.push('<');
        out.push_str(name);
        let mut seen: Vec<&str> = Vec::new();
        for a in &e.attrs {
            if a.name == "slot" {
                return None;
            }
            let Some(value) = self.markup_attr(a) else {
                continue;
            };
            if seen.contains(&a.name.as_str()) {
                return None;
            }
            seen.push(&a.name);
            out.push(' ');
            out.push_str(&a.name);
            out.push_str("=\"");
            for c in value.chars() {
                match c {
                    '&' => out.push_str("&amp;"),
                    '"' => out.push_str("&quot;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    c => out.push(c),
                }
            }
            out.push('"');
        }
        if let Some(scope) = &self.scope {
            out.push(' ');
            out.push_str(scope);
            out.push_str("=\"\"");
        }
        out.push('>');
        if void {
            return Some(());
        }
        ancestors.push(name);
        let mut index = 0usize;
        let (mut dynamic, mut after_text) = (false, false);
        for child in &e.children {
            match child {
                Node::Element(c) if !c.is_component => {
                    if dynamic || index > 250 {
                        return None;
                    }
                    path.push(index as u8);
                    self.skeleton_element(c, ancestors, path, sk)?;
                    path.pop();
                    index += 1;
                    after_text = false;
                }
                Node::Text(t) if t.is_static() => {
                    // two literals in a row would be read back as one text node
                    let v = self.static_text(t).filter(|v| !v.is_empty())?;
                    if dynamic || after_text || index > 250 {
                        return None;
                    }
                    for c in v.chars() {
                        match c {
                            '&' => sk.html.push_str("&amp;"),
                            '<' => sk.html.push_str("&lt;"),
                            '>' => sk.html.push_str("&gt;"),
                            c => sk.html.push(c),
                        }
                    }
                    index += 1;
                    after_text = true;
                }
                _ => dynamic = true,
            }
        }
        ancestors.pop();
        sk.html.push_str("</");
        sk.html.push_str(name);
        sk.html.push('>');
        Some(())
    }

    fn skeleton_code(&mut self, e: &Element, sk: Skeleton, sink: &str) -> Result<()> {
        let vars: Vec<String> = sk.paths.iter().map(|_| self.fresh("__e")).collect();
        let paths: Vec<String> = sk
            .paths
            .iter()
            .map(|p| {
                format!("&[{}]", p.iter().map(|i| format!("{i}u8")).collect::<Vec<_>>().join(", "))
            })
            .collect();
        self.w.nl();
        self.w.origin(e.name_span.start);
        self.w.raw(&format!(
            "let [{}] = {RT}::template_holes({:?}, &[{}]);",
            vars.join(", "),
            sk.html,
            paths.join(", ")
        ));
        let mut next = 1;
        self.hole_code(e, &vars, &mut next, true)?;
        self.w.nl();
        self.w.origin(e.name_span.start);
        self.w.raw(&format!("{RT}::add({sink}, {});", vars[0]));
        Ok(())
    }

    fn hole_code(
        &mut self,
        e: &Element,
        vars: &[String],
        next: &mut usize,
        root: bool,
    ) -> Result<()> {
        let var = if root {
            Some(0)
        } else if self.is_hole(e) {
            *next += 1;
            Some(*next - 1)
        } else {
            None
        };
        if let Some(v) = var {
            for a in spread_last(&e.attrs) {
                if self.markup_attr(a).is_none() {
                    self.w.nl();
                    self.w.origin(a.name_span.start);
                    self.attr(&vars[v], a)?;
                }
            }
        }
        for child in &e.children {
            match child {
                Node::Element(c) if !c.is_component => self.hole_code(c, vars, next, false)?,
                Node::Text(t) if t.is_static() => {}
                other => {
                    let v = var.expect("a dynamic child makes its element a hole");
                    self.node(other, &vars[v])?;
                }
            }
        }
        Ok(())
    }

    fn static_html(&self, e: &Element) -> Option<String> {
        let mut out = String::new();
        self.static_element(e, &mut Vec::new(), &mut out).then_some(out)
    }

    fn static_element<'e>(
        &self,
        e: &'e Element,
        ancestors: &mut Vec<&'e str>,
        out: &mut String,
    ) -> bool {
        let name = e.name.as_str();
        let valid_name = name.starts_with(|c: char| c.is_ascii_lowercase())
            && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if e.is_component || !valid_name || !html_nesting_is_stable(name, ancestors) {
            return false;
        }
        let void = yawn_void(name);
        if void && !e.children.is_empty() {
            return false;
        }
        out.push('<');
        out.push_str(name);
        let mut seen: Vec<&str> = Vec::new();
        for a in &e.attrs {
            let an = a.name.as_str();
            let valid = !an.is_empty()
                && an.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            if !valid || an == "slot" || seen.contains(&an) {
                return false;
            }
            seen.push(an);
            let value = match &a.value {
                AttrValue::Flag => String::new(),
                AttrValue::Text(t) => match self.static_text(t) {
                    Some(v) if !v.starts_with("/assets/") => v,
                    _ => return false,
                },
                AttrValue::Expr(_) => return false,
            };
            out.push(' ');
            out.push_str(an);
            out.push_str("=\"");
            for c in value.chars() {
                match c {
                    '&' => out.push_str("&amp;"),
                    '"' => out.push_str("&quot;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    c => out.push(c),
                }
            }
            out.push('"');
        }
        if let Some(scope) = &self.scope {
            out.push(' ');
            out.push_str(scope);
            out.push_str("=\"\"");
        }
        out.push('>');
        if void {
            return true;
        }
        ancestors.push(name);
        for child in &e.children {
            let ok = match child {
                Node::Element(c) => self.static_element(c, ancestors, out),
                Node::Text(t) => match self.static_text(t) {
                    Some(v) if !v.is_empty() => {
                        for c in v.chars() {
                            match c {
                                '&' => out.push_str("&amp;"),
                                '<' => out.push_str("&lt;"),
                                '>' => out.push_str("&gt;"),
                                c => out.push(c),
                            }
                        }
                        true
                    }
                    _ => false,
                },
                _ => false,
            };
            if !ok {
                return false;
            }
        }
        ancestors.pop();
        out.push_str("</");
        out.push_str(name);
        out.push('>');
        true
    }

    fn static_text(&self, t: &Text) -> Option<String> {
        let mut value = String::new();
        for part in &t.parts {
            let Part::Lit(span) = part else { return None };
            let lit = &self.src[span.clone()];
            if lit.contains(['\\', '{', '}']) {
                return None;
            }
            value.push_str(lit);
        }
        Some(value)
    }

    fn attr(&mut self, id: &str, a: &Attr) -> Result<()> {
        let name = a.name.strip_prefix("attr:").unwrap_or(&a.name);
        let mut spans = Vec::new();
        match &a.value {
            AttrValue::Flag => {}
            AttrValue::Text(t) => Self::text_spans(t, &mut spans),
            AttrValue::Expr(s) => spans.push(s.clone()),
        }
        if name == ".." {
            let AttrValue::Expr(expr) = &a.value else {
                unreachable!("the parser reads `{{..x}}`")
            };
            return self.cloned(&spans, |g| {
                g.expr(expr)?;
                g.w.raw(&format!(".apply({id});"));
                Ok(())
            });
        }
        if name == "ref" {
            let AttrValue::Expr(expr) = &a.value else {
                return Err(Diagnostic::new(
                    "`ref` needs a handle: `ref={node}`".to_string(),
                    a.name_span.clone(),
                ));
            };
            self.w.raw(&format!("{RT}::bind_ref({id}, "));
            self.expr(expr)?;
            self.w.raw(");");
            return Ok(());
        }
        if let Some(event) = name.strip_prefix("on:") {
            if let AttrValue::Expr(expr) = &a.value
                && let Some(js) = self.whole_js(expr)
            {
                let text = &self.src[expr.clone()];
                let start = expr.start + (text.len() - text.trim_start().len());
                self.w.js.push(start..start + 2);
                let code = js_code(self.src, &js, has_await(&self.src[js.body.clone()]));
                let captured: Vec<Span> = js.captures.clone().into_iter().collect();
                return self.cloned(&captured, |g| {
                    if event == "mount" {
                        g.w.raw(&format!("::yawn::js::mount({}, {id}, {});", code.block, code.args));
                    } else {
                        g.w.raw(&format!(
                            "{RT}::listen({id}, \"{event}\", move || ::yawn::js::event({}, {id}, {}));",
                            code.block, code.args
                        ));
                    }
                    Ok(())
                });
            }
            let AttrValue::Expr(expr) = &a.value else {
                return Err(Diagnostic::new(
                    format!("`{name}` needs a handler: `{name}={{move || ...}}`"),
                    a.name_span.clone(),
                ));
            };
            return self.cloned(&spans, |g| {
                g.w.raw(&format!("{RT}::listen({id}, \"{event}\", "));
                g.expr(expr)?;
                g.w.raw(");");
                Ok(())
            });
        }
        for (prefix, func) in [("class:", "bind_class"), ("prop:", "bind_prop")] {
            if let Some(target) = name.strip_prefix(prefix) {
                let AttrValue::Expr(expr) = &a.value else {
                    return Err(Diagnostic::new(
                        format!("`{name}` needs an expression: `{name}={{...}}`"),
                        a.name_span.clone(),
                    ));
                };
                return self.cloned(&spans, |g| {
                    g.w.raw(&format!("{RT}::{func}({id}, \"{target}\", move || "));
                    g.expr(expr)?;
                    g.w.raw(");");
                    Ok(())
                });
            }
        }
        if name.contains(':') {
            return Err(Diagnostic::new(
                format!("unknown directive in `{name}`"),
                a.name_span.clone(),
            )
            .help(
                "supported: `on:event={handler}`, `class:name={condition}`, `prop:name={value}`, `attr:name`, `ref={node}`",
            ));
        }
        match &a.value {
            AttrValue::Flag => self.w.raw(&format!("{RT}::attr_lit({id}, \"{name}\", \"\");")),
            AttrValue::Text(t) if t.is_static() => {
                self.w.raw(&format!("{RT}::attr_lit({id}, \"{name}\", "));
                self.static_str(t);
                self.w.raw(");");
            }
            AttrValue::Text(t) => {
                return self.cloned(&spans, |g| {
                    g.w.raw(&format!("{RT}::bind_attr({id}, \"{name}\", move || "));
                    g.format(t)?;
                    g.w.raw(");");
                    Ok(())
                });
            }
            AttrValue::Expr(expr) => {
                return self.cloned(&spans, |g| {
                    g.w.raw(&format!("{RT}::bind_attr({id}, \"{name}\", move || "));
                    if g.is_cloneable_ident(expr) {
                        g.w.raw("::core::clone::Clone::clone(&");
                        g.expr(expr)?;
                        g.w.raw(")");
                    } else {
                        g.expr(expr)?;
                    }
                    g.w.raw(");");
                    Ok(())
                });
            }
        }
        Ok(())
    }

    fn slot_of(&self, c: &Element) -> Option<String> {
        let a = c.attrs.iter().find(|a| a.name == "slot")?;
        match &a.value {
            AttrValue::Text(t) if t.is_static() => {
                Some(self.src[t.span.start + 1..t.span.end - 1].to_string())
            }
            _ => None,
        }
    }

    /// `attrs: Attrs::default().on("click", ..).attr("aria-label", ..)` from what `forwarded` picks
    fn forward(&mut self, e: &Element) -> Result<()> {
        let mut first = true;
        for a in e.attrs.iter().filter(|a| forwarded(a)) {
            self.w.nl();
            self.w.origin(a.name_span.start);
            if first {
                self.w.raw("attrs: ::yawn::ui::Attrs::default()");
                first = false;
            }
            let mut spans = Vec::new();
            match &a.value {
                AttrValue::Flag => {}
                AttrValue::Text(t) => Self::text_spans(t, &mut spans),
                AttrValue::Expr(s) => spans.push(s.clone()),
            }
            let (method, target) = match a.name.split_once(':') {
                Some((m @ ("on" | "class" | "prop" | "attr"), t)) => (m, t),
                None => ("attr", a.name.as_str()),
                Some(_) => {
                    return Err(Diagnostic::new(format!("unknown directive in `{}`", a.name), a.name_span.clone())
                        .help("supported on a component: `on:`, `class:`, `prop:`, `attr:` and names with a `-`, which go to its `attrs` prop"));
                }
            };
            self.w.raw(&format!(".{method}(\"{target}\", "));
            match (&a.value, method) {
                (AttrValue::Expr(expr), "on") => self.cloned(&spans, |g| g.expr(expr))?,
                (AttrValue::Expr(expr), _) => self.cloned(&spans, |g| {
                    g.w.raw("move || ");
                    g.expr(expr)
                })?,
                (_, "on" | "class" | "prop") => {
                    return Err(Diagnostic::new(
                        format!("`{}` needs an expression: `{}={{...}}`", a.name, a.name),
                        a.name_span.clone(),
                    ));
                }
                (AttrValue::Flag, _) => self.w.raw("|| \"\""),
                (AttrValue::Text(t), _) if t.is_static() => {
                    self.w.raw("|| ");
                    self.static_str(t);
                }
                (AttrValue::Text(t), _) => self.cloned(&spans, |g| {
                    g.w.raw("move || ");
                    g.format(t)
                })?,
            }
            self.w.raw(")");
        }
        if !first {
            self.w.raw(",");
        }
        Ok(())
    }

    fn component_use(&mut self, e: &Element, sink: &str) -> Result<()> {
        // what the caller wrote between the tags: children that name a slot (`slot="x"`, or the
        // contents of `<template slot="x">`) fill that prop, everything else is `children`
        let mut named: Vec<(String, Vec<Node>)> = Vec::new();
        let mut rest: Vec<Node> = Vec::new();
        for n in &e.children {
            let Node::Element(c) = n else {
                rest.push(n.clone());
                continue;
            };
            let Some(slot) = self.slot_of(c) else {
                rest.push(n.clone());
                continue;
            };
            let nodes = if c.name == "template" && !c.is_component {
                c.children.clone()
            } else {
                let mut inner = c.clone();
                inner.attrs.retain(|a| a.name != "slot");
                vec![Node::Element(inner)]
            };
            match named.iter_mut().find(|(k, _)| *k == slot) {
                Some((_, all)) => all.extend(nodes),
                None => named.push((slot, nodes)),
            }
        }
        // props the caller left out take the default their component declared; a prop a slot fills is
        // not left out
        let known = self.known;
        let last = e.name.rsplit("::").next().unwrap_or(&e.name);
        let filled = |n: &str| {
            e.attrs.iter().any(|a| a.name == n)
                || named.iter().any(|(k, _)| k == n)
                || (n == "children" && !rest.is_empty())
                || (n == "attrs" && e.attrs.iter().any(forwarded))
        };
        let left_out: Vec<&String> =
            known.get(last).into_iter().flat_map(|k| &k.defaults).filter(|n| !filled(n)).collect();
        let converts: &[String] = known.get(last).map_or(&[], |k| k.into.as_slice());
        let marker = (!left_out.is_empty()).then(|| self.fresh("__d"));
        let reactive_props = named.is_empty()
            && rest.is_empty()
            && !e.attrs.iter().any(forwarded)
            && e.attrs.iter().any(|a| match &a.value {
                AttrValue::Expr(s) => has_top_level_get(&self.src[s.clone()]),
                AttrValue::Text(t) if !t.is_static() => t.parts.iter().any(|p| {
                    matches!(p, Part::Interp { expr, .. } if has_top_level_get(&self.src[expr.clone()]))
                }),
                _ => false,
            });
        let mut prop_spans = Vec::new();
        if reactive_props {
            for a in &e.attrs {
                match &a.value {
                    AttrValue::Expr(s) => prop_spans.push(s.clone()),
                    AttrValue::Text(t) => {
                        for p in &t.parts {
                            if let Part::Interp { expr, .. } = p {
                                prop_spans.push(expr.clone());
                            }
                        }
                    }
                    AttrValue::Flag => {}
                }
            }
        }
        self.w.nl();
        self.w.origin(e.name_span.start);
        if reactive_props {
            let mut inner_clones = self.used_loops(&prop_spans);
            for v in &self.params {
                if !inner_clones.contains(v)
                    && prop_spans.iter().any(|s| scan::mentions(&self.src[s.clone()], v))
                {
                    inner_clones.push(v.clone());
                }
            }
            let inner_lets: String = inner_clones
                .iter()
                .map(|v| format!("let {v} = ::core::clone::Clone::clone(&{v}); "))
                .collect();
            self.w.raw(&format!("{RT}::add({sink}, "));
            self.cloned_with_params(&prop_spans, |g| {
                g.w.raw(&format!("{RT}::dyn_view(move || {{ {inner_lets}let __p = "));
                if let Some(d) = &marker {
                    g.w.raw(&format!(
                        "{{ let {d} = ::core::marker::PhantomData; {RT}::with_defaults({d}, "
                    ));
                }
                g.w.raw(&format!("{} {{", e.name));
                g.w.indent += 1;
                g.component_props(e, &marker, &left_out, converts, &named, &rest)?;
                g.w.indent -= 1;
                g.w.nl();
                g.w.origin(e.name_span.start);
                g.w.raw(if marker.is_some() {
                    "}) }; ::yawn::ui::untracked(|| ::yawn::ui::Component::render(__p)) })"
                } else {
                    "}; ::yawn::ui::untracked(|| ::yawn::ui::Component::render(__p)) })"
                });
                Ok(())
            })?;
            self.w.raw(");");
            return Ok(());
        }
        self.w.raw(&format!("{RT}::add({sink}, ::yawn::ui::Component::render("));
        if let Some(d) = &marker {
            self.w.raw(&format!(
                "{{ let {d} = ::core::marker::PhantomData; {RT}::with_defaults({d}, "
            ));
        }
        self.w.raw(&format!("{} {{", e.name));
        self.w.indent += 1;
        self.component_props(e, &marker, &left_out, converts, &named, &rest)?;
        self.w.indent -= 1;
        self.w.nl();
        self.w.origin(e.name_span.start);
        self.w.raw(if marker.is_some() { "}) }));" } else { "}));" });
        Ok(())
    }

    fn component_props(
        &mut self,
        e: &Element,
        marker: &Option<String>,
        left_out: &[&String],
        converts: &[String],
        named: &[(String, Vec<Node>)],
        rest: &[Node],
    ) -> Result<()> {
        for a in &e.attrs {
            if a.name == "ref" {
                return Err(Diagnostic::new("`ref` is not a prop name".to_string(), a.name_span.clone())
                    .help("`ref={node}` only works on HTML elements; pass the handle as a prop with another name"));
            }
            if a.name == ".." {
                return Err(Diagnostic::new(
                    "`{..}` only works on HTML elements".to_string(),
                    a.name_span.clone(),
                )
                .help("pass the attributes on as the prop: `attrs={attrs}`"));
            }
            if forwarded(a) {
                continue;
            }
            self.w.nl();
            self.w.origin(a.name_span.start);
            self.w.raw(&format!("{}: ", a.name));
            match &a.value {
                AttrValue::Flag => self.w.raw("true"),
                AttrValue::Text(t) if t.is_static() => {
                    self.w.raw("::core::convert::Into::into(");
                    self.static_str(t);
                    self.w.raw(")");
                }
                AttrValue::Text(t) => {
                    // a built string, which a `Class` (or any `From<String>`) prop takes as well
                    self.w.raw("::core::convert::Into::into(");
                    self.format(t)?;
                    self.w.raw(")");
                }
                AttrValue::Expr(s)
                    if converts.contains(&a.name) && !needs_its_target(&self.src[s.clone()]) =>
                {
                    self.w.raw("::core::convert::Into::into(");
                    if self.is_cloneable_ident(s) {
                        self.w.raw("::core::clone::Clone::clone(&");
                        self.expr(s)?;
                        self.w.raw(")");
                    } else {
                        self.expr(s)?;
                    }
                    self.w.raw(")");
                }
                AttrValue::Expr(s) => {
                    if self.is_cloneable_ident(s) {
                        self.w.raw("::core::clone::Clone::clone(&");
                        self.expr(s)?;
                        self.w.raw(")");
                    } else {
                        self.expr(s)?;
                    }
                }
            }
            self.w.raw(",");
        }
        self.forward(e)?;
        if let Some(d) = marker {
            for name in left_out {
                self.w.nl();
                self.w.raw(&format!("{name}: {}::__default_{name}({d}),", e.name));
            }
        }
        for (field, nodes) in named
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_slice()))
            .chain((!rest.is_empty()).then_some(("children", rest)))
        {
            self.w.nl();
            self.w.origin(e.name_span.start);
            let mut spans = Vec::new();
            let mut slots = Vec::new();
            Self::spans_of(nodes, &mut spans);
            Self::slots_of(nodes, &mut slots);
            self.w.raw(&format!("{field}: "));
            self.cloned_with_slots(&spans, &slots, |g| {
                g.w.raw("::yawn::ui::Children::new(");
                g.builder(nodes)?;
                g.w.raw(")");
                Ok(())
            })?;
            self.w.raw(",");
        }
        Ok(())
    }
}

fn has_top_level_get(expr: &str) -> bool {
    if !expr.contains(".get()") {
        return false;
    }
    let bytes = expr.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    let mut escaped = false;
    let mut closure_depth: Option<i32> = None;
    let mut depth: i32 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        if b == b'(' || b == b'{' || b == b'[' {
            depth += 1;
            i += 1;
            continue;
        }
        if b == b')' || b == b'}' || b == b']' {
            depth -= 1;
            if closure_depth.is_some_and(|cd| depth < cd) {
                closure_depth = None;
            }
            i += 1;
            continue;
        }
        if closure_depth.is_none() && b == b'|' {
            let before = expr[..i].trim_end();
            let is_or = bytes.get(i + 1) == Some(&b'|')
                && !before.ends_with("move")
                && before
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || matches!(c, ')' | ']' | '}'));
            if !is_or {
                if bytes.get(i + 1) == Some(&b'|') {
                    i += 2;
                } else {
                    i += 1;
                    while i < bytes.len() && bytes[i] != b'|' {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                closure_depth = Some(depth);
                continue;
            }
        }
        if closure_depth.is_none() && expr[i..].starts_with(".get()") {
            return true;
        }
        i += 1;
    }
    false
}

/// On a component, what isn't a prop: directives and names with a `-` (`aria-label`) go to its
/// `attrs` prop
fn forwarded(a: &Attr) -> bool {
    a.name.contains(':') || a.name.contains('-')
}

/// `{..attrs}` binds after the element's own attributes, wherever it's written, so the caller's
/// value of a name set twice wins
fn spread_last(attrs: &[Attr]) -> impl Iterator<Item = &Attr> {
    let (spread, own): (Vec<&Attr>, Vec<&Attr>) = attrs.iter().partition(|a| a.name == "..");
    own.into_iter().chain(spread)
}

struct Skeleton {
    html: String,
    paths: Vec<Vec<u8>>,
}

/// Marks the part of a generated component a running page can swap out (see `yawn::dynamic`)
pub use huss_transform::{BODY_BEGIN, BODY_END};

static DYNAMIC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `impl<T: Bound> {what}Name<T> where .. {` with the bounds as written, so an error in one points
/// at the `.rsx` file
fn impl_head(w: &mut Writer, c: &Component, what: &str) {
    w.raw("impl");
    if let Some(g) = &c.generics {
        w.verbatim(g);
    }
    w.raw(&format!(" {what}{}{}", c.name, c.generic_args));
    where_clause(w, c);
    w.raw(" {");
}

fn where_clause(w: &mut Writer, c: &Component) {
    if let Some(wc) = &c.where_clause {
        w.raw(" ");
        w.verbatim(wc);
        // it may end in a `//` comment
        w.raw("\n");
    }
}

/// Makes generated components render through `yawn::dynamic`, so a dev build can replace a
/// component's body without rebuilding the app
pub fn set_dynamic(on: bool) {
    DYNAMIC.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn dynamic() -> bool {
    DYNAMIC.load(std::sync::atomic::Ordering::Relaxed)
}

fn yawn_void(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn html_nesting_is_stable(name: &str, ancestors: &[&str]) -> bool {
    const NEVER: [&str; 24] = [
        "html",
        "head",
        "body",
        "table",
        "caption",
        "colgroup",
        "col",
        "tbody",
        "thead",
        "tfoot",
        "tr",
        "td",
        "th",
        "select",
        "option",
        "optgroup",
        "textarea",
        "pre",
        "listing",
        "plaintext",
        "xmp",
        "script",
        "style",
        "title",
    ];
    const NEVER_TOO: [&str; 8] =
        ["iframe", "noscript", "template", "noembed", "noframes", "math", "frameset", "frame"];
    const BLOCK: [&str; 33] = [
        "address",
        "article",
        "aside",
        "blockquote",
        "center",
        "details",
        "dialog",
        "dir",
        "div",
        "dl",
        "fieldset",
        "figcaption",
        "figure",
        "footer",
        "header",
        "hgroup",
        "main",
        "menu",
        "nav",
        "ol",
        "p",
        "section",
        "summary",
        "ul",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "hr",
        "form",
        "li",
    ];
    // tags that end SVG (foreign content) and continue in HTML
    const BREAKOUT: [&str; 22] = [
        "b", "big", "br", "code", "dd", "dt", "em", "embed", "i", "img", "listing", "nobr", "ruby",
        "s", "small", "span", "strike", "strong", "sub", "sup", "tt", "u",
    ];
    if NEVER.contains(&name) || NEVER_TOO.contains(&name) {
        return false;
    }
    let heading = |n: &str| matches!(n, "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
    if ancestors.contains(&"p")
        && (BLOCK.contains(&name) || matches!(name, "dd" | "dt" | "table" | "pre"))
    {
        return false;
    }
    if ancestors.contains(&"svg")
        && (BLOCK.contains(&name) || BREAKOUT.contains(&name) || name == "var")
    {
        return false;
    }
    match name {
        "a" | "button" | "form" | "nobr" if ancestors.contains(&name) => return false,
        "li" if ancestors.iter().rev().find(|a| matches!(**a, "li" | "ul" | "ol"))
            == Some(&"li") =>
        {
            return false;
        }
        "dd" | "dt"
            if ancestors
                .iter()
                .rev()
                .find(|a| matches!(**a, "dd" | "dt" | "dl"))
                .is_some_and(|a| *a != "dl") =>
        {
            return false;
        }
        _ if heading(name) && ancestors.iter().any(|a| heading(a)) => return false,
        _ => {}
    }
    true
}

fn pattern_vars(pat: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < pat.len() {
        let Ok((kind, end)) = scan::token(pat, i) else {
            break;
        };
        if kind == scan::Kind::Ident {
            let word = &pat[i..end];
            let next = pat[end..].trim_start();
            let is_field = next.starts_with(':') && !next.starts_with("::");
            if !is_field
                && !matches!(word, "mut" | "ref" | "_" | "box")
                && word.starts_with(|c: char| c.is_lowercase() || c == '_')
                && !next.starts_with('(')
                && !next.starts_with("::")
            {
                out.push(word.to_string());
            }
        }
        i = end;
    }
    out
}

/// What follows a `js { }` in Rust: `?` and `.await` choose how the block is run
struct JsSuffix {
    awaited: bool,
    tried: bool,
    open: bool,
}

impl JsSuffix {
    fn after(rest: &str) -> JsSuffix {
        let rest = rest.trim_start();
        let awaited = rest
            .strip_prefix(".await")
            .is_some_and(|r| !r.starts_with(|c: char| c.is_alphanumeric() || c == '_'));
        let after = if awaited { rest[".await".len()..].trim_start() } else { rest };
        let tried = after.starts_with('?');
        JsSuffix { awaited, tried, open: awaited || tried || rest.starts_with('.') }
    }

    fn function(&self) -> &'static str {
        match (self.awaited, self.tried) {
            (false, false) => "eval",
            (false, true) => "try_eval",
            (true, false) => "eval_async",
            (true, true) => "try_eval_async",
        }
    }
}

/// Whether a block of JavaScript uses `await` outside of strings, so it needs an async function
fn has_await(body: &str) -> bool {
    let b = body.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            q @ (b'"' | b'\'' | b'`') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            c if c.is_ascii_alphabetic() || c == b'_' || c == b'$' => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$')
                {
                    i += 1;
                }
                if &body[start..i] == "await" && !(start > 0 && b[start - 1] == b'.') {
                    return true;
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

struct JsCode {
    block: String,
    args: String,
}

/// The block (a `&'static Block` expression) and the arguments of a `js` construct
fn js_code(src: &str, js: &scan::Js, is_async: bool) -> JsCode {
    let names: Vec<String> = js
        .captures
        .as_ref()
        .map(|c| {
            src[c.clone()]
                .split(',')
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let params = names.join(",");
    let body = &src[js.body.clone()];
    let key = format!(
        "{:016x}",
        params
            .bytes()
            .chain(std::iter::once(u8::from(is_async)))
            .chain(body.bytes())
            .fold(0xcbf29ce484222325u64, |h, b| { (h ^ u64::from(b)).wrapping_mul(0x100000001b3) })
    );
    let block = format!(
        "{{ static __YAWN_JS: ::yawn::js::Block = ::yawn::js::Block::new({key:?}, {params:?}, {body:?}, {is_async}); &__YAWN_JS }}"
    );
    let args = if names.is_empty() {
        "&[]".to_string()
    } else {
        let list: Vec<String> =
            names.iter().map(|n| format!("&{n} as &dyn ::yawn::js::ToJs")).collect();
        format!("&[{}]", list.join(", "))
    };
    JsCode { block, args }
}

/// Top-level immutable `let <ident> = ...` bindings in a component's setup block that are safe to
/// auto-clone when passed as props or captured by reactive `FnMut` closures (skips `let mut`,
/// closures, futures, signals/memos, and non-`Clone` types).
fn setup_locals(setup: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth: usize = 0;
    for raw in setup.lines() {
        let line = raw.trim();
        if depth == 0
            && let Some(rest) = line.strip_prefix("let ")
        {
            let rest = rest.trim_start();
            if !rest.starts_with("mut ") {
                let name: String =
                    rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
                if !name.is_empty() && name != "_" && name != "Self" {
                    let after_name = rest[name.len()..].trim_start();
                    let (ty_ok, rhs) = if let Some(after_colon) = after_name.strip_prefix(':') {
                        match after_colon.split_once('=') {
                            Some((ty, rhs)) => {
                                let bad_ty = ty.contains("Children")
                                    || ty.contains("Attrs")
                                    || ty.contains("Fn")
                                    || ty.contains("dyn ")
                                    || ty.contains("impl ")
                                    || ty.contains("Box<")
                                    || ty.contains("MutexGuard")
                                    || ty.contains("RwLock")
                                    || ty.contains("&mut");
                                (!bad_ty, Some(rhs.trim_start()))
                            }
                            None => (false, None),
                        }
                    } else if let Some(rhs) = after_name.strip_prefix('=') {
                        (true, Some(rhs.trim_start()))
                    } else {
                        (false, None)
                    };
                    if ty_ok
                        && let Some(rhs) = rhs
                        && !rhs.starts_with('|')
                        && !rhs.starts_with("move |")
                        && !rhs.starts_with("move||")
                        && !rhs.starts_with("async ")
                        && !rhs.starts_with("signal(")
                        && !rhs.starts_with("memo(")
                        && !rhs.starts_with("store::bind")
                        && !rhs.starts_with("&mut")
                        && !out.contains(&name)
                    {
                        out.push(name);
                    }
                }
            }
        }
        // Track brace depth (outside string literals) so nested `let`s inside blocks are ignored
        let mut in_str = false;
        let mut esc = false;
        for ch in raw.chars() {
            if in_str {
                if esc {
                    esc = false;
                } else if ch == '\\' {
                    esc = true;
                } else if ch == '"' {
                    in_str = false;
                }
            } else if ch == '"' {
                in_str = true;
            } else if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth = depth.saturating_sub(1);
            }
        }
    }
    out
}
