use crate::ast::*;
use crate::blocks::{Block, Tag};
use crate::diag::{Diagnostic, LineIndex};
use crate::scan::{self, Kind};

type Result<T> = std::result::Result<T, Diagnostic>;

pub const VOID_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];

pub fn parse(src: &str) -> Result<File> {
    let mut items = Vec::new();
    let mut i = 0;
    let mut rust_from = 0;
    let mut depth = 0usize;
    while i < src.len() {
        let (kind, end) = scan::token(src, i)?;
        match kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth = depth.saturating_sub(1),
            Kind::Ident
                if depth == 0 && &src[i..end] == "component" && is_component_start(src, end) =>
            {
                // `pub component` is accepted: components are always public.
                let mut start = i;
                let before = src[rust_from..i].trim_end();
                if before.ends_with("pub")
                    && !before[..before.len() - 3]
                        .ends_with(|c: char| c.is_alphanumeric() || c == '_')
                {
                    start = rust_from + before.len() - 3;
                }
                if start > rust_from {
                    items.push(Item::Rust(rust_from..start));
                }
                let (comp, next) = parse_component(src, end)?;
                items.push(Item::Component(comp));
                rust_from = next;
                i = next;
                continue;
            }
            Kind::Punct if depth == 0 && &src[i..end] == "#" => {
                if let Some((attr, after_fn)) = method_attr(src, end)? {
                    if i > rust_from {
                        items.push(Item::Rust(rust_from..i));
                    }
                    let (f, next) = parse_server_fn(src, after_fn, attr)?;
                    items.push(Item::ServerFn(f));
                    rust_from = next;
                    i = next;
                    continue;
                }
            }
            _ => {}
        }
        i = end;
    }
    if rust_from < src.len() {
        items.push(Item::Rust(rust_from..src.len()));
    }
    Ok(File { items })
}

/// A component's name and props, for tools
pub struct Header {
    pub name: String,
    /// (name, type)
    pub params: Vec<(String, String)>,
    /// The props that may be left out when the component is used
    pub defaults: Vec<String>,
    /// The props that take any value convertible to their type, `{800}` for an `Option<u32>`: those
    /// whose type is not decided by what the caller passes (no type parameter of the component in it,
    /// no `dyn`, `impl` or `Fn`)
    pub into: Vec<String>,
    /// The `///` lines directly above the component, without the slashes; empty when there are none
    pub doc: String,
}

fn doc_above(src: &str, at: usize) -> String {
    let before = src[..at].trim_end_matches([' ', '\t']);
    let before = before.strip_suffix("pub").map_or(before, |b| b.trim_end_matches([' ', '\t']));
    let mut lines: Vec<&str> = Vec::new();
    for line in before.lines().rev() {
        match line.trim_start().strip_prefix("///") {
            Some(text) => lines.push(text.strip_prefix(' ').unwrap_or(text).trim_end()),
            None => break,
        }
    }
    lines.reverse();
    lines.join("\n")
}

/// The type parameters in `<T: Bound, 'a, const N: usize>`
fn generic_names(text: &str) -> Vec<String> {
    let inner = text.trim().trim_start_matches('<').trim_end_matches('>');
    let mut out = Vec::new();
    let (mut depth, mut start) = (0usize, true);
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut Vec<String>| {
        if !word.is_empty() && word != "const" {
            out.push(std::mem::take(word));
        }
        word.clear();
    };
    for c in inner.chars() {
        match c {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                flush(&mut word, &mut out);
                start = true;
                continue;
            }
            _ => {}
        }
        if depth == 0 && start {
            if c.is_alphanumeric() || c == '_' {
                word.push(c);
            } else if c == ':' || c == '=' {
                flush(&mut word, &mut out);
                start = false;
            } else if c.is_whitespace() && word.is_empty() {
            } else if c.is_whitespace() && word == "const" {
                word.clear();
            } else if c.is_whitespace() {
                flush(&mut word, &mut out);
                start = false;
            }
        }
    }
    flush(&mut word, &mut out);
    out
}

fn takes_any_value(ty: &str, generics: &[String]) -> bool {
    const SCALARS: [&str; 15] = [
        "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize",
        "f32", "f64", "bool",
    ];
    // a literal that has several types to be converted to becomes an `i32` or `f64`: `400` for a `u32`
    if SCALARS.contains(&ty.trim()) || ty.trim() == "char" {
        return false;
    }
    !generics.iter().any(|g| scan::mentions(ty, g))
        && !["dyn", "impl", "Fn", "FnMut", "FnOnce"].iter().any(|w| scan::mentions(ty, w))
}

/// The `{` that starts the body of a component, after its props and `where` clause
fn body_open(src: &str, from: usize) -> Option<usize> {
    let mut j = from;
    while j < src.len() {
        let (kind, end) = scan::token(src, j).ok()?;
        match kind {
            Kind::Open(b'{') => return Some(j),
            Kind::Open(_) => j = scan::find_close(src, j, src.len()).ok()? + 1,
            _ => j = end,
        }
    }
    None
}

pub fn headers(src: &str) -> Vec<Header> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut depth = 0usize;
    while i < src.len() {
        let Ok((kind, end)) = scan::token(src, i) else {
            break;
        };
        match kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth = depth.saturating_sub(1),
            Kind::Ident
                if depth == 0 && &src[i..end] == "component" && is_component_start(src, end) =>
            {
                let Ok(n) = scan::skip_trivia(src, end, src.len()) else {
                    break;
                };
                let Ok((_, name_end)) = scan::token(src, n) else {
                    break;
                };
                let mut params = Vec::new();
                let mut defaults = Vec::new();
                let mut into = Vec::new();
                let mut generics = Vec::new();
                let mut next = name_end;
                if let Ok(g) = scan::skip_trivia(src, name_end, src.len())
                    && src[g..].starts_with('<')
                    && let Ok(close) = scan::find_angle_close(src, g, src.len())
                {
                    generics = generic_names(&src[g..=close]);
                    next = close + 1;
                }
                if let Ok(p) = scan::skip_trivia(src, next, src.len())
                    && src[p..].starts_with('(')
                    && let Ok(close) = scan::find_close(src, p, src.len())
                {
                    if let Ok(list) = parse_params(src, p + 1, close) {
                        defaults = list
                            .iter()
                            .filter(|q| q.default.is_some())
                            .map(|q| q.name.clone())
                            .collect();
                        into = list
                            .iter()
                            .filter(|q| takes_any_value(&src[q.ty.clone()], &generics))
                            .map(|q| q.name.clone())
                            .collect();
                        params =
                            list.into_iter().map(|q| (q.name, src[q.ty].to_string())).collect();
                    }
                    next = close + 1;
                }
                out.push(Header {
                    name: src[n..name_end].to_string(),
                    params,
                    defaults,
                    into,
                    doc: doc_above(src, i),
                });
                i = next;
                if let Some(open) = body_open(src, next)
                    && let Ok(close) = crate::blocks::body_close(src, open, src.len())
                {
                    i = close + 1;
                }
                continue;
            }
            _ => {}
        }
        i = end;
    }
    out
}

