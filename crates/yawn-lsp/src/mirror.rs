use crate::position::Text;
use lsp_types::{Position, Range};
use std::path::{Path, PathBuf};

/// The file of `src/` that a file of the dev mirror (`.yawn/rsx/_src/`) was made from
pub fn source_of(path: &Path) -> Option<PathBuf> {
    let dir = path.ancestors().find(|a| a.ends_with(".yawn/rsx/_src"))?;
    let rel = path.strip_prefix(dir).ok()?;
    let root = dir.parent()?.parent()?.parent()?;
    Some(root.join("src").join(rel))
}

fn norm(line: &str) -> String {
    line.replace("__yawn_body_", "").chars().filter(|c| !c.is_whitespace()).collect()
}

fn lines(text: &Text) -> usize {
    text.s.lines().count()
}

/// The line of `src` that line `line` of its mirror was made from. The mirror wraps a function
/// in an entry that can be swapped and moves lines, so the nearest line whose text the mirror line
/// holds is taken.
pub fn source_line(mirror: &Text, src: &Text, line: usize) -> usize {
    let m = norm(mirror.line(line));
    let n = lines(src);
    for d in 0..=n.max(line) {
        for j in [line.checked_sub(d), Some(line + d)].into_iter().flatten() {
            if j >= n {
                continue;
            }
            let s = norm(src.line(j));
            if !s.is_empty() && (s == m || (s.len() >= 6 && m.contains(&s))) {
                return j;
            }
        }
    }
    line.min(n.saturating_sub(1))
}

fn word_at(text: &Text, at: usize) -> &str {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let at = at.min(text.s.len());
    let start = text.s[..at]
        .rfind(|c: char| !is_word(c))
        .map_or(0, |i| i + text.s[i..].chars().next().map_or(1, char::len_utf8));
    let rest = &text.s[start..];
    let len = rest.find(|c: char| !is_word(c)).unwrap_or(rest.len());
    &rest[..len]
}

fn declares(line: &str, word: &str) -> bool {
    ["fn", "struct", "enum", "trait", "type", "const", "static", "mod", "union"].iter().any(|kw| {
        line.match_indices(&format!("{kw} {word}")).any(|(at, m)| {
            let before = line[..at].chars().next_back();
            let after = line[at + m.len()..].chars().next();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
    })
}

/// The line of `src` nearest to `near` that declares `word`
fn declaration(src: &Text, word: &str, near: usize) -> Option<usize> {
    let n = lines(src);
    (0..=n).find_map(|d| {
        [near.checked_sub(d), Some(near + d)]
            .into_iter()
            .flatten()
            .find(|&j| j < n && declares(src.line(j), word))
    })
}

/// Where in `src` a range of its mirror lies: the line the mirror line was made from, and the
/// name at the range found on it
pub fn range_in_source(mirror: &Text, src: &Text, range: Range) -> Range {
    let a = mirror.offset(range.start);
    let b = mirror.offset(range.end).max(a);
    let word = if mirror.position(b).line == range.start.line && b > a {
        &mirror.s[a..b]
    } else {
        word_at(mirror, a)
    };
    let mut j = source_line(mirror, src, range.start.line as usize);
    let name = word.trim_start_matches("__yawn_body_");
    let is_decl = !word.is_empty() && declares(mirror.line(range.start.line as usize), word);
    let mismatch = if is_decl { !declares(src.line(j), name) } else { !src.line(j).contains(name) };
    if !name.is_empty()
        && mismatch
        && let Some(d) = declaration(src, name, j)
    {
        j = d;
    }
    let text = src.line(j);
    let word = if word.starts_with("__yawn_body_") { name } else { word };
    let found = (!word.is_empty()).then(|| text.find(word)).flatten();
    let byte = found.unwrap_or(text.len() - text.trim_start().len());
    let col: u32 = text[..byte].chars().map(|c| c.len_utf16() as u32).sum();
    let width = if found.is_some() { word.encode_utf16().count() as u32 } else { 1 };
    Range::new(Position::new(j as u32, col), Position::new(j as u32, col + width))
}

/// `file:///a/b.rs#L12,5` as the address and the zero-based line and column
pub fn split_fragment(url: &str) -> (&str, Option<(u32, u32)>) {
    let Some((base, frag)) = url.split_once('#') else { return (url, None) };
    let Some(rest) = frag.strip_prefix('L') else { return (base, None) };
    let mut parts = rest.split([',', 'C']);
    let line = parts.next().and_then(|l| l.parse::<u32>().ok());
    let col = parts.next().and_then(|c| c.parse::<u32>().ok()).unwrap_or(1);
    (base, line.map(|l| (l.saturating_sub(1), col.saturating_sub(1))))
}

pub fn with_fragment(base: &str, at: Position) -> String {
    format!("{base}#L{},{}", at.line + 1, at.character + 1)
}

/// Replaces internal split-crate names (`yawn_split_<pkg>_layer0::egg`) and `yawn_app` in
/// hover markdown with the user's package name (`<pkg>::egg`).
pub fn clean_crate_names(md: &str, pkg: Option<&str>) -> String {
    let pkg_ident = pkg.map(|p| p.replace('-', "_"));
    let mut out = String::with_capacity(md.len());
    let mut rest = md;
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    while !rest.is_empty() {
        let next_split = rest.find("yawn_split_");
        let next_app = pkg_ident.as_ref().and_then(|_| rest.find("yawn_app"));
        let at = match (next_split, next_app) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => {
                out.push_str(rest);
                break;
            }
        };
        out.push_str(&rest[..at]);
        let before_word = out.chars().next_back().is_some_and(is_word);
        let tail = &rest[at..];
        let len = tail.find(|c: char| !is_word(c)).unwrap_or(tail.len());
        let ident = &tail[..len];
        rest = &tail[len..];
        if before_word {
            out.push_str(ident);
            continue;
        }
        if ident == "yawn_app"
            && let Some(p) = &pkg_ident
        {
            out.push_str(p);
            continue;
        }
        if let Some(after) = ident.strip_prefix("yawn_split_")
            && let Some((found_pkg, dir)) = split_pkg_dir(after, pkg_ident.as_deref())
        {
            out.push_str(found_pkg);
            if dir.starts_with("routes_")
                && let Some(after_route) = rest.strip_prefix("::route::")
            {
                out.push_str("::routes::");
                rest = after_route;
            }
            continue;
        }
        out.push_str(ident);
    }
    out
}

fn split_pkg_dir<'a>(after: &'a str, pkg: Option<&str>) -> Option<(&'a str, &'a str)> {
    if let Some(p) = pkg
        && let Some(dir) = after.strip_prefix(p).and_then(|r| r.strip_prefix('_'))
        && !dir.is_empty()
    {
        return Some((&after[..p.len()], dir));
    }
    for marker in ["_layer", "_routes_", "_group", "_g"] {
        if let Some(i) = after.find(marker)
            && i > 0
        {
            let dir = &after[i + 1..];
            if marker != "_g" || dir[1..].chars().next().is_some_and(|c| c.is_ascii_digit()) {
                return Some((&after[..i], dir));
            }
        }
    }
    None
}

