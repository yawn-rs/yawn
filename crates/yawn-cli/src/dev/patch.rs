//! A body-only edit of a server file without the compiler going over the whole crate: the changed
//! functions are built as a small library that sees the crate as it was built, as one of its
//! dependencies, and the server loads it in place of the old bodies.

use super::cargo::{KillGroup, Parsed};
use super::dynamic::{Leaf, SideError};
use super::replay::{self, Recorded};
use std::path::{Path, PathBuf};

fn fallback(why: impl Into<String>) -> SideError {
    SideError::Fallback(why.into())
}

/// Where a file is in the crate: the modules it is inside, from the crate's root file
fn module_of(lib_rs: &str, file: &Path) -> Option<Vec<String>> {
    let mut stack: Vec<String> = Vec::new();
    let mut pending: Option<PathBuf> = None;
    let mut best: Option<(usize, Vec<String>)> = None;
    for line in lib_rs.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("#[path = \"")
            && let Some(end) = rest.find('"')
        {
            pending = Some(PathBuf::from(&rest[..end]));
            continue;
        }
        let decl = line.strip_prefix("pub mod ").or_else(|| line.strip_prefix("mod "));
        if let Some(decl) = decl {
            if let Some(name) = decl.strip_suffix(';') {
                if let Some(path) = pending.take() {
                    let mut at = stack.clone();
                    at.push(name.trim().to_string());
                    let is_mod_rs = path.file_name().is_some_and(|n| n == "mod.rs");
                    let dir = if is_mod_rs {
                        path.parent()?.to_path_buf()
                    } else {
                        path.with_extension("")
                    };
                    if path == file {
                        return Some(at);
                    }
                    if let Ok(rel) = file.strip_prefix(&dir) {
                        let mut full = at.clone();
                        let parts: Vec<_> = rel
                            .with_extension("")
                            .iter()
                            .map(|c| c.to_string_lossy().into_owned())
                            .collect();
                        full.extend(parts.into_iter().filter(|p| p != "mod"));
                        if best.as_ref().is_none_or(|(n, _)| dir.components().count() > *n) {
                            best = Some((dir.components().count(), full));
                        }
                    }
                }
            } else if let Some(name) = decl.strip_suffix('{') {
                stack.push(name.trim().to_string());
            }
            continue;
        }
        if line == "}" {
            stack.pop();
        }
    }
    best.map(|(_, m)| m)
}

/// The rustc command for a library of replaced bodies: the crate's own, as cargo ran it, with the
/// crate itself as an extern crate named `host`
#[derive(Clone, Copy)]
struct Mode<'a> {
    wasm: bool,
    overlay: Option<&'a super::overlay::Overlay>,
}

fn argv(
    rec: &Recorded,
    source: &Path,
    out: &Path,
    incr: &Path,
    krate: &str,
    name: &str,
    mode: Mode,
) -> Option<Vec<String>> {
    let Mode { wasm, overlay } = mode;
    let mut extra = None;
    let mut crate_name = None;
    let mut dir = None;
    let mut i = 0;
    while i < rec.argv.len() {
        let a = rec.argv[i].as_str();
        let next = rec.argv.get(i + 1).map(String::as_str).unwrap_or("");
        if a == "--crate-name" {
            crate_name = Some(next.to_string());
        }
        if a == "--out-dir" {
            dir = Some(next.to_string());
        }
        if a == "-C"
            && let Some(e) = next.strip_prefix("extra-filename=")
        {
            extra = Some(e.to_string());
        }
        i += 1;
    }
    let (crate_name, dir, extra) = (crate_name?, dir?, extra?);
    if crate_name != krate {
        return None;
    }
    let ov_sigs = overlay.map(|o| o.sigs()).unwrap_or_default();
    let rmeta = if let Some(ov) = overlay
        && ov_sigs.contains(&crate_name)
    {
        ov.dir().join(format!("lib{crate_name}{extra}ov.rmeta"))
    } else {
        Path::new(&dir).join(format!("lib{crate_name}{extra}.rmeta"))
    };
    if !rmeta.is_file() {
        return None;
    }
    let mut v = Vec::new();
    let mut i = 0;
    while i < rec.argv.len() {
        let a = rec.argv[i].as_str();
        let next = rec.argv.get(i + 1).map(String::as_str).unwrap_or("");
        let skip2 = a == "--crate-name"
            || a == "--crate-type"
            || a == "--out-dir"
            || a == "--emit"
            || (a == "-C"
                && (next.starts_with("metadata=")
                    || next.starts_with("extra-filename=")
                    || next.starts_with("incremental=")));
        if skip2 {
            i += 2;
            continue;
        }
        if a == "--extern"
            && let Some(ov) = overlay
            && let Some((dep, path)) = next.split_once('=')
            && ov_sigs.contains(dep)
        {
            let stem = Path::new(path)
                .file_stem()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default();
            let file = ov.dir().join(format!("{stem}ov.rmeta"));
            if file.is_file() {
                v.push("--extern".into());
                v.push(format!("{dep}={}", file.display()));
                i += 2;
                continue;
            }
        }
        if a.starts_with("--emit=")
            || a.starts_with("-Cincremental=")
            || (a.ends_with(".rs") && !a.starts_with('-'))
        {
            i += 1;
            continue;
        }
        v.push(rec.argv[i].clone());
        i += 1;
    }
    v.extend([
        "--crate-name".into(),
        name.to_string(),
        source.to_string_lossy().into_owned(),
        "--crate-type".into(),
        "lib".into(),
        "--emit=link".into(),
        "--out-dir".into(),
        out.to_string_lossy().into_owned(),
        "--extern".into(),
        format!("{krate}={}", rmeta.display()),
        "-C".into(),
        format!("metadata=patch{name}"),
        "-C".into(),
        format!("incremental={}", incr.display()),
    ]);
    if let Some(ov) = overlay {
        v.extend(["-L".into(), format!("dependency={}", ov.dir().display())]);
    }
    if wasm {
        v.extend(["-C".into(), "relocation-model=pic".into()]);
    }
    // the app's profile may optimise; a patch is thrown away with the next edit
    v.extend([
        "-C".into(),
        "opt-level=0".into(),
        "-C".into(),
        "debuginfo=0".into(),
        "-C".into(),
        "debug-assertions=off".into(),
    ]);
    if huss_core::native::nightly() {
        v.extend(["-Z".into(), "share-generics=n".into()]);
    }
    Some(v)
}