fn is_component_start(src: &str, after_kw: usize) -> bool {
    let rest = &src[after_kw..];
    rest.starts_with(|c: char| c.is_whitespace())
        && rest.trim_start().starts_with(|c: char| c.is_uppercase())
}

/// After a `#`: when it opens `#[get]`, `#[post(headers: HeaderMap)]`... the method, the extractors
/// in the parentheses and the end of the `fn` the attribute belongs to (`pub` and `async` may stand
/// between them). Any other attribute is plain Rust.
/// What the attribute of a server function says: the method, the options and the extractors
struct FnAttr {
    method: Method,
    encoding: Encoding,
    extractors: Vec<Param>,
}

fn is_option(src: &str, from: usize, to: usize) -> Result<bool> {
    let colon = scan::find_top_level(src, from, to, |k, t, i| {
        k == Kind::Punct
            && t == ":"
            && src.as_bytes().get(i + 1) != Some(&b':')
            && (i == 0 || src.as_bytes()[i - 1] != b':')
    })?;
    Ok(colon.is_none())
}

fn parse_option(
    src: &str,
    from: usize,
    to: usize,
    attr: &mut FnAttr,
    seen: &mut Vec<String>,
) -> Result<()> {
    let text = &src[from..to];
    let Some((key, value)) = text.split_once('=') else {
        return Err(Diagnostic::new("expected `name = value` or `name: Type`", from..to)
            .help("options are `encoding = bits` and extractors are `session: Session`"));
    };
    let (key, value) = (key.trim(), value.trim());
    if seen.iter().any(|k| k == key) {
        return Err(Diagnostic::new(format!("`{key}` is given twice"), from..to));
    }
    seen.push(key.to_string());
    match key {
        "encoding" => {
            attr.encoding = Encoding::from_name(value).ok_or_else(|| {
                Diagnostic::new(format!("`{value}` is not an encoding"), from..to).help(
                    "the encodings are `bits` (the default), `json`, `postcard` and `dynamic`",
                )
            })?;
            Ok(())
        }
        _ => {
            Err(Diagnostic::new(format!("`{key}` is not an option of a server function"), from..to)
                .help("the options are `encoding = bits | json | postcard | dynamic`"))
        }
    }
}

fn method_attr(src: &str, after_hash: usize) -> Result<Option<(FnAttr, usize)>> {
    if !src[after_hash..].starts_with('[') {
        return Ok(None);
    }
    let close = scan::find_close(src, after_hash, src.len())?;
    let inner = &src[after_hash + 1..close];
    let paren = inner.find('(').map(|p| after_hash + 1 + p);
    let name = inner[..paren.map_or(inner.len(), |p| p - after_hash - 1)].trim();
    let attr_span = after_hash - 1..close + 1;
    if matches!(name, "head" | "options") {
        return Err(Diagnostic::new(
            format!("`#[{name}]` cannot make a server function"),
            attr_span,
        )
        .help(if name == "head" {
            "a HEAD answer has no body to return: use `#[get]`"
        } else {
            "OPTIONS is the browser's own preflight request: use `#[get]` or `#[post]`"
        }));
    }
    let Some(method) = Method::from_attr(name) else { return Ok(None) };
    let mut attr = FnAttr { method, encoding: Encoding::default(), extractors: Vec::new() };
    if let Some(open) = paren {
        let shut = scan::find_close(src, open, close)?;
        if !src[shut + 1..close].trim().is_empty() {
            return Err(Diagnostic::new(
                format!("`#[{name}(...)]` ends after the options and extractors"),
                attr_span,
            ));
        }
        let mut seen = Vec::new();
        let mut start = open + 1;
        loop {
            let comma =
                scan::find_top_level(src, start, shut, |k, t, _| k == Kind::Punct && t == ",")?;
            let end = comma.unwrap_or(shut);
            let piece = &src[start..end];
            if !piece.trim().is_empty() {
                let from = start + (piece.len() - piece.trim_start().len());
                let to = start + piece.trim_end().len();
                if is_option(src, from, to)? {
                    parse_option(src, from, to, &mut attr, &mut seen)?;
                } else {
                    let mut one = parse_params(src, from, to)?;
                    if let Some(p) = one.iter().find(|p| p.default.is_some()) {
                        return Err(Diagnostic::new("an extractor has no default", p.span.clone())
                            .help("write `name: Type`, the type of an axum extractor"));
                    }
                    attr.extractors.append(&mut one);
                }
            }
            match comma {
                Some(c) => start = c + 1,
                None => break,
            }
        }
    }
    let mut at = close + 1;
    loop {
        at = scan::skip_trivia(src, at, src.len())?;
        if at >= src.len() {
            break;
        }
        let (kind, end) = scan::token(src, at)?;
        if kind != Kind::Ident {
            break;
        }
        match &src[at..end] {
            "pub" | "async" => at = end,
            "fn" => return Ok(Some((attr, end))),
            _ => break,
        }
    }
    Err(Diagnostic::new(format!("`#[{name}]` goes before a function"), attr_span)
        .help("a server function looks like `#[post] fn name(arg: Type) -> Type { body }`"))
}