/// Replaces each `file://` address of a markdown text by what `f` answers for it
pub fn rewrite_links(md: &str, f: &mut dyn FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(md.len());
    let mut rest = md;
    while let Some(i) = rest.find("file://") {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let len = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\'' | '`'))
            .unwrap_or(tail.len());
        let url = &tail[..len];
        match f(url) {
            Some(new) => out.push_str(&new),
            None => out.push_str(url),
        }
        rest = &tail[len..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mirror_file_is_the_file_of_src() {
        assert_eq!(
            source_of(Path::new("/p/app/.yawn/rsx/_src/api/user.rs")),
            Some(PathBuf::from("/p/app/src/api/user.rs"))
        );
        assert_eq!(source_of(Path::new("/p/app/.yawn/rsx/routes/mod.rs")), None);
        assert_eq!(source_of(Path::new("/p/app/src/egg.rs")), None);
    }

    #[test]
    fn a_wrapped_function_is_found_at_its_line_in_the_source() {
        let src = Text::new("use a::b;\n\npub fn hello(n: u32) -> u32 {\n    n\n}\n".into());
        let mirror = Text::new(
            "use a::b;\nconst X: u8 = 1;\n\n#[export_name = \"x\"] pub fn hello(__a0: u32) -> u32 { if let Some(p) = e() { return p(__a0); } __yawn_body_hello(__a0) } pub fn __yawn_body_hello(n: u32) -> u32 {\n    n\n}\n".into(),
        );
        let at = mirror.offset(Position::new(3, 0)) + mirror.line(3).find("hello").unwrap();
        let p = mirror.position(at);
        let r =
            range_in_source(&mirror, &src, Range::new(p, Position::new(p.line, p.character + 5)));
        assert_eq!(r.start, Position::new(2, 7));
        assert_eq!(r.end, Position::new(2, 12));
    }

    #[test]
    fn a_line_with_several_items_is_found_by_the_name() {
        let src = Text::new(
            "fn a() {\n    x();\n}\n\n/// docs\npub fn year() -> i32 {\n    1\n}\n".into(),
        );
        let mirror = Text::new(
            "fn a() {\n    x();\n} #[cfg(not(target_arch = \"wasm32\"))] # [doc = \" docs\"] pub fn year() -> i32 { 1 }\n".into(),
        );
        let at = mirror.offset(Position::new(2, 0)) + mirror.line(2).find("year").unwrap();
        let p = mirror.position(at);
        let r =
            range_in_source(&mirror, &src, Range::new(p, Position::new(p.line, p.character + 4)));
        assert_eq!(r.start, Position::new(5, 7));
    }

    #[test]
    fn links_are_split_and_rewritten() {
        assert_eq!(split_fragment("file:///a/b.rs#L12,5"), ("file:///a/b.rs", Some((11, 4))));
        assert_eq!(split_fragment("file:///a/b.rs#L7"), ("file:///a/b.rs", Some((6, 0))));
        assert_eq!(split_fragment("file:///a/b.rs"), ("file:///a/b.rs", None));
        assert_eq!(with_fragment("file:///a/b.rs", Position::new(2, 7)), "file:///a/b.rs#L3,8");
        let md = "go to [`hello`](file:///a/.yawn/rsx/_src/egg.rs#L4,8) or https://x.y and (file:///z.rs)";
        let out = rewrite_links(md, &mut |u| {
            u.contains("_src").then(|| "file:///a/src/egg.rs#L3,8".into())
        });
        assert_eq!(
            out,
            "go to [`hello`](file:///a/src/egg.rs#L3,8) or https://x.y and (file:///z.rs)"
        );
    }

    #[test]
    fn cleans_split_crate_names_in_hover() {
        assert_eq!(
            clean_crate_names("```rust\nyawn_split_dashboard_layer0::egg\n```", Some("dashboard")),
            "```rust\ndashboard::egg\n```"
        );
        assert_eq!(
            clean_crate_names("yawn_split_dashboard_layer0\n\npub mod egg", None),
            "dashboard\n\npub mod egg"
        );
        assert_eq!(
            clean_crate_names(
                "yawn_split_dashboard_routes_addons::route::addons",
                Some("dashboard")
            ),
            "dashboard::routes::addons"
        );
        assert_eq!(clean_crate_names("yawn_app::App", Some("my-app")), "my_app::App");
    }
}