#[derive(Default)]
struct Node {
    text: String,
    children: std::collections::BTreeMap<String, Node>,
}

impl Node {
    fn render(&self, host: &str, out: &mut String) {
        out.push_str(&self.text);
        for (name, child) in &self.children {
            let path = format!("{host}::{name}");
            out.push_str(&format!("pub mod {name} {{\npub use {path}::*;\n"));
            child.render(&path, out);
            out.push_str("}\n");
        }
    }
}

/// The source of the library of the changed files: each one's replaced bodies, inside the modules
/// the file is in
fn source(lib_rs: &str, krate: &str, files: &[PathBuf]) -> Option<String> {
    let mut root = Node::default();
    for file in files {
        let module = module_of(lib_rs, file)?;
        let text = std::fs::read_to_string(file).ok()?;
        let parts = yawn_rsx::hotfn::patch_parts(&text)?;
        let mut path = String::from("host");
        let mut node = &mut root;
        for m in &module {
            path.push_str("::");
            path.push_str(m);
            node = node.children.entry(m.clone()).or_default();
        }
        let home = std::iter::once(krate.to_string())
            .chain(module.iter().cloned())
            .collect::<Vec<_>>()
            .join("::");
        let home_lit = format!("{home:?}");
        let mut patched = parts
            .replace("{HOME}", &path)
            .replace(":: core :: module_path ! ()", &home_lit)
            .replace("::core::module_path!()", &home_lit)
            .replace("module_path ! ()", &home_lit)
            .replace("module_path!()", &home_lit);
        let mut extra_calls = String::new();
        let mut scan = patched.as_str();
        while let Some(at) = scan.find("pub fn __patch_") {
            let after = &scan[at + 7..];
            if let Some(end) = after.find('(') {
                let fn_name = after[..end].trim();
                if fn_name.ends_with("___yawn_register") {
                    extra_calls.push_str(fn_name);
                    extra_calls.push_str("(); ");
                }
            }
            scan = &scan[at + 7..];
        }
        if !extra_calls.is_empty()
            && let Some(pos) = patched.find("pub extern \"C\" fn __yawn_register_fns_")
            && let Some(brace) = patched[pos..].find('{')
        {
            patched.insert_str(pos + brace + 1, &format!("\n{extra_calls}"));
        }
        node.text.push_str(&patched);
    }
    let mut out = String::from("#![allow(warnings)]\n");
    out.push_str(&format!("extern crate {krate} as host;\npub use host::*;\n"));
    root.render("host", &mut out);
    Some(out)
}