fn parse_server_fn(src: &str, after_fn: usize, attr: FnAttr) -> Result<(ServerFn, usize)> {
    let FnAttr { method, encoding, extractors } = attr;
    let shape = "a server function looks like `#[post] fn name(arg: Type) -> Type { body }`";
    let at = scan::skip_trivia(src, after_fn, src.len())?;
    let (kind, name_end) = if at < src.len() { scan::token(src, at)? } else { (Kind::Space, at) };
    if kind != Kind::Ident {
        return Err(
            Diagnostic::new("expected the name of the server function", at..at + 1).help(shape)
        );
    }
    let name = src[at..name_end].to_string();
    let name_span = at..name_end;
    let open = scan::skip_trivia(src, name_end, src.len())?;
    if !src[open..].starts_with('(') {
        return Err(
            Diagnostic::new(format!("expected `(` after `fn {name}`"), open..open + 1).help(shape)
        );
    }
    let close = scan::find_close(src, open, src.len())?;
    let params = parse_params(src, open + 1, close)?;
    if let Some(p) = params.iter().find(|p| p.default.is_some()) {
        return Err(Diagnostic::new("a server function argument has no default", p.span.clone())
            .help("the caller passes every argument: write `name: Type`"));
    }
    // the body is the first `{` outside brackets: a type has none
    let mut i = close + 1;
    let mut depth = 0usize;
    let body_open = loop {
        if i >= src.len() {
            return Err(Diagnostic::new(
                format!("server function `{name}` has no body"),
                name_span,
            )
            .help(shape));
        }
        let (kind, end) = scan::token(src, i)?;
        match kind {
            Kind::Open(b'{') if depth == 0 => break i,
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        i = end;
    };
    let between = scan::skip_trivia(src, close + 1, body_open)?;
    let ret = if between == body_open {
        None
    } else if let Some(rest) = src[between..body_open].strip_prefix("->") {
        let from = between + 2 + (rest.len() - rest.trim_start().len());
        let ty = from..between + 2 + rest.trim_end().len();
        if ty.is_empty() {
            return Err(
                Diagnostic::new("expected a type after `->`", between..between + 2).help(shape)
            );
        }
        if let Err(e) = syn::parse_str::<syn::Type>(&src[ty.clone()]) {
            return Err(map_wrapped(&e, &src[ty.clone()], 0, ty.start, &src[ty.clone()]));
        }
        Some(ty)
    } else {
        return Err(Diagnostic::new("expected `->` and a type, or the body", between..body_open)
            .help(shape));
    };
    let body_close = scan::find_close(src, body_open, src.len())?;
    let returns_html = ret.as_ref().is_some_and(|t| {
        let t = &src[t.clone()];
        returns_view(t) || crate::ast::returns_html(t)
    });
    let tail = if returns_html { server_tail(src, body_open + 1..body_close)? } else { None };
    if tail.is_none() && ret.as_ref().is_some_and(|t| returns_view(&src[t.clone()])) {
        return Err(Diagnostic::new(
            format!("server function `{name}` returns a `View` but does not end in `<view>`"),
            body_open..body_close + 1,
        )
        .help("end the body with `<view><p>\"markup\"</p></view>`"));
    }
    let view = match tail {
        Some(block) => {
            validate_block(src, body_open + 1..block.start)?;
            let mut p = Template {
                src,
                pos: block.content.start,
                end: block.content.end,
                style_ok: false,
                style: None,
            };
            let nodes = p.children(&Close::Eof)?;
            Some(ServerView { setup: body_open + 1..block.start, nodes })
        }
        None => {
            validate_block(src, body_open + 1..body_close)?;
            None
        }
    };
    Ok((
        ServerFn {
            view,
            method,
            encoding,
            extractors,
            name,
            name_span,
            params,
            ret,
            body: body_open..body_close + 1,
        },
        body_close + 1,
    ))
}

/// The body of a component or server function ends with one `<view>` (or `<>`) that is closed,
/// takes no attributes and has nothing after it
fn check_tail(src: &str, tail: &[Block], end: usize) -> Result<()> {
    let mut at = tail.first().map_or(end, |b| b.start);
    for (n, b) in tail.iter().enumerate() {
        let name = if b.short { "<>" } else { "<view>" };
        if b.tag == Tag::Style {
            return Err(Diagnostic::new("`<style>` is not next to the view", b.open.clone())
                .label("a style goes inside the view")
                .help("write it in `<view>`, after the markup: `<view><div /><style>div { }</style></view>`"));
        }
        if !b.closed {
            return Err(Diagnostic::new(format!("unclosed `{name}`"), b.open.clone())
                .label(format!("expected `{}` before the end of the component", b.closing())));
        }
        if scan::skip_trivia(src, at, b.start)? != b.start {
            return Err(Diagnostic::new("code between the blocks of a component", at..b.start)
                .label("only a `<view>` can follow the setup code")
                .help("put the code before the `<view>`"));
        }
        if tail[..n].iter().any(|o| o.tag == b.tag) {
            return Err(Diagnostic::new("a component has one `<view>` block", b.open.clone()));
        }
        if let Some(a) = b.attrs.first() {
            return Err(Diagnostic::new("`<view>` takes no attributes", a.name_span.clone()));
        }
        at = b.end;
    }
    if scan::skip_trivia(src, at, end)? != end {
        return Err(Diagnostic::new("code after the view of a component", at..end)
            .label("`<view>` ends the component")
            .help("put the code before the `<view>`"));
    }
    Ok(())
}

fn style_lang(b: &Block) -> Result<StyleLang> {
    let mut lang = StyleLang::Css;
    for a in &b.attrs {
        if a.name != "lang" {
            return Err(Diagnostic::new(
                format!("`<style>` has no attribute `{}`", a.name),
                a.name_span.clone(),
            )
            .help("the only attribute is `lang`: `<style lang=\"scss\">`"));
        }
        let (Some(value), Some(span)) = (&a.value, &a.value_span) else {
            return Err(Diagnostic::new("`lang` needs a value", a.name_span.clone())
                .help("`<style lang=\"scss\">`"));
        };
        lang = match value.as_str() {
            "css" => StyleLang::Css,
            "scss" => StyleLang::Scss,
            "sass" => StyleLang::Sass,
            other => {
                return Err(Diagnostic::new(
                    format!("unknown style language `{other}`"),
                    span.clone(),
                )
                .label("expected `css`, `scss` or `sass`"));
            }
        };
    }
    Ok(lang)
}

/// The `<view>` that ends the body of a server function
fn server_tail(src: &str, body: std::ops::Range<usize>) -> Result<Option<Block>> {
    let blocks = crate::blocks::find(src, body.start, body.end);
    let Some(block) = blocks.into_iter().find(|b| b.tag == Tag::View) else { return Ok(None) };
    check_tail(src, std::slice::from_ref(&block), body.end)?;
    Ok(Some(block))
}

fn parse_component(src: &str, after_kw: usize) -> Result<(Component, usize)> {
    let mut i = scan::skip_trivia(src, after_kw, src.len())?;
    let (_, name_end) = scan::token(src, i)?;
    let name = src[i..name_end].to_string();
    let name_span = i..name_end;
    i = scan::skip_trivia(src, name_end, src.len())?;

    let (mut generics, mut generic_args, mut unused) = (None, String::new(), Vec::new());
    if src[i..].starts_with('<') {
        let close = scan::find_angle_close(src, i, src.len())?;
        let text = &src[i..=close];
        let parsed =
            syn::parse_str::<syn::Generics>(text).map_err(|e| map_wrapped(&e, text, 0, i, text))?;
        let mut args = Vec::new();
        for p in &parsed.params {
            let (arg, at, default) = match p {
                syn::GenericParam::Lifetime(l) => (l.lifetime.to_string(), l.lifetime.span(), None),
                syn::GenericParam::Type(t) => {
                    (t.ident.to_string(), t.ident.span(), t.default.as_ref().map(|d| d.0.span))
                }
                syn::GenericParam::Const(c) => {
                    (c.ident.to_string(), c.ident.span(), c.default.as_ref().map(|d| d.0.span))
                }
            };
            unused.push((arg.clone(), at));
            // the impls repeat the parameters, and an impl takes no defaults
            if let Some(at) = default {
                let e = syn::Error::new(at, "a component's generic parameter has no default");
                return Err(map_wrapped(&e, text, 0, i, text).help(
                    "the props the caller passes decide the type: write `<T>` or `<T: Bound>`",
                ));
            }
            args.push(arg);
        }
        generics = Some(i..close + 1);
        generic_args = format!("<{}>", args.join(", "));
        i = scan::skip_trivia(src, close + 1, src.len())?;
    }

    let mut params = Vec::new();
    if src[i..].starts_with('(') {
        let close = scan::find_close(src, i, src.len())?;
        params = parse_params(src, i + 1, close)?;
        i = scan::skip_trivia(src, close + 1, src.len())?;
    }
    // the caller writes no types, so only a prop can decide a parameter (rustc would say E0392)
    unused.retain(|(name, _)| {
        !params.iter().any(|p| {
            let ty = &src[p.ty.clone()];
            match name.strip_prefix('\'') {
                Some(_) => ty.match_indices(name.as_str()).any(|(at, _)| {
                    !ty[at + name.len()..].starts_with(|c: char| c == '_' || c.is_alphanumeric())
                }),
                None => scan::mentions(ty, name),
            }
        })
    });
    if let (Some((name, at)), Some(g)) = (unused.first(), &generics) {
        let text = &src[g.clone()];
        let e = syn::Error::new(*at, format!("`{name}` isn't in the type of any prop"));
        return Err(map_wrapped(&e, text, 0, g.start, text)
            .label("no prop decides this parameter")
            .help(format!(
                "use it in a prop's type, like `value: {name}` or `items: Vec<{name}>`"
            )));
    }

    let mut where_clause = None;
    if scan::token(src, i).is_ok_and(|(_, end)| &src[i..end] == "where") {
        // the body's `{` ends it: a bound has braces only inside brackets
        let mut j = i;
        while j < src.len() && !src[j..].starts_with('{') {
            j = match scan::token(src, j)? {
                (scan::Kind::Open(_), _) => scan::find_close(src, j, src.len())? + 1,
                (_, end) => end,
            };
        }
        let text = src[i..j].trim_end();
        syn::parse_str::<syn::WhereClause>(text).map_err(|e| map_wrapped(&e, text, 0, i, text))?;
        where_clause = Some(i..i + text.len());
        i = j;
    }
    if !src[i..].starts_with('{') {
        return Err(Diagnostic::new(
            format!("expected `{{` to start the body of component `{name}`"),
            i..i + 1,
        )
        .label("component body expected here")
        .help(
            "a component looks like `component Name(prop: Type) { setup code; <view><div /></view> }`",
        ));
    }
    let open = i;
    let close = crate::blocks::body_close(src, open, src.len())?;
    let body = open + 1..close;

    // a `<view>` (or `<>`) ends the body; an optional `<style>` stands in it.
    let tail = crate::blocks::find(src, body.start, body.end);
    let Some(first) = tail.first() else {
        return Err(Diagnostic::new(
            format!("component `{name}` has no `<view>` block"),
            name_span.clone(),
        )
        .label("missing `<view>`")
        .help("end the component body with `<view><div>\"hello\"</div></view>`"));
    };
    check_tail(src, &tail, body.end)?;
    let Some(view_block) = tail.iter().find(|b| b.tag == Tag::View) else {
        return Err(Diagnostic::new(
            format!("component `{name}` has no `<view>` block"),
            name_span.clone(),
        )
        .label("missing `<view>`")
        .help("end the component body with `<view><div>\"hello\"</div></view>`"));
    };
    let setup = body.start..first.start;
    validate_block(src, setup.clone())?;
    let mut p = Template {
        src,
        pos: view_block.content.start,
        end: view_block.content.end,
        style_ok: true,
        style: None,
    };
    let view = p.children(&Close::Eof)?;
    let style = p.style.as_ref().map(|b| b.content.clone());
    let style_lang = match &p.style {
        Some(b) => style_lang(b)?,
        None => StyleLang::Css,
    };
    Ok((
        Component {
            name,
            name_span,
            generics,
            generic_args,
            where_clause,
            params,
            setup,
            view,
            style,
            style_lang,
        },
        close + 1,
    ))
}

fn parse_params(src: &str, from: usize, to: usize) -> Result<Vec<Param>> {
    let text = &src[from..to];
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut params = Vec::new();
    let mut start = from;
    loop {
        let comma = scan::find_top_level(src, start, to, |k, t, _| k == Kind::Punct && t == ",")?;
        let piece_end = comma.unwrap_or(to);
        let piece = &src[start..piece_end];
        if !piece.trim().is_empty() {
            let lead = piece.len() - piece.trim_start().len();
            let ps = start + lead;
            let colon = scan::find_top_level(src, ps, piece_end, |k, t, i| {
                k == Kind::Punct
                    && t == ":"
                    && src.as_bytes().get(i + 1) != Some(&b':')
                    && (i == 0 || src.as_bytes()[i - 1] != b':')
            })?;
            let Some(colon) = colon else {
                return Err(Diagnostic::new("parameter needs a type", ps..piece_end)
                    .help("write `name: Type`"));
            };
            // `name: Type = default`: the first `=` outside brackets that isn't part of `==`, `=>`, `<=`, `>=`
            let eq = scan::find_top_level(src, colon + 1, piece_end, |k, t, i| {
                let b = src.as_bytes();
                k == Kind::Punct
                    && t == "="
                    && b.get(i + 1) != Some(&b'=')
                    && b.get(i + 1) != Some(&b'>')
                    && (i == 0 || !matches!(b[i - 1], b'=' | b'<' | b'>' | b'!'))
            })?;
            let decl_end = start + src[start..eq.unwrap_or(piece_end)].trim_end().len();
            let typed = &src[ps..decl_end];
            if let Err(e) = syn::parse_str::<syn::FnArg>(typed) {
                return Err(map_wrapped(&e, typed, 0, ps, typed).help(
                    "parameters are `name: Type` or `name: Type = default`, separated by commas",
                ));
            }
            let default = match eq {
                Some(e) => {
                    let value_start = e
                        + 1
                        + (src[e + 1..piece_end].len() - src[e + 1..piece_end].trim_start().len());
                    let value_end = start + piece.trim_end().len();
                    if value_start >= value_end {
                        return Err(Diagnostic::new("a default needs a value", e..piece_end)
                            .help("write `name: Type = value`"));
                    }
                    Some(value_start..value_end)
                }
                None => None,
            };
            let before = &src[ps..colon];
            let name = before.trim().trim_start_matches("mut ").trim().to_string();
            let name_at = ps + before.rfind(name.as_str()).unwrap_or(0);
            let ty_start = colon
                + 1
                + (src[colon + 1..decl_end].len() - src[colon + 1..decl_end].trim_start().len());
            params.push(Param {
                name,
                ty: ty_start..decl_end,
                span: ps..start + piece.trim_end().len(),
                decl: name_at..decl_end,
                default,
            });
        }
        match comma {
            Some(c) => start = c + 1,
            None => break,
        }
    }
    Ok(params)
}

fn validate_block(src: &str, range: Span) -> Result<()> {
    let (hidden, marks) = hide_js(&src[range.clone()], range.start)?;
    let text = hidden.as_str();
    if text.trim().is_empty() {
        return Ok(());
    }
    let wrapped = format!("{{{text}}}");
    match syn::parse_str::<syn::Block>(&wrapped) {
        Ok(block) => {
            let mut found = BrowserOnly::new(&wrapped, 1, &marks);
            syn::visit::Visit::visit_block(&mut found, &block);
            found.finish(range.start)
        }
        Err(e) => Err(map_wrapped(&e, &wrapped, 1, range.start, text)),
    }
}

fn map_wrapped(
    e: &syn::Error,
    wrapped: &str,
    prefix_len: usize,
    base: usize,
    text: &str,
) -> Diagnostic {
    let idx = LineIndex::new(wrapped);
    let s = idx.offset(wrapped, e.span().start().line.saturating_sub(1), e.span().start().column);
    let en = idx.offset(wrapped, e.span().end().line.saturating_sub(1), e.span().end().column);
    let s = s.saturating_sub(prefix_len).min(text.len());
    let en = en.saturating_sub(prefix_len).min(text.len());
    // "unexpected end of input": the code is unfinished, so point at its last token
    let trimmed = text.trim_end();
    if s >= trimmed.len()
        && let Some((i, c)) = trimmed.char_indices().last()
    {
        return Diagnostic::new(e.to_string(), base + i..base + i + c.len_utf8());
    }
    let en = if en > s { en } else { (s + 1).min(text.len()).max(s) };
    Diagnostic::new(e.to_string(), base + s..base + en)
}

/// Validates `{expr}`-like Rust as an expression, or as block contents if it isn't one
pub fn validate_expr(src: &str, range: Span) -> Result<bool> {
    let (owned, marks) = hide_js(&src[range.clone()], range.start)?;
    let text = owned.as_str();
    if text.trim().is_empty() {
        return Err(Diagnostic::new(
            "empty expression",
            range.start.saturating_sub(1)..range.end + 1,
        )
        .label("expected a Rust expression between the braces"));
    }
    match syn::parse_str::<syn::Expr>(text) {
        Ok(expr) => {
            let mut found = BrowserOnly::new(text, 0, &marks);
            syn::visit::Visit::visit_expr(&mut found, &expr);
            found.finish(range.start)?;
            Ok(true)
        }
        Err(e) => {
            let wrapped = format!("{{{text}}}");
            match syn::parse_str::<syn::Block>(&wrapped) {
                Ok(block) => {
                    let mut found = BrowserOnly::new(&wrapped, 1, &marks);
                    syn::visit::Visit::visit_block(&mut found, &block);
                    found.finish(range.start)?;
                    Ok(false)
                }
                Err(_) => Err(map_wrapped(&e, text, 0, range.start, text)),
            }
        }
    }
}

/// Finds the `js { }` constructs that run while the page is rendered. The server renders it too
/// and has no browser, so a `js` belongs in a closure (an effect, an event handler), an `async`
/// block or a function.
struct BrowserOnly<'a> {
    text: &'a str,
    index: LineIndex,
    prefix: usize,
    marks: &'a [Span],
    depth: usize,
    bare: Option<Span>,
}

