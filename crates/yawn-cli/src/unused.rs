use crate::finalize::{Entry, resolve_reference};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

const SOURCES: &[&str] = &["rs", "rsx", "css", "js", "html"];

fn read_sources(dir: &Path, out: &mut String) {
    let Ok(read) = fs::read_dir(dir) else { return };
    for entry in read.flatten() {
        let path = entry.path();
        if path.is_dir() {
            read_sources(&path, out);
        } else if path.extension().and_then(|e| e.to_str()).is_some_and(|e| SOURCES.contains(&e))
            && let Ok(text) = fs::read_to_string(&path)
        {
            out.push_str(&text);
            out.push('\n');
        }
    }
}

fn is_delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(c, '"' | '\'' | '`' | '(' | ')' | '<' | '>' | '{' | '}' | '[' | ']')
        || matches!(c, ',' | ';' | '\\' | '|' | '?' | '#')
}

/// The `/assets/...` strings of `text`, each up to the first character that can't belong to a URL: a
/// URL put together at run time (`/assets/icons/{name}.png`) yields the part before its `{`
fn urls(text: &str) -> BTreeSet<&str> {
    let mut found = BTreeSet::new();
    let mut from = 0;
    while let Some(at) = text[from..].find("/assets/") {
        let start = from + at;
        let rest = &text[start..];
        let end = rest.find(is_delimiter).unwrap_or(rest.len());
        let token = &rest[..end];
        if token != "/assets/" {
            found.insert(token);
        }
        from = start + end.max(1);
    }
    found
}

fn css_references(css: &str, dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = css;
    while let Some(at) = rest.find("url(") {
        let after = &rest[at + 4..];
        let Some(end) = after.find(')') else { break };
        let value = after[..end].trim().trim_matches(['"', '\'']);
        if let Some(url) = resolve_reference(value, dir) {
            out.push(url.split(['?', '#']).next().unwrap_or(&url).to_string());
        }
        rest = &after[end + 1..];
    }
    let mut rest = css;
    while let Some(at) = rest.find("@import") {
        let after = rest[at + 7..].trim_start();
        if let Some(q) = after.chars().next().filter(|c| matches!(c, '"' | '\''))
            && let Some(end) = after[1..].find(q)
            && let Some(url) = resolve_reference(&after[1..1 + end], dir)
        {
            out.push(url);
        }
        rest = &rest[at + 7..];
    }
    out
}

/// The URLs of the assets that nothing refers to. `src/`, `Yawn.toml` and the stylesheets that are
/// themselves referred to count as referring; a file counts as referred to by its URL, by the part
/// of a URL before a `{`, or by an `asset("...")` call
pub fn find(root: &Path, entries: &[Entry]) -> Vec<String> {
    let mut text = fs::read_to_string(root.join("Yawn.toml")).unwrap_or_default();
    read_sources(&root.join("src"), &mut text);
    for lib in yawn_rsx::project::libraries(root) {
        read_sources(&lib.join("src"), &mut text);
        text.push_str(&fs::read_to_string(lib.join("Yawn.toml")).unwrap_or_default());
    }
    let named: BTreeSet<String> = yawn_rsx::assets::calls(&text)
        .into_iter()
        .filter_map(|c| yawn_rsx::assets::served_as(&c.path))
        .collect();
    let tokens = urls(&text);
    let mut referenced: BTreeSet<&str> = BTreeSet::new();
    let mut queue: Vec<&Entry> = Vec::new();
    for e in entries {
        if (named.contains(&e.url) || tokens.iter().any(|t| e.url.starts_with(t)))
            && referenced.insert(&e.url)
        {
            queue.push(e);
        }
    }
    let by_url: BTreeMap<&str, &Entry> = entries.iter().map(|e| (e.url.as_str(), e)).collect();
    while let Some(e) = queue.pop() {
        let ext = e.url.rsplit('.').next().unwrap_or_default();
        if !matches!(ext, "css" | "js" | "mjs" | "html" | "json" | "webmanifest") {
            continue;
        }
        let Ok(content) = fs::read_to_string(&e.source) else { continue };
        let dir = e.url.rsplit_once('/').map_or("", |(d, _)| d);
        let mut mentioned: Vec<String> = Vec::new();
        if ext == "css" {
            mentioned.extend(css_references(&content, dir));
        }
        for token in urls(&content) {
            mentioned.extend(by_url.keys().filter(|u| u.starts_with(token)).map(|u| u.to_string()));
        }
        for url in mentioned {
            if let Some(next) = by_url.get(url.as_str())
                && referenced.insert(&next.url)
            {
                queue.push(next);
            }
        }
    }
    let mut unused: Vec<String> = entries
        .iter()
        .filter(|e| !referenced.contains(e.url.as_str()))
        .map(|e| e.url.clone())
        .collect();
    unused.sort();
    unused
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn project(files: &[(&str, &str)]) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "yawn-unused-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        for (name, text) in files {
            let p = root.join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        root
    }

    fn entries(root: &Path, urls: &[&str]) -> Vec<Entry> {
        urls.iter()
            .map(|u| Entry { url: u.to_string(), source: root.join(u.trim_start_matches('/')) })
            .collect()
    }

    #[test]
    fn what_nothing_refers_to_is_found() {
        let root = project(&[
            ("src/main.rsx", "<img src=\"/assets/a.png\" /> {format!(\"/assets/icons/{n}.png\")}"),
            (
                "src/lib.rs",
                "const X: &str = \"/assets/themes/dark-{}.css\"; let _ = asset(\"logo.svg\");",
            ),
            ("Yawn.toml", "[app]\nstylesheets = [\"/assets/site.css\", \"/assets/sw.js\"]\n"),
            ("assets/site.css", "a{background:url(img/bg.png)} @import \"more.css\";"),
            ("assets/more.css", "b{background:url(/assets/img/deep.png)}"),
            ("assets/orphan.css", "c{background:url(/assets/img/only-orphan.png)}"),
            ("assets/sw.js", "cache(['/assets/icons/sw-icon.png'])"),
        ]);
        let all = entries(
            &root,
            &[
                "/assets/a.png",
                "/assets/b.png",
                "/assets/icons/x.png",
                "/assets/themes/dark-1.css",
                "/assets/themes/light-1.css",
                "/assets/logo.svg",
                "/assets/site.css",
                "/assets/more.css",
                "/assets/img/bg.png",
                "/assets/img/deep.png",
                "/assets/img/only-orphan.png",
                "/assets/orphan.css",
                "/assets/sw.js",
                "/assets/icons/sw-icon.png",
            ],
        );
        assert_eq!(
            find(&root, &all),
            [
                "/assets/b.png",
                "/assets/img/only-orphan.png",
                "/assets/orphan.css",
                "/assets/themes/light-1.css"
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_bare_assets_prefix_refers_to_nothing() {
        let root = project(&[("src/server.rs", "path.strip_prefix(\"/assets/\")")]);
        let all = entries(&root, &["/assets/a.png"]);
        assert_eq!(find(&root, &all), ["/assets/a.png"]);
        let _ = fs::remove_dir_all(&root);
    }
}