/// Builds the changed files of a leaf as a library of bodies, for the caller to link and load. Any
/// trouble is a `Fallback`: the whole crate is built then
pub fn native_patch(
    root: &Path,
    dev_dir: &Path,
    leaf: &Leaf,
    rec: &Recorded,
    kill: &KillGroup,
    on: &mut dyn FnMut(&Parsed),
) -> Result<PathBuf, SideError> {
    patch_rlib(root, dev_dir, leaf, rec, kill, on, Mode { wasm: false, overlay: None })
}

pub fn native_patch_with_overlay(
    root: &Path,
    dev_dir: &Path,
    leaf: &Leaf,
    rec: &Recorded,
    overlay: &super::overlay::Overlay,
    kill: &KillGroup,
    on: &mut dyn FnMut(&Parsed),
) -> Result<PathBuf, SideError> {
    patch_rlib(root, dev_dir, leaf, rec, kill, on, Mode { wasm: false, overlay: Some(overlay) })
}

/// The same for the browser's build of the crate
pub fn wasm_patch(
    root: &Path,
    dev_dir: &Path,
    leaf: &Leaf,
    rec: &Recorded,
    kill: &KillGroup,
    on: &mut dyn FnMut(&Parsed),
) -> Result<PathBuf, SideError> {
    patch_rlib(root, dev_dir, leaf, rec, kill, on, Mode { wasm: true, overlay: None })
}

pub fn wasm_patch_with_overlay(
    root: &Path,
    dev_dir: &Path,
    leaf: &Leaf,
    rec: &Recorded,
    overlay: &super::overlay::Overlay,
    kill: &KillGroup,
    on: &mut dyn FnMut(&Parsed),
) -> Result<PathBuf, SideError> {
    patch_rlib(root, dev_dir, leaf, rec, kill, on, Mode { wasm: true, overlay: Some(overlay) })
}

fn patch_rlib(
    root: &Path,
    dev_dir: &Path,
    leaf: &Leaf,
    rec: &Recorded,
    kill: &KillGroup,
    on: &mut dyn FnMut(&Parsed),
    mode: Mode,
) -> Result<PathBuf, SideError> {
    let wasm = mode.wasm;
    if leaf.lib.is_some() || leaf.files.is_empty() {
        return Err(fallback("not a file of the split"));
    }
    let files = &leaf.files;
    let lib_rs = std::fs::read_to_string(
        root.join(yawn_rsx::split::CRATES_DIR).join(&leaf.dir).join("lib.rs"),
    )
    .map_err(|e| fallback(e.to_string()))?;
    let krate = leaf.package.replace('-', "_");
    let src = source(&lib_rs, &krate, files)
        .ok_or_else(|| fallback("the file has bodies a library cannot take"))?;
    let tag = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        files.hash(&mut h);
        format!("{:08x}", h.finish() as u32)
    };
    let name = format!("patch_{tag}");
    let work =
        dev_dir.join(if wasm { "wasm-patch" } else { "native-patch" }).join(&leaf.dir).join(&tag);
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| fallback(e.to_string()))?;
    let source_path = work.join("patch.rs");
    std::fs::write(&source_path, src).map_err(|e| fallback(e.to_string()))?;
    let incr = dev_dir
        .join(if wasm { "wasm-patch-incr" } else { "native-patch-incr" })
        .join(&leaf.dir)
        .join(&tag);
    std::fs::create_dir_all(&incr).map_err(|e| fallback(e.to_string()))?;
    let argv = argv(rec, &source_path, &work.join("out"), &incr, &krate, &name, mode)
        .ok_or_else(|| fallback("no metadata of the crate to build against"))?;
    std::fs::create_dir_all(work.join("out")).map_err(|e| fallback(e.to_string()))?;
    let t = std::time::Instant::now();
    let mut seen: Vec<Parsed> = Vec::new();
    let ok = replay::run_recorded(&argv, &rec.env, &rec.cwd, kill, &mut |p| seen.push(p.clone()))
        .map_err(|e| fallback(e.to_string()))?;
    if std::env::var_os("YAWN_PROFILE").is_some() {
        huss_core::profile::push(format!(
            "SIDE-PROF {} {}-patch {:?}",
            leaf.dir,
            if wasm { "wasm" } else { "native" },
            t.elapsed()
        ));
    }
    if !ok {
        if std::env::var_os("YAWN_PROFILE").is_some() {
            for p in &seen {
                huss_core::profile::push(format!("SIDE-PROF patch diag {p:?}"));
            }
        }
        return Err(fallback("the library of bodies did not build"));
    }
    for p in seen {
        on(&p);
    }
    std::fs::read_dir(work.join("out"))
        .ok()
        .and_then(|rd| {
            rd.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "rlib"))
        })
        .ok_or_else(|| fallback("rustc produced no library"))
}
