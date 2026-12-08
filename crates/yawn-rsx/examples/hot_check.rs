use std::path::{Path, PathBuf};

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let n = e.file_name().to_string_lossy().into_owned();
        if p.is_dir() {
            if !matches!(n.as_str(), "target" | ".git" | ".yawn" | "node_modules") {
                walk(&p, out);
            }
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// `cargo run -p yawn-rsx --example hot_check -- <workspace>`: transforms every source of every
/// member as `yawn hot` does and reports the files whose result no longer parses
fn main() {
    let root = std::env::args().nth(1).expect("a workspace directory");
    yawn_rsx::hotfn::set_runtime("::huss_runtime");
    yawn_rsx::hotfn::EVERYWHERE.store(true, std::sync::atomic::Ordering::Relaxed);
    yawn_rsx::hotfn::GENERICS.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut files = Vec::new();
    for e in std::fs::read_dir(&root).unwrap().flatten() {
        walk(&e.path().join("src"), &mut files);
    }
    let (mut ok, mut bad, mut none, mut generic) = (0, 0, 0, 0);
    for f in &files {
        let text = std::fs::read_to_string(f).unwrap_or_default();
        let unit = f.file_name().unwrap().to_string_lossy().into_owned();
        yawn_rsx::hotfn::set_tag(&f.display().to_string());
        match yawn_rsx::hotfn::transform(&text, f.parent().unwrap(), &unit) {
            None => none += 1,
            Some(o) if syn::parse_file(&o).is_err() && syn::parse_file(&text).is_ok() => {
                bad += 1;
                println!("BAD {}", f.display());
            }
            Some(o) => {
                ok += 1;
                generic += o.matches("::hot").count() + o.matches("::fwd").count();
            }
        }
    }
    println!("files {} ok {ok} generic wrappers {generic} untouched {none} bad {bad}", files.len());
}
