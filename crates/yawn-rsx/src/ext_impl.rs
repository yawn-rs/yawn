//! A route is a crate of its own, and an inherent `impl Type { .. }` can only live in the crate of
//! `Type`. Rust accepts the same code in one crate, so a route that adds methods to a type of another
//! module is rewritten into what always compiles: a trait of the route and `impl Trait for Type`.
//! Calls like `value.method()` and `Type::function()` keep working because the trait is in scope in
//! the file that has it.

use std::collections::BTreeSet;

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The index after the string, character or comment that starts at `i`, or `i` when none does
fn skip(s: &[u8], i: usize) -> usize {
    let n = s.len();
    match s[i] {
        b'/' if i + 1 < n && s[i + 1] == b'/' => {
            let mut j = i;
            while j < n && s[j] != b'\n' {
                j += 1;
            }
            j
        }
        b'/' if i + 1 < n && s[i + 1] == b'*' => {
            let mut j = i + 2;
            while j + 1 < n && !(s[j] == b'*' && s[j + 1] == b'/') {
                j += 1;
            }
            (j + 2).min(n)
        }
        b'"' => {
            let mut j = i + 1;
            while j < n && s[j] != b'"' {
                j += if s[j] == b'\\' { 2 } else { 1 };
            }
            (j + 1).min(n)
        }
        b'r' if i + 1 < n
            && (s[i + 1] == b'"' || s[i + 1] == b'#')
            && (i == 0 || !is_ident(s[i - 1])) =>
        {
            let mut j = i + 1;
            let mut hashes = 0;
            while j < n && s[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j >= n || s[j] != b'"' {
                return i;
            }
            j += 1;
            while j < n {
                if s[j] == b'"'
                    && s[j + 1..].iter().take(hashes).filter(|&&c| c == b'#').count() == hashes
                {
                    return (j + 1 + hashes).min(n);
                }
                j += 1;
            }
            n
        }
        b'\'' => {
            // a character literal, not a lifetime
            if i + 2 < n && s[i + 1] == b'\\' {
                let mut j = i + 2;
                while j < n && s[j] != b'\'' {
                    j += 1;
                }
                return (j + 1).min(n);
            }
            if i + 2 < n && s[i + 2] == b'\'' {
                return i + 3;
            }
            i
        }
        _ => i,
    }
}

/// The index of the `}` that closes the `{` at `open`
fn close_of(s: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open;
    while i < s.len() {
        let j = skip(s, i);
        if j != i {
            i = j;
            continue;
        }
        match s[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The first `{` or `;` from `from` that is not inside parentheses or brackets
fn item_end(s: &[u8], from: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = from;
    while i < s.len() {
        let j = skip(s, i);
        if j != i {
            i = j;
            continue;
        }
        match s[i] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b'{' | b';' if depth == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

fn matching_angle(s: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (k, &c) in s.iter().enumerate().skip(open) {
        match c {
            b'<' => depth += 1,
            b'>' if k == 0 || s[k - 1] != b'-' => {
                depth -= 1;
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether the header of an impl, past its generics, is `Trait for Type`
fn of_trait(head: &str) -> bool {
    let head = head.split('{').next().unwrap_or(head);
    let mut depth = 0i32;
    let mut words = String::new();
    let mut previous = ' ';
    for c in head.chars() {
        match c {
            '<' => depth += 1,
            '>' if previous != '-' => depth -= 1,
            _ if depth == 0 => words.push(c),
            _ => {}
        }
        previous = c;
    }
    words.split_whitespace().take_while(|w| *w != "where").any(|w| w == "for")
}

fn strip_visibility(text: &str) -> &str {
    let t = text.trim_start();
    let Some(rest) = t.strip_prefix("pub") else { return t };
    if !rest.starts_with([' ', '(']) {
        return t;
    }
    let rest = rest.trim_start();
    match rest.strip_prefix('(') {
        Some(inner) => inner.split_once(')').map_or(t, |(_, after)| after.trim_start()),
        None => rest,
    }
}

/// The names of the generic parameters of an impl: `'a, T: Clone, const N: usize` gives `'a, T, N`
fn generic_names(generics: &str) -> Vec<String> {
    let (mut parts, mut depth, mut cur) = (Vec::new(), 0i32, String::new());
    for c in generics.chars() {
        match c {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    parts.push(cur);
    parts
        .iter()
        .map(|p| p.trim().trim_start_matches("const ").trim())
        .filter(|p| !p.is_empty())
        .map(|p| p.split([':', '=']).next().unwrap_or(p).trim().to_string())
        .collect()
}

fn receiver(params: &str) -> bool {
    let mut p = params.trim_start();
    if let Some(rest) = p.strip_prefix('&') {
        p = rest.trim_start();
        if p.starts_with('\'') {
            p = p.split_once(' ').map_or("", |(_, r)| r.trim_start());
        }
    }
    p = p.strip_prefix("mut ").unwrap_or(p).trim_start();
    p.strip_prefix("self")
        .is_some_and(|r| !r.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
}

/// The trait declaration and the impl item of every member of one impl block
fn members(body: &str) -> Result<(String, String), ()> {
    let s = body.as_bytes();
    let (mut decls, mut items) = (String::new(), String::new());
    let mut i = 0;
    while i < s.len() {
        while i < s.len() && s[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= s.len() {
            break;
        }
        let mut attrs = String::new();
        let mut trait_attrs = String::new();
        loop {
            while i < s.len() && s[i].is_ascii_whitespace() {
                i += 1;
            }
            if body[i..].starts_with("///") {
                let end = body[i..].find('\n').map_or(s.len(), |k| i + k);
                attrs.push_str(&body[i..end]);
                attrs.push('\n');
                trait_attrs.push_str(&body[i..end]);
                trait_attrs.push('\n');
                i = end;
            } else if body[i..].starts_with("#[") {
                let mut depth = 0;
                let mut end = i;
                while end < s.len() {
                    match s[end] {
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                end += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    end += 1;
                }
                let attr = &body[i..end];
                attrs.push_str(attr);
                attrs.push('\n');
                if attr.starts_with("#[cfg") || attr.starts_with("#[allow") {
                    trait_attrs.push_str(attr);
                    trait_attrs.push('\n');
                }
                i = end;
            } else {
                break;
            }
        }
        if i >= s.len() {
            break;
        }
        let rest = strip_visibility(&body[i..]);
        let at = body.len() - rest.len();
        let end = item_end(s, at).ok_or(())?;
        if rest.starts_with("const ")
            && !rest.starts_with("const fn")
            && !rest.starts_with("const unsafe")
            && !rest.starts_with("const async")
        {
            if s[end] != b';' {
                return Err(());
            }
            let decl = &body[at..end];
            let ty = decl.split_once('=').map_or(decl, |(l, _)| l);
            decls.push_str(&format!("{trait_attrs}    {};\n", ty.trim()));
            items.push_str(&format!("{attrs}    {};\n", body[at..end].trim()));
            i = end + 1;
            continue;
        }
        if s[end] != b'{'
            || rest.starts_with("const ")
            || rest.starts_with("unsafe") && rest.contains("extern")
        {
            return Err(());
        }
        let close = close_of(s, end).ok_or(())?;
        let sig = body[at..end].trim();
        let params = sig.split_once('(').map_or("", |(_, p)| p.trim_start());
        let has_self = receiver(params);
        let bound = if has_self {
            String::new()
        } else if sig.contains(" where ") {
            ", Self: Sized".to_string()
        } else {
            " where Self: Sized".to_string()
        };
        decls.push_str(&format!("{trait_attrs}    {sig}{bound};\n"));
        items.push_str(&format!("{attrs}    {}\n", body[at..=close].trim()));
        i = close + 1;
    }
    Ok((decls, items))
}

/// `source` with every inherent impl of a type in `foreign` turned into a trait and an impl of it.
/// `Ok(None)` when there is nothing to turn, `Err` when an impl is of a shape this can't turn.
#[allow(clippy::result_unit_err)]
pub fn rewrite(
    source: &str,
    foreign: &BTreeSet<String>,
    local: &BTreeSet<String>,
) -> Result<Option<String>, ()> {
    rewrite_where(source, "Ext", |_, name| foreign.contains(name) && !local.contains(name))
}

/// What the hot-swap transform puts before the impl that holds the bodies of a trait impl
const BODIES: &str = "#[doc(hidden)] #[allow(dead_code, non_snake_case, clippy::all)] ";

/// The transform keeps the bodies of `impl Trait for Type` in an `impl Type` beside it, which Rust
/// takes only in the crate of `Type`. For a type this file does not declare they go to a trait.
pub fn rewrite_bodies(source: String) -> String {
    if !source.contains(BODIES) {
        return source;
    }
    let local: BTreeSet<String> = crate::split_nodes::defined_types(&source).into_iter().collect();
    let turned = rewrite_where(&source, "Body", |at, name| {
        source[..at].ends_with(BODIES) && !local.contains(name)
    });
    match turned {
        Ok(Some(text)) => text,
        _ => source,
    }
}

/// The hot-swap wrappers without the two things clippy would report in them: a written-out `-> ()`,
/// blanked so that columns stay where they were, and the long type of a boxed body
pub fn quiet_wrappers(source: String) -> String {
    source
        .replace(
            "-> () { if let Some(__p) = ::yawn::dynamic::entry_raw(",
            "      { if let Some(__p) = ::yawn::dynamic::entry_raw(",
        )
        .replace(")) { let __f: ", ")) { #[allow(clippy::type_complexity)] let __f: ")
}

/// [`rewrite`] for the impls `wanted` picks by where they start and the name of their type
fn rewrite_where(
    source: &str,
    kind: &str,
    wanted: impl Fn(usize, &str) -> bool,
) -> Result<Option<String>, ()> {
    let s = source.as_bytes();
    let mut out = String::new();
    let (mut depth, mut i, mut copied, mut count) = (0usize, 0usize, 0usize, 0usize);
    let mut parens = 0usize;
    while i < s.len() {
        let j = skip(s, i);
        if j != i {
            i = j;
            continue;
        }
        match s[i] {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            b'(' | b'[' => parens += 1,
            b')' | b']' => parens = parens.saturating_sub(1),
            b'i' if depth == 0
                && parens == 0
                && source[i..].starts_with("impl")
                && (i == 0 || !is_ident(s[i - 1]))
                && source[i + 4..].starts_with([' ', '<']) =>
            {
                let Some(open) = item_end(s, i) else { return Err(()) };
                if s[open] != b'{' {
                    i += 4;
                    continue;
                }
                let header = &source[i + 4..open];
                let mut head = header.trim_start();
                let mut generics = "";
                if head.starts_with('<') {
                    let base = open - header.len() + (header.len() - head.len());
                    let Some(end) = matching_angle(s, base) else { return Err(()) };
                    generics = &source[base + 1..end];
                    head = source[end + 1..open].trim_start();
                }
                if of_trait(head) {
                    let Some(close) = close_of(s, open) else { return Err(()) };
                    i = close + 1;
                    continue;
                }
                // a type written from tokens has spaces around its `::`
                let spaced = head.replace(" :: ", "::");
                let path: String =
                    spaced.chars().take_while(|c| is_ident(*c as u8) || *c == ':').collect();
                let name = path.rsplit("::").next().unwrap_or("").to_string();
                if !wanted(i, &name) {
                    let Some(close) = close_of(s, open) else { return Err(()) };
                    i = close + 1;
                    continue;
                }
                let (ty, bounds) = match head.find(" where ").or_else(|| head.find("\nwhere ")) {
                    Some(k) => (head[..k].trim(), head[k..].trim()),
                    None => (head.trim(), ""),
                };
                let close = close_of(s, open).ok_or(())?;
                let (decls, items) = members(&source[open + 1..close])?;
                count += 1;
                let tr = format!("__{name}{kind}{count}");
                let bounds = if bounds.is_empty() { String::new() } else { format!(" {bounds}") };
                let (params, args) = if generics.trim().is_empty() {
                    (String::new(), String::new())
                } else {
                    (format!("<{generics}>"), format!("<{}>", generic_names(generics).join(", ")))
                };
                out.push_str(&source[copied..i]);
                out.push_str(&format!(
                    "trait {tr}{params}{bounds} {{\n{decls}}}\nimpl{params} {tr}{args} for {ty}{bounds} {{\n{items}}}"
                ));
                copied = close + 1;
                i = close + 1;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    if count == 0 {
        return Ok(None);
    }
    out.push_str(&source[copied..]);
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn the_bodies_of_a_trait_impl_of_a_type_from_elsewhere_go_to_a_trait() {
        let src = format!(
            "impl T for Router {{ fn a(self) {{ <Router>::__b(self) }} }}\n{BODIES}impl axum :: Router {{ {BODIES}pub fn __b(self) {{}} }}\nstruct Own;\n{BODIES}impl Own {{ pub fn c() {{}} }}\nimpl Other {{ fn d() {{}} }}\n"
        );
        let out = rewrite_bodies(src);
        assert!(out.contains("trait __RouterBody1 {"), "{out}");
        assert!(out.contains("impl __RouterBody1 for axum :: Router {"), "{out}");
        assert!(out.contains("impl Own {") && out.contains("impl Other {"), "{out}");
    }

    #[test]
    fn wrappers_give_clippy_nothing_to_say() {
        let src = "fn a() -> () { if let Some(__p) = ::yawn::dynamic::entry_raw(\"a\")) { let __f: for<'__y> fn(&'__y u8) = x; } }\nfn b() -> () {}\n";
        let out = quiet_wrappers(src.to_string());
        assert!(out.starts_with("fn a()       { if let"), "{out}");
        assert!(out.contains("#[allow(clippy::type_complexity)] let __f"), "{out}");
        assert!(out.ends_with("fn b() -> () {}\n"), "{out}");
    }

    #[test]
    fn an_impl_of_a_foreign_type_becomes_a_trait() {
        let src = "use a::Profile;\n\nimpl Profile {\n    /// the font\n    pub fn font(&self) -> String { format!(\"{}\", self.f) }\n    fn make(n: u8) -> Self { Profile { f: n } }\n    const MAX: usize = 3;\n}\nfn other() {}\n";
        let out = rewrite(src, &set(&["Profile"]), &set(&[])).unwrap().unwrap();
        assert!(out.contains("trait __ProfileExt1 {"));
        assert!(out.contains("fn font(&self) -> String;"));
        assert!(out.contains("fn make(n: u8) -> Self where Self: Sized;"));
        assert!(out.contains("const MAX: usize;"));
        assert!(out.contains("impl __ProfileExt1 for Profile {"));
        assert!(out.contains("fn font(&self) -> String { format!(\"{}\", self.f) }"));
        assert!(out.ends_with("fn other() {}\n"));
    }

    #[test]
    fn local_types_and_trait_impls_stay() {
        let src = "impl Profile { fn a(&self) {} }\nimpl Default for Profile { fn default() -> Self { loop {} } }\n";
        assert_eq!(rewrite(src, &set(&["Profile"]), &set(&["Profile"])).unwrap(), None);
        assert_eq!(rewrite(src, &set(&[]), &set(&[])).unwrap(), None);
    }

    #[test]
    fn a_trait_impl_broken_over_lines_stays() {
        for src in [
            "impl MyTrait\nfor Router {\n    fn a(&self) {}\n}\n",
            "impl MyTrait for\n    Router\n{\n    fn a(&self) {}\n}\n",
            "impl<T> From<T>\n\tfor Router where T: Send {\n    fn from(_: T) -> Self { loop {} }\n}\n",
        ] {
            let foreign = set(&["MyTrait", "From", "Router"]);
            assert_eq!(rewrite(src, &foreign, &set(&[])).unwrap(), None, "{src}");
        }
    }

    #[test]
    fn an_impl_trait_in_a_signature_is_not_an_impl_block() {
        let src = "pub fn url(path: impl ::core::fmt::Display) -> String {\n    path.to_string()\n}\npub fn all(n: &[impl Clone]) -> impl Iterator<Item = u8> {\n    1..2\n}\nimpl Profile {\n    fn a(&self) {}\n}\n";
        let out = rewrite(src, &set(&["Profile"]), &set(&[])).unwrap().unwrap();
        assert!(out.starts_with("pub fn url(path: impl ::core::fmt::Display) -> String {"));
        assert!(out.contains("pub fn all(n: &[impl Clone]) -> impl Iterator<Item = u8> {"));
        assert!(out.contains("impl __ProfileExt1 for Profile {"));
        assert_eq!(
            rewrite(&src[..src.find("impl Profile").unwrap()], &set(&["Profile"]), &set(&[]))
                .unwrap(),
            None
        );
    }

    #[test]
    fn generic_impls_get_a_generic_trait() {
        let src = "impl<'a, T: Clone, const N: usize> Wrap<'a, T, N> where T: Send {\n    fn a(&self) -> T { loop {} }\n}";
        let out = rewrite(src, &set(&["Wrap"]), &set(&[])).unwrap().unwrap();
        assert!(out.contains("trait __WrapExt1<'a, T: Clone, const N: usize> where T: Send {"));
        assert!(out.contains("impl<'a, T: Clone, const N: usize> __WrapExt1<'a, T, N> for Wrap<'a, T, N> where T: Send {"));
    }
}