impl<'a> BrowserOnly<'a> {
    fn new(text: &'a str, prefix: usize, marks: &'a [Span]) -> BrowserOnly<'a> {
        BrowserOnly { text, index: LineIndex::new(text), prefix, marks, depth: 0, bare: None }
    }

    fn at(&mut self, span: proc_macro2::Span) {
        if self.depth > 0 || self.bare.is_some() {
            return;
        }
        let start = span.start();
        let off = self.index.offset(self.text, start.line.saturating_sub(1), start.column);
        let off = off.saturating_sub(self.prefix);
        self.bare = self.marks.iter().find(|m| m.start == off).cloned();
    }

    fn finish(self, base: usize) -> Result<()> {
        match self.bare {
            None => Ok(()),
            Some(m) => Err(Diagnostic::new(
                "`js` runs in the browser, and this code also runs on the server",
                base + m.start..base + m.end,
            )
            .help(
                "put it in a closure that runs later: `effect(move || { js { ... } })`, an event handler or `on_cleanup`",
            )),
        }
    }
}

impl<'ast> syn::visit::Visit<'ast> for BrowserOnly<'_> {
    fn visit_expr_closure(&mut self, node: &'ast syn::ExprClosure) {
        self.depth += 1;
        syn::visit::visit_expr_closure(self, node);
        self.depth -= 1;
    }

    fn visit_expr_async(&mut self, node: &'ast syn::ExprAsync) {
        self.depth += 1;
        syn::visit::visit_expr_async(self, node);
        self.depth -= 1;
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        self.depth += 1;
        syn::visit::visit_item_fn(self, node);
        self.depth -= 1;
    }

    fn visit_expr_block(&mut self, node: &'ast syn::ExprBlock) {
        self.at(node.block.brace_token.span.open());
        syn::visit::visit_expr_block(self, node);
    }

    fn visit_expr_tuple(&mut self, node: &'ast syn::ExprTuple) {
        self.at(node.paren_token.span.open());
        syn::visit::visit_expr_tuple(self, node);
    }
}

