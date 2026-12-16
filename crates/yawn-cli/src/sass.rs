use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub struct Failure {
    pub file: String,
    pub message: String,
}

pub struct Outcome {
    pub changed: Vec<String>,
    pub failures: Vec<Failure>,
}

fn collect(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) {
    let Ok(read) = fs::read_dir(dir) else { return };
    for entry in read.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        if name.starts_with('.') {
            continue;
        }
        let relative = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
        let path = entry.path();
        if path.is_dir() {
            collect(&path, &relative, out);
        } else if name.ends_with(".scss") && !name.starts_with('_') {
            out.push((relative, path));
        }
    }
}

pub fn entries(assets: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    collect(assets, "", &mut out);
    out.sort();
    out
}

fn stale_outputs(dir: &Path, prefix: &str, keep: &BTreeSet<String>, out: &mut Vec<PathBuf>) {
    let Ok(read) = fs::read_dir(dir) else { return };
    for entry in read.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        let relative = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        let path = entry.path();
        if path.is_dir() {
            stale_outputs(&path, &relative, keep, out);
        } else if !keep.contains(&relative) {
            out.push(path);
        }
    }
}

/// Compiles every `.scss` entry of `assets` to `<out>/<same path>.css`; an entry that fails keeps its
/// previous output, and what no entry produces any more is removed
pub fn compile(assets: &Path, out: &Path, compressed: bool) -> Outcome {
    let style =
        if compressed { grass::OutputStyle::Compressed } else { grass::OutputStyle::Expanded };
    let options = grass::Options::default().style(style).load_path(assets);
    let mut changed = Vec::new();
    let mut failures = Vec::new();
    let mut keep = BTreeSet::new();
    for (relative, path) in entries(assets) {
        let target = format!("{}.css", relative.strip_suffix(".scss").unwrap_or(&relative));
        keep.insert(target.clone());
        match grass::from_path(&path, &options) {
            Ok(css) => {
                let dest = out.join(&target);
                if fs::read_to_string(&dest).is_ok_and(|old| old == css) {
                    continue;
                }
                let written = dest
                    .parent()
                    .map_or(Ok(()), fs::create_dir_all)
                    .and_then(|()| fs::write(&dest, &css));
                match written {
                    Ok(()) => changed.push(format!("/assets/{target}")),
                    Err(e) => failures.push(Failure {
                        file: format!("assets/{relative}"),
                        message: format!("cannot write {}: {e}", dest.display()),
                    }),
                }
            }
            Err(e) => failures
                .push(Failure { file: format!("assets/{relative}"), message: e.to_string() }),
        }
    }
    let mut stale = Vec::new();
    stale_outputs(out, "", &keep, &mut stale);
    for path in stale {
        let _ = fs::remove_file(path);
    }
    Outcome { changed, failures }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[(&str, &str)]) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "yawn-sass-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        for (name, text) in files {
            let p = root.join("assets").join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        root
    }

    #[test]
    fn compiles_entries_and_resolves_partials() {
        let root = tree(&[
            ("_vars.scss", "$c: red;"),
            ("main.scss", "@use 'vars'; a { color: vars.$c; b { color: blue } }"),
            ("css/theme.scss", "@use 'vars'; p { color: vars.$c }"),
        ]);
        let out = root.join("out");
        let r = compile(&root.join("assets"), &out, false);
        assert!(r.failures.is_empty(), "{}", r.failures[0].message);
        assert_eq!(r.changed, ["/assets/css/theme.css", "/assets/main.css"]);
        let main = fs::read_to_string(out.join("main.css")).unwrap();
        assert!(main.contains("a b"), "{main}");
        assert!(!out.join("_vars.css").exists());
        let again = compile(&root.join("assets"), &out, false);
        assert!(again.changed.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_broken_entry_keeps_its_output_and_a_removed_one_goes() {
        let root = tree(&[("a.scss", "a { color: red }"), ("b.scss", "b { color: red }")]);
        let out = root.join("out");
        compile(&root.join("assets"), &out, false);
        fs::write(root.join("assets/a.scss"), "a { color: ").unwrap();
        fs::remove_file(root.join("assets/b.scss")).unwrap();
        let r = compile(&root.join("assets"), &out, false);
        assert_eq!(r.failures.len(), 1);
        assert_eq!(r.failures[0].file, "assets/a.scss");
        assert!(out.join("a.css").is_file());
        assert!(!out.join("b.css").exists());
        let _ = fs::remove_dir_all(&root);
    }
}
