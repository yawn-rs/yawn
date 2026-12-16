//! `asset("icons/logo.webp")`: the files of the assets directory a project's sources name. A call
//! whose file is missing is an error of `yawn rsx`, `yawn dev` and `yawn build`, and the language
//! server completes the path.

use crate::diag::Diagnostic;
use crate::project::FileDiagnostic;
use std::collections::BTreeMap;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// The assets directory: `[dev] assets` of `Yawn.toml`, `assets` by default
pub fn dir(root: &Path) -> PathBuf {
    let name = fs::read_to_string(root.join("Yawn.toml"))
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("dev")?.get("assets")?.as_str().map(str::to_string))
        .unwrap_or_else(|| "assets".to_string());
    root.join(name)
}

/// The URL a source file of the assets directory is served at: a `.scss` file is served as the
/// `.css` it compiles to, and a partial (`_vars.scss`) isn't served at all
pub fn served_as(relative: &str) -> Option<String> {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    if let Some(stem) = relative.strip_suffix(".scss") {
        if name.starts_with('_') {
            return None;
        }
        return Some(format!("/assets/{stem}.css"));
    }
    Some(format!("/assets/{relative}"))
}

fn collect(dir: &Path, prefix: &str, out: &mut Vec<String>) {
    let Ok(read) = fs::read_dir(dir) else { return };
    for entry in read.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        if name.starts_with('.') {
            continue;
        }
        let relative = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        let path = entry.path();
        if path.is_dir() {
            collect(&path, &relative, out);
        } else if path.is_file() {
            out.push(relative);
        }
    }
}

/// Every file of the assets directory, as the path `asset(...)` takes, sorted
pub fn files(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    collect(&dir(root), "", &mut out);
    out.sort();
    out
}

/// The files `asset(...)` may name: all but the partials of Sass
pub fn nameable(root: &Path) -> Vec<String> {
    files(root)
        .into_iter()
        .filter(|f| {
            let name = f.rsplit('/').next().unwrap_or(f);
            !(f.ends_with(".scss") && name.starts_with('_'))
        })
        .collect()
}

/// A fingerprint of which files the assets directory holds
pub fn signature(root: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    files(root).hash(&mut h);
    h.finish()
}

/// An `asset("...")` call with a literal path
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub path: String,
    /// Where the path is in the source, without the quotes
    pub span: Range<usize>,
}

/// The calls of `asset("...")` in `text`; a call of a method (`.asset(`), one in a comment and one
/// whose argument isn't a plain literal are left out
pub fn calls(text: &str) -> Vec<Call> {
    let mut out = Vec::new();
    for (at, _) in text.match_indices("asset(") {
        let prev = text[..at].chars().next_back();
        if prev.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.') {
            continue;
        }
        let line_start = text[..at].rfind('\n').map_or(0, |n| n + 1);
        let before = &text[line_start..at];
        if before.match_indices("//").any(|(i, _)| !before[..i].ends_with(':')) {
            continue;
        }
        let rest = &text[at + "asset(".len()..];
        let skipped = rest.len() - rest.trim_start().len();
        let Some(literal) = rest[skipped..].strip_prefix('"') else { continue };
        let Some(end) = literal.find('"') else { continue };
        let path = &literal[..end];
        if path.contains(['\\', '\n']) {
            continue;
        }
        let start = at + "asset(".len() + skipped + 1;
        out.push(Call { path: path.to_string(), span: start..start + end });
    }
    out
}

fn read_sources(dir: &Path, base: &Path, out: &mut Vec<(String, String)>) {
    let Ok(read) = fs::read_dir(dir) else { return };
    let mut paths: Vec<PathBuf> = read.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            read_sources(&path, base, out);
        } else if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e == "rs" || e == "rsx")
            && let Ok(text) = fs::read_to_string(&path)
        {
            let shown =
                path.strip_prefix(base).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            out.push((shown, text));
        }
    }
}

fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            let next = (row[j + 1] + 1).min(row[j] + 1).min(prev + cost);
            prev = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

fn closest<'a>(wanted: &str, names: &'a [String]) -> Option<&'a str> {
    names
        .iter()
        .map(|n| (distance(wanted, n), n.as_str()))
        .filter(|(d, _)| *d <= (wanted.len() / 3).max(2))
        .min()
        .map(|(_, n)| n)
}

