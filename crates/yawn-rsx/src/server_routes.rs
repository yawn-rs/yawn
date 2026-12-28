//! Which routes have something only the server can decide: a value lifted out of a component, or
//! a `redirect`. The router asks the server before it shows such a route after a navigation.
//!
//! It errs on the side of asking. A component or function counts when its source names one that
//! counts, whatever file either is in, so a name used by two of them marks both.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// A component or a function of the sources, with the identifiers it is written with
struct Item {
    file: PathBuf,
    name: String,
    words: BTreeSet<String>,
}

fn walk(dir: &Path, extensions: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, extensions, out);
        } else if path.extension().and_then(|e| e.to_str()).is_some_and(|e| extensions.contains(&e))
        {
            out.push(path);
        }
    }
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|w| !w.is_empty())
}

/// The name declared by a line that starts a component or a function at the top of a file
fn declared(line: &str) -> Option<&str> {
    if line.starts_with([' ', '\t']) {
        return None;
    }
    let mut parts = words(line).skip_while(|w| matches!(*w, "pub" | "crate" | "super" | "async"));
    matches!(parts.next(), Some("component" | "fn")).then(|| parts.next()).flatten()
}

fn items(file: &Path, text: &str, out: &mut Vec<Item>) {
    let mut current: Option<Item> = None;
    for line in text.lines() {
        if let Some(name) = declared(line) {
            out.extend(current.take());
            current = Some(Item {
                file: file.to_path_buf(),
                name: name.to_string(),
                words: BTreeSet::new(),
            });
        }
        if let Some(item) = &mut current {
            item.words.extend(words(line).map(str::to_string));
        }
    }
    out.extend(current);
}

/// The components that generated code lifts a value out of: the `impl` each `lift_client` is in
fn lifting(generated: &str, out: &mut BTreeSet<String>) {
    for (at, _) in generated.match_indices("lift_client") {
        let before = &generated[..at];
        if let Some(start) = before.rfind("impl ")
            && let Some(owner) = words(&before[start + 5..]).next()
        {
            out.insert(owner.to_string());
        }
    }
}

/// `(file, component)` of everything under `roots` (the application and its libraries) that only
/// the server can decide, directly or through what it uses
pub fn find(roots: &[PathBuf]) -> BTreeSet<(PathBuf, String)> {
    let mut all = Vec::new();
    let mut names: BTreeSet<String> = ["redirect", "redirect_permanent"].map(str::to_string).into();
    for root in roots {
        let mut generated = Vec::new();
        walk(&root.join(".yawn/rsx"), &["rs"], &mut generated);
        for file in generated {
            if let Ok(text) = fs::read_to_string(file) {
                lifting(&text, &mut names);
            }
        }
        let mut sources = Vec::new();
        walk(&root.join("src"), &["rs", "rsx"], &mut sources);
        for file in sources {
            if let Ok(text) = fs::read_to_string(&file) {
                items(&file, &text, &mut all);
            }
        }
    }
    let mut found = BTreeSet::new();
    loop {
        let before = found.len();
        for item in &all {
            let key = (item.file.clone(), item.name.clone());
            if !found.contains(&key)
                && (names.contains(&item.name) || item.words.iter().any(|w| names.contains(w)))
            {
                names.insert(item.name.clone());
                found.insert(key);
            }
        }
        if found.len() == before {
            return found;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_component_counts_through_what_it_uses() {
        let root = std::env::temp_dir().join(format!("yawn-server-routes-{}", std::process::id()));
        fs::create_dir_all(root.join("src/routes")).unwrap();
        fs::create_dir_all(root.join(".yawn/rsx")).unwrap();
        let write = |name: &str, text: &str| fs::write(root.join(name), text).unwrap();
        write("src/guard.rs", "pub fn guard() {\n    redirect(\"/login\");\n}\n");
        write("src/card.rsx", "component Card() {\n    <view>\"c\"</view>\n}\n");
        write("src/price.rsx", "component Price() {\n    <view>\"p\"</view>\n}\n");
        write("src/routes/a.rsx", "component A() {\n    guard();\n    <view>\"a\"</view>\n}\n");
        write("src/routes/b.rsx", "component B() {\n    <view><Price /></view>\n}\n");
        write("src/routes/c.rsx", "component C() {\n    <view><Card /></view>\n}\n");
        write(
            ".yawn/rsx/price.rs",
            "impl Price { fn __yawn_body() { ::yawn :: taint :: lift_client() } }",
        );
        let found = find(std::slice::from_ref(&root));
        let _ = fs::remove_dir_all(&root);
        let has = |name: &str| found.iter().any(|(_, n)| n == name);
        assert!(has("A") && has("B") && has("Price") && has("guard"));
        assert!(!has("C") && !has("Card"));
    }
}