/// The text with every `js { }` construct replaced by an empty block as long as it is, so that
/// `syn` can check the Rust around it and its errors still point at the right place
fn hide_js(text: &str, offset: usize) -> Result<(String, Vec<Span>)> {
    if !text.contains("js") {
        return Ok((text.to_string(), Vec::new()));
    }
    let mut marks = Vec::new();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let Ok((kind, end)) = scan::token(text, i) else {
            out.push_str(&text[i..]);
            break;
        };
        if kind == scan::Kind::Js {
            let (open, close) = if text[end..].trim_start().starts_with(['?', '.']) {
                ('(', ')')
            } else {
                ('{', '}')
            };
            marks.push(i..end);
            out.push(open);
            out.extend(std::iter::repeat_n(' ', end - i - 2));
            out.push(close);
            if let Some(js) = scan::js_at(text, i).ok().flatten() {
                check_captures(text, &js, offset)?;
            }
        } else {
            out.push_str(&text[i..end]);
        }
        i = end;
    }
    Ok((out, marks))
}

/// Captures are plain names: `js(width, height) { ... }`
fn check_captures(text: &str, js: &scan::Js, offset: usize) -> Result<()> {
    let Some(c) = &js.captures else { return Ok(()) };
    let mut at = c.start;
    for name in text[c.clone()].split(',') {
        let trimmed = name.trim();
        if !trimmed.is_empty() && !is_ident(trimmed) {
            let start = at + (name.len() - name.trim_start().len());
            return Err(Diagnostic::new(
                "a capture of `js` is a plain name",
                offset + start..offset + start + trimmed.len(),
            )
            .help("`js(width, height) { ... }`: put the value in a variable first"));
        }
        at += name.len() + 1;
    }
    Ok(())
}

enum Close {
    Eof,
    Brace(Span),
    Tag(String, Span),
}

struct Template<'a> {
    src: &'a str,
    pos: usize,
    end: usize,
    style_ok: bool,
    style: Option<Block>,
}