/// The problems with the assets the sources of the project name: a file that is missing, a Sass
/// partial, a path that is a URL, two files served at one URL
pub fn check(root: &Path) -> Vec<FileDiagnostic> {
    let mut out = Vec::new();
    let all = files(root);
    let shown = dir(root).file_name().and_then(|n| n.to_str()).unwrap_or("assets").to_string();
    let mut served: BTreeMap<String, String> = BTreeMap::new();
    for f in &all {
        if let Some(url) = served_as(f)
            && let Some(other) = served.insert(url.clone(), f.clone())
        {
            out.push(FileDiagnostic {
                path: format!("{shown}/{f}"),
                source: String::new(),
                diagnostic: Diagnostic::new(
                    format!("`{other}` and `{f}` are both served at `{url}`"),
                    0..0,
                ),
            });
        }
    }
    let nameable = nameable(root);
    let mut sources = Vec::new();
    read_sources(&root.join("src"), root, &mut sources);
    for lib in crate::project::libraries(root) {
        read_sources(&lib.join("src"), root, &mut sources);
    }
    for (path, text) in sources {
        for call in calls(&text) {
            let mut hint = call.path.as_str();
            let message = if call.path.starts_with('/') || call.path.contains("://") {
                hint = hint.trim_start_matches("/assets/").trim_start_matches('/');
                "`asset` takes a path below the assets directory, not a URL".to_string()
            } else if all.contains(&call.path) && !nameable.contains(&call.path) {
                format!("`{}` is a Sass partial and has no URL of its own", call.path)
            } else if !all.contains(&call.path) {
                format!("no file `{}` in {shown}/", call.path)
            } else {
                continue;
            };
            let mut d = Diagnostic::new(message, call.span.clone()).label("not found");
            if let Some(near) = closest(hint, &nameable) {
                d = d.help(format!("did you mean `{near}`?"));
            }
            out.push(FileDiagnostic { path: path.clone(), source: text.clone(), diagnostic: d });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(files: &[(&str, &str)]) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "yawn-assets-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        for (name, text) in files {
            let p = root.join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        root
    }

    #[test]
    fn finds_the_calls_with_a_literal_path() {
        let text = "let a = asset(\"icons/a.png\");\nx.asset(\"no\"); // asset(\"c.png\")\nlet b = yawn::assets::asset( \"b.css\" );\nlet d = asset(name); let e = my_asset(\"z\");";
        let found: Vec<String> = calls(text).into_iter().map(|c| c.path).collect();
        assert_eq!(found, ["icons/a.png", "b.css"]);
        let call = &calls(text)[0];
        assert_eq!(&text[call.span.clone()], "icons/a.png");
    }

    #[test]
    fn a_missing_file_is_an_error_with_a_suggestion() {
        let root = project(&[
            ("assets/icons/logo.webp", "x"),
            ("assets/main.scss", "a{}"),
            ("assets/_vars.scss", "$c: red;"),
            (
                "src/page.rsx",
                "<img src={asset(\"icons/logo.web\")} />\n<link href={asset(\"main.scss\")} />\n{asset(\"_vars.scss\")}{asset(\"/assets/main.css\")}",
            ),
        ]);
        let found = check(&root);
        let messages: Vec<&String> = found.iter().map(|d| &d.diagnostic.message).collect();
        assert_eq!(found.len(), 3, "{messages:?}");
        assert_eq!(found[0].path, "src/page.rsx");
        assert!(found[0].diagnostic.message.contains("no file `icons/logo.web`"));
        assert_eq!(found[0].diagnostic.help.as_deref(), Some("did you mean `icons/logo.webp`?"));
        assert!(found[1].diagnostic.message.contains("Sass partial"));
        assert!(found[2].diagnostic.message.contains("not a URL"));
        assert_eq!(found[2].diagnostic.help.as_deref(), Some("did you mean `main.scss`?"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn two_files_with_one_url_are_an_error() {
        let root = project(&[("assets/x.scss", "a{}"), ("assets/x.css", "a{}")]);
        let found = check(&root);
        assert_eq!(found.len(), 1);
        assert!(found[0].diagnostic.message.contains("both served at `/assets/x.css`"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_directory_follows_the_config_and_partials_are_not_nameable() {
        let root = project(&[
            ("Yawn.toml", "[dev]\nassets = \"public_assets\"\n"),
            ("public_assets/a.png", "x"),
            ("public_assets/_p.scss", "x"),
            ("src/a.rs", "const A: Asset = asset(\"a.png\");"),
        ]);
        assert_eq!(files(&root), ["_p.scss", "a.png"]);
        assert_eq!(nameable(&root), ["a.png"]);
        assert!(check(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_scss_file_is_served_as_its_css() {
        assert_eq!(served_as("css/theme.scss").as_deref(), Some("/assets/css/theme.css"));
        assert_eq!(served_as("css/_vars.scss"), None);
        assert_eq!(served_as("a.png").as_deref(), Some("/assets/a.png"));
    }
}