impl Template<'_> {
    fn trivia(&mut self) -> Result<()> {
        self.pos = scan::skip_trivia(self.src, self.pos, self.end)?;
        Ok(())
    }

    fn rest(&self) -> &str {
        &self.src[self.pos..self.end]
    }

    fn children(&mut self, close: &Close) -> Result<Vec<Node>> {
        let mut nodes = Vec::new();
        loop {
            self.trivia()?;
            if self.pos >= self.end {
                return match close {
                    Close::Eof => Ok(nodes),
                    Close::Brace(open) => Err(Diagnostic::new("unclosed block", open.clone())
                        .label("this `{` is never closed")),
                    Close::Tag(name, open) => {
                        Err(Diagnostic::new(format!("unclosed tag `<{name}>`"), open.clone())
                            .label(format!("expected `</{name}>` before the end of the view")))
                    }
                };
            }
            let c = self.src.as_bytes()[self.pos];
            match c {
                b'<' if self.src[self.pos + 1..self.end].starts_with('/') => {
                    let start = self.pos;
                    let name_start = self.pos + 2;
                    let (name, name_end) = self.tag_name(name_start)?;
                    let mut p = scan::skip_trivia(self.src, name_end, self.end)?;
                    if !self.src[p..self.end].starts_with('>') {
                        return Err(Diagnostic::new(
                            "expected `>` to finish the closing tag",
                            p..p + 1,
                        ));
                    }
                    p += 1;
                    return match close {
                        Close::Tag(expected, _) if *expected == name => {
                            self.pos = p;
                            Ok(nodes)
                        }
                        Close::Tag(expected, open) => {
                            Err(Diagnostic::new("mismatched closing tag", start..p)
                                .label(format!("expected `</{expected}>`, found `</{name}>`"))
                                .note(open.clone(), format!("`<{expected}>` opened here")))
                        }
                        _ => Err(Diagnostic::new(
                            format!("unexpected closing tag `</{name}>`"),
                            start..p,
                        )
                        .label("there is no open tag to close here")),
                    };
                }
                b'<' if self.at_style() => {
                    let at = self.pos;
                    let block =
                        crate::blocks::open_at(self.src, at, self.end).ok_or_else(|| {
                            Diagnostic::new("malformed `<style>` tag", at..at + 6)
                                .help("attributes are written `lang=\"scss\"`")
                        })?;
                    if !(self.style_ok && matches!(close, Close::Eof)) {
                        return Err(Diagnostic::new(
                            "`<style>` stands directly in `<view>`",
                            block.open.clone(),
                        )
                        .label(
                            "not inside an element, `if` or `for`, and not in a server function",
                        ));
                    }
                    if !block.closed {
                        return Err(Diagnostic::new("unclosed `<style>`", block.open.clone())
                            .label("expected `</style>` before the end of the view"));
                    }
                    if self.style.is_some() {
                        return Err(Diagnostic::new(
                            "a component has one `<style>` block",
                            block.open.clone(),
                        ));
                    }
                    self.pos = block.end;
                    self.style = Some(block);
                }
                b'<' => nodes.push(self.element()?),
                b'"' => nodes.push(Node::Text(self.text()?)),
                b'{' => {
                    let open = self.pos;
                    let close_at = scan::find_close(self.src, open, self.end)?;
                    let expr = open + 1..close_at;
                    validate_expr(self.src, expr.clone())?;
                    self.pos = close_at + 1;
                    nodes.push(Node::Expr(expr));
                }
                b'}' => {
                    if let Close::Brace(_) = close {
                        self.pos += 1;
                        return Ok(nodes);
                    }
                    return Err(Diagnostic::new("unexpected `}`", self.pos..self.pos + 1));
                }
                _ => {
                    let (kind, end) = scan::token(self.src, self.pos)?;
                    let word = &self.src[self.pos..end];
                    if kind == Kind::Ident && word == "if" {
                        nodes.push(Node::If(self.if_node()?));
                    } else if kind == Kind::Ident && word == "for" {
                        nodes.push(Node::For(self.for_node()?));
                    } else if kind == Kind::Ident && word == "match" {
                        nodes.push(Node::Match(self.match_node()?));
                    } else if kind == Kind::Ident && matches!(word, "while" | "loop" | "let") {
                        return Err(Diagnostic::new(format!("`{word}` is not supported in a view"), self.pos..end)
                            .help("use `if`, `for ... key ...`, or compute the value in the setup code and write `{value}`"));
                    } else {
                        let text_end = self
                            .rest()
                            .find(['<', '{', '}', '"', '\n'])
                            .map(|n| self.pos + n)
                            .unwrap_or(self.end);
                        return Err(Diagnostic::new(
                            "text in a view must be a quoted string",
                            self.pos..text_end.max(end),
                        )
                        .label("not an element, string, `{expression}`, `if` or `for`")
                        .help("write it as \"text\""));
                    }
                }
            }
        }
    }

    fn at_style(&self) -> bool {
        self.src[self.pos + 1..self.end]
            .strip_prefix("style")
            .is_some_and(|r| !r.starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '-'))
    }

    fn tag_name(&self, at: usize) -> Result<(String, usize)> {
        let mut j = at;
        for (o, ch) in self.src[at..self.end].char_indices() {
            if ch.is_alphanumeric() || ch == '_' || ch == '-' {
                j = at + o + ch.len_utf8();
            } else {
                break;
            }
        }
        if j == at {
            return Err(Diagnostic::new(
                "expected a tag name after `<`",
                at.saturating_sub(1)..at + 1,
            )
            .label("tag name expected"));
        }
        Ok((self.src[at..j].to_string(), j))
    }

    fn element(&mut self) -> Result<Node> {
        let start = self.pos;
        let (name, name_end) = self.tag_name(start + 1)?;
        let name_span = start + 1..name_end;
        let is_component = name.starts_with(|c: char| c.is_uppercase());
        self.pos = name_end;
        let mut attrs = Vec::new();
        let self_closing;
        loop {
            self.trivia()?;
            let rest = self.rest();
            if rest.starts_with("/>") {
                self.pos += 2;
                self_closing = true;
                break;
            }
            if rest.starts_with('>') {
                self.pos += 1;
                self_closing = false;
                break;
            }
            if rest.is_empty() {
                return Err(Diagnostic::new(format!("unclosed tag `<{name}`"), start..name_end)
                    .label("the tag is never finished with `>` or `/>`"));
            }
            attrs.push(self.attr(&name)?);
        }
        let open_tag = start..self.pos;
        let void = !is_component && VOID_TAGS.contains(&name.as_str());
        let mut children = Vec::new();
        if !self_closing && !void {
            children = self.children(&Close::Tag(name.clone(), start..name_end))?;
        } else if void && !self_closing {
            // `<input ...>`: a closing tag would be an error, caught by `children` of the parent.
        }
        if name == "slot" && !is_component {
            let mut slot_name = None;
            for a in &attrs {
                if a.name != "name" {
                    return Err(Diagnostic::new(
                        format!("`<slot>` has no attribute `{}`", a.name),
                        a.name_span.clone(),
                    )
                    .help("the only attribute is `name=\"...\"`"));
                }
                match &a.value {
                    AttrValue::Text(t) if t.is_static() => {
                        slot_name = Some(self.src[t.span.start + 1..t.span.end - 1].to_string())
                    }
                    _ => {
                        return Err(Diagnostic::new(
                            "the name of a slot is a plain string",
                            a.name_span.clone(),
                        )
                        .help("`<slot name=\"title\" />`"));
                    }
                }
                if !slot_name.as_deref().is_some_and(is_ident) {
                    return Err(Diagnostic::new(
                        "the name of a slot must be a Rust identifier (it is a prop of the component)",
                        a.name_span.clone(),
                    ));
                }
            }
            return Ok(Node::Slot(start..self.pos, slot_name));
        }
        Ok(Node::Element(Element {
            name,
            name_span,
            is_component,
            attrs,
            children,
            span: start..open_tag.end.max(self.pos),
        }))
    }

    fn attr(&mut self, tag: &str) -> Result<Attr> {
        let start = self.pos;
        // `{..attrs}`: what a component's caller wrote that isn't a prop, put on this element
        if self.rest().starts_with("{..") {
            let close = scan::find_close(self.src, start, self.end)?;
            let expr = start + 3..close;
            validate_expr(self.src, expr.clone())?;
            self.pos = close + 1;
            return Ok(Attr {
                name: "..".into(),
                name_span: start..start + 3,
                value: AttrValue::Expr(expr),
            });
        }
        let mut j = start;
        for (o, ch) in self.src[start..self.end].char_indices() {
            if ch.is_alphanumeric() || matches!(ch, '_' | '-' | ':') {
                j = start + o + ch.len_utf8();
            } else {
                break;
            }
        }
        if j == start {
            let ch = self.rest().chars().next().unwrap();
            return Err(Diagnostic::new(
                format!("unexpected `{ch}` in tag `<{tag}>`"),
                start..start + ch.len_utf8(),
            )
            .label("expected an attribute name, `>` or `/>`"));
        }
        let name = self.src[start..j].to_string();
        let name_span = start..j;
        self.pos = j;
        self.trivia()?;
        if !self.rest().starts_with('=') {
            return Ok(Attr { name, name_span, value: AttrValue::Flag });
        }
        self.pos += 1;
        self.trivia()?;
        let value = match self.rest().as_bytes().first() {
            Some(b'"') => AttrValue::Text(self.text()?),
            Some(b'{') => {
                let open = self.pos;
                let close = scan::find_close(self.src, open, self.end)?;
                let expr = open + 1..close;
                validate_expr(self.src, expr.clone())?;
                self.pos = close + 1;
                AttrValue::Expr(expr)
            }
            Some(b'j') if scan::js_at(&self.src[..self.end], self.pos)?.is_some() => {
                let js = scan::js_at(&self.src[..self.end], self.pos)?.expect("checked");
                check_captures(self.src, &js, 0)?;
                let expr = self.pos..js.end;
                self.pos = js.end;
                AttrValue::Expr(expr)
            }
            _ => {
                return Err(Diagnostic::new(
                    format!("value of `{name}` must be a \"string\" or a {{expression}}"),
                    self.pos..(self.pos + 1).min(self.end),
                )
                .label("quote it, or wrap it in braces"));
            }
        };
        Ok(Attr { name, name_span, value })
    }

    fn text(&mut self) -> Result<Text> {
        let start = self.pos;
        let (_, end) = scan::token(&self.src[..self.end], start)?;
        let inner = start + 1..end - 1;
        let mut parts = Vec::new();
        let mut lit_start = inner.start;
        let mut i = inner.start;
        let b = self.src.as_bytes();
        while i < inner.end {
            match b[i] {
                b'\\' if b.get(i + 1) == Some(&b'u') && b.get(i + 2) == Some(&b'{') => {
                    if let Some(rel) = b[i + 3..inner.end].iter().position(|&c| c == b'}') {
                        i = i + 3 + rel + 1;
                    } else {
                        i += 2;
                    }
                }
                b'\\' => i += 2,
                b'{' if b.get(i + 1) == Some(&b'{') => i += 2,
                b'}' if b.get(i + 1) == Some(&b'}') => i += 2,
                b'}' => {
                    return Err(Diagnostic::new("unmatched `}` in string", i..i + 1)
                        .help("write `}}` for a literal brace"));
                }
                b'{' => {
                    if i > lit_start {
                        parts.push(Part::Lit(lit_start..i));
                    }
                    let close = scan::find_close(self.src, i, inner.end)
                        .map_err(|d| d.help("write `{{` for a literal brace"))?;
                    let (expr, spec) = split_spec(self.src, i + 1, close)?;
                    validate_expr(self.src, expr.clone())?;
                    parts.push(Part::Interp { expr, spec });
                    i = close + 1;
                    lit_start = i;
                }
                _ => i += 1,
            }
        }
        if inner.end > lit_start {
            parts.push(Part::Lit(lit_start..inner.end));
        }
        self.pos = end;
        Ok(Text { span: start..end, parts })
    }

    fn header(&mut self, kw_end: usize) -> Result<(Span, usize)> {
        // The block's `{` is the first one outside any parentheses or brackets.
        let mut i = kw_end;
        let mut depth = 0usize;
        while i < self.end {
            let (kind, end) = scan::token(&self.src[..self.end], i)?;
            match kind {
                Kind::Open(b'{') if depth == 0 => return Ok((kw_end..i, i)),
                Kind::Open(_) => depth += 1,
                Kind::Close(_) => depth = depth.saturating_sub(1),
                _ => {}
            }
            i = end;
        }
        Err(Diagnostic::new("expected `{` to open the block", kw_end..self.end.min(kw_end + 1)))
    }

    fn if_node(&mut self) -> Result<If> {
        let start = self.pos;
        let (cond, open) = self.header(start + 2)?;
        let cond_text = &self.src[cond.clone()];
        let trimmed = cond_text.trim();
        if trimmed.is_empty() {
            return Err(Diagnostic::new("`if` needs a condition", start..start + 2)
                .label("condition expected"));
        }
        let lead = cond_text.len() - cond_text.trim_start().len();
        let cond = cond.start + lead..cond.start + lead + trimmed.len();
        let mut binding = None;
        if let Some(rest) = trimmed.strip_prefix("let ") {
            let pat_start = cond.start + "let ".len() + (rest.len() - rest.trim_start().len());
            let Some(eq) = let_equals(&self.src[pat_start..cond.end]) else {
                return Err(Diagnostic::new("`if let` needs `= value`", cond.clone())
                    .label("expected `PATTERN = value`"));
            };
            let pat = pat_start..pat_start + self.src[pat_start..pat_start + eq].trim_end().len();
            let value_start = pat_start + eq + 1;
            let value_start = value_start
                + (self.src[value_start..cond.end].len()
                    - self.src[value_start..cond.end].trim_start().len());
            binding = Some((pat, value_start..cond.end));
        }
        let wrapped = format!("if {trimmed} {{}}");
        if let Err(e) = syn::parse_str::<syn::Expr>(&wrapped) {
            return Err(map_wrapped(&e, &wrapped, 3, cond.start, trimmed));
        }
        self.pos = open + 1;
        let then = self.children(&Close::Brace(open..open + 1))?;
        let mut otherwise = None;
        let save = self.pos;
        self.trivia()?;
        let (kind, end) = if self.pos < self.end {
            scan::token(&self.src[..self.end], self.pos)?
        } else {
            (Kind::Space, self.pos)
        };
        if kind == Kind::Ident && &self.src[self.pos..end] == "else" {
            self.pos = end;
            self.trivia()?;
            if self.rest().starts_with('{') {
                let open = self.pos;
                self.pos += 1;
                otherwise = Some(self.children(&Close::Brace(open..open + 1))?);
            } else if self.rest().starts_with("if") {
                otherwise = Some(vec![Node::If(self.if_node()?)]);
            } else {
                return Err(Diagnostic::new(
                    "expected `{` or `if` after `else`",
                    self.pos..(self.pos + 1).min(self.end),
                ));
            }
        } else {
            self.pos = save;
        }
        Ok(If { span: start..self.pos, cond, binding, then, otherwise })
    }

    fn match_node(&mut self) -> Result<Match> {
        let start = self.pos;
        let (head, open) = self.header(start + 5)?;
        let text = &self.src[head.clone()];
        let lead = text.len() - text.trim_start().len();
        let scrutinee = head.start + lead..head.start + lead + text.trim().len();
        if scrutinee.is_empty() {
            return Err(
                Diagnostic::new("`match` needs a value", start..start + 5).label("value expected")
            );
        }
        let wrapped = format!("match {} {{}}", &self.src[scrutinee.clone()]);
        if let Err(e) = syn::parse_str::<syn::Expr>(&wrapped) {
            return Err(map_wrapped(
                &e,
                &wrapped,
                6,
                scrutinee.start,
                &self.src[scrutinee.clone()],
            ));
        }
        self.pos = open + 1;
        let mut arms = Vec::new();
        loop {
            self.trivia()?;
            if self.pos >= self.end {
                return Err(Diagnostic::new("unclosed `match`", start..start + 5)
                    .label("this `match` is never closed"));
            }
            if self.rest().starts_with('}') {
                self.pos += 1;
                break;
            }
            let from = self.pos;
            let arrow = scan::find_top_level(self.src, from, self.end, |k, t, i| {
                k == Kind::Punct && t == "=" && self.src[i + 1..].starts_with('>')
            })?;
            let Some(arrow) = arrow else {
                return Err(Diagnostic::new(
                    "expected `PATTERN => { ... }`",
                    from..(from + 1).min(self.end),
                )
                .help("each arm is `pattern => { view }`"));
            };
            let guard_at = scan::find_top_level(self.src, from, arrow, |k, t, _| {
                k == Kind::Ident && t == "if"
            })?;
            let trim = |a: usize, b: usize| {
                let t = &self.src[a..b];
                let lead = t.len() - t.trim_start().len();
                a + lead..a + lead + t.trim().len()
            };
            let (pat, guard) = match guard_at {
                Some(g) => (trim(from, g), Some(trim(g + 2, arrow))),
                None => (trim(from, arrow), None),
            };
            if pat.is_empty() {
                return Err(Diagnostic::new("`match` arm needs a pattern", arrow..arrow + 2));
            }
            if let Some(g) = &guard {
                if g.is_empty() {
                    return Err(Diagnostic::new(
                        "`if` in a `match` arm needs a condition",
                        g.start..arrow,
                    ));
                }
                validate_expr(self.src, g.clone())?;
            }
            let arm = format!("match () {{ {} => {{}} }}", &self.src[pat.clone()]);
            if let Err(e) = syn::parse_str::<syn::Expr>(&arm) {
                return Err(map_wrapped(&e, &arm, 9, pat.start, &self.src[pat.clone()]));
            }
            self.pos = arrow + 2;
            self.trivia()?;
            if !self.rest().starts_with('{') {
                return Err(Diagnostic::new(
                    "the body of a `match` arm in a view must be in `{ }`",
                    self.pos..(self.pos + 1).min(self.end),
                )
                .help("`Some(x) => { <b>\"{x}\"</b> }`"));
            }
            let body_open = self.pos;
            self.pos += 1;
            let body = self.children(&Close::Brace(body_open..body_open + 1))?;
            arms.push(Arm { pat, guard, body });
            self.trivia()?;
            if self.rest().starts_with(',') {
                self.pos += 1;
            }
        }
        if arms.is_empty() {
            return Err(Diagnostic::new("`match` needs at least one arm", start..self.pos));
        }
        Ok(Match { span: start..self.pos, scrutinee, arms })
    }

    fn for_node(&mut self) -> Result<For> {
        let start = self.pos;
        let (header, open) = self.header(start + 3)?;
        let in_at = scan::find_top_level(self.src, header.start, header.end, |k, t, _| {
            k == Kind::Ident && t == "in"
        })?;
        let Some(in_at) = in_at else {
            return Err(Diagnostic::new("`for` needs `in`", start..start + 3)
                .help("`for item in items.get() key item.id { ... }`"));
        };
        let key_at = scan::find_top_level(self.src, in_at + 2, header.end, |k, t, i| {
            k == Kind::Ident && t == "key" && !self.src[..i].trim_end().ends_with(['.', ':'])
        })?;
        let Some(key_at) = key_at else {
            return Err(Diagnostic::new("`for` in a view needs a `key`", start..header.end)
                .label("add `key <expression>` before the `{`")
                .help("keys identify rows so they are reused and moved, not rebuilt: `for todo in todos.get() key todo.id {`"));
        };
        let trim = |a: usize, b: usize| {
            let t = &self.src[a..b];
            let lead = t.len() - t.trim_start().len();
            a + lead..a + lead + t.trim().len()
        };
        let pat = trim(header.start, in_at);
        let iter = trim(in_at + 2, key_at);
        let key = trim(key_at + 3, header.end);
        if pat.is_empty() {
            return Err(Diagnostic::new("`for` needs a pattern", start..in_at + 2));
        }
        if iter.is_empty() {
            return Err(Diagnostic::new("`for` needs something to loop over", in_at..in_at + 2));
        }
        if key.is_empty() {
            return Err(Diagnostic::new("`key` needs an expression", key_at..key_at + 3)
                .help("`key item.id`"));
        }
        let (p, it) = (&self.src[pat.clone()], &self.src[iter.clone()]);
        let wrapped = format!("for {p} in {it} {{}}");
        if let Err(e) = syn::parse_str::<syn::Expr>(&wrapped) {
            // Point into the pattern or the iterator expression.
            let idx = LineIndex::new(&wrapped);
            let at = idx.offset(&wrapped, e.span().start().line - 1, e.span().start().column);
            let (base, rel) = if at < 4 + p.len() {
                (pat.start, at.saturating_sub(4))
            } else {
                (iter.start, at - (4 + p.len() + 4))
            };
            return Err(Diagnostic::new(e.to_string(), base + rel..base + rel + 1));
        }
        validate_expr(self.src, key.clone())?;
        self.pos = open + 1;
        let body = self.children(&Close::Brace(open..open + 1))?;
        Ok(For { span: start..self.pos, pat, iter, key, body })
    }
}

fn split_spec(src: &str, from: usize, to: usize) -> Result<(Span, Option<Span>)> {
    let colon = scan::find_top_level(src, from, to, |k, t, i| {
        k == Kind::Punct
            && t == ":"
            && src.as_bytes().get(i + 1) != Some(&b':')
            && src.as_bytes()[i - 1] != b':'
    })?;
    if let Some(c) = colon {
        let spec = &src[c + 1..to];
        if spec.chars().all(|ch| ch.is_ascii_alphanumeric() || "<>^=+-#.?$_ ".contains(ch))
            && !spec.contains(' ')
        {
            return Ok((from..c, Some(c + 1..to)));
        }
    }
    Ok((from..to, None))
}

fn is_ident(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn let_equals(text: &str) -> Option<usize> {
    let mut i = 0;
    let mut depth = 0usize;
    while i < text.len() {
        let (kind, end) = scan::token(text, i).ok()?;
        match kind {
            Kind::Open(_) => depth += 1,
            Kind::Close(_) => depth = depth.saturating_sub(1),
            Kind::Punct if depth == 0 && &text[i..end] == "=" => {
                let before = text[..i].chars().next_back();
                let after = text[end..].chars().next();
                if !matches!(before, Some('.' | '!' | '<' | '>' | '='))
                    && !matches!(after, Some('=' | '>'))
                {
                    return Some(i);
                }
            }
            _ => {}
        }
        i = end;
    }
    None
}
