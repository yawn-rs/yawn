//! `[dev] dynamic`: a route edit that only changes
//! component bodies is built as a small position-independent side module the open page loads (see
//! `yawn::dynamic`) instead of rebuilding and re-linking the app. The app itself is built as usual.

use super::cargo::{self, KillGroup, Parsed};
use super::overlay::{self, Overlay};
use super::replay::{self, Recorded};
use huss_core::elf::{Scan, ar_objects, elf_scan, writable_segment};
pub use huss_core::native::SideError;
use huss_core::native::{NATIVE, Native, native_argv};
use std::collections::{BTreeMap, BTreeSet, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

pub const LOADER: &str = include_str!("yawn-pic.js");

/// Lets the glue wasm-bindgen wrote load the side modules between creating the app's instance and
/// starting it. `false` when the glue doesn't have the expected shape
pub fn patch_glue(pkg: &Path) -> bool {
    let path = pkg.join("app.js");
    let Ok(text) = std::fs::read_to_string(&path) else { return false };
    let anchor = "const { instance, module } = await __wbg_load(await module_or_path, imports);";
    if text.matches(anchor).count() != 1 {
        return false;
    }
    if text.contains("imports.__wbindgen_placeholder__ ??=") {
        return true;
    }
    let imports_anchor = "const imports = __wbg_get_imports();";
    let current = text.contains("globalThis.__yawn_sides");
    let text = text.replace(
        imports_anchor,
        &format!(
            "{imports_anchor}\n    imports.__wbindgen_placeholder__ ??= {{ __wbindgen_describe() {{}}, __wbindgen_describe_generic_import() {{}} }};"
        ),
    );
    let patched = if current {
        text
    } else {
        text.replace(
            anchor,
            &format!(
                "{anchor}\n                if (globalThis.__yawn_sides) await globalThis.__yawn_sides(instance, import.meta.url, imports);"
            ),
        )
    };
    let patched = if patched.starts_with("import \"./yawn-pic.js\";") {
        patched
    } else {
        format!("import \"./yawn-pic.js\";\n{patched}")
    };
    std::fs::write(path, patched).is_ok()
}

/// Whether this machine can link side modules: `rust-lld` ships with rustup's `rustc` component
pub fn available() -> Result<(), String> {
    if Dynamic::new(Path::new("."), Path::new("."), &[]).linker().is_none() {
        return Err("rust-lld not found".into());
    }
    Ok(())
}

/// A route file in a crate of its own
#[derive(Clone, Debug)]
pub struct Leaf {
    pub dir: String,
    pub package: String,
    /// Everything that changed in it is for the server alone, so the browser's module needs no
    /// rebuild
    pub server_only: bool,
    /// A public function of it has a new signature
    pub sig: bool,
    /// The directory of the library, when the crate is one of the project's libraries and not a
    /// crate of the split
    pub lib: Option<PathBuf>,
    /// The generated files of it that changed
    pub files: Vec<PathBuf>,
}

pub enum Plan {
    /// No generated code changed
    Nothing,
    /// Only the bodies of these routes changed
    Leaves(Vec<Leaf>),
    /// Anything else: the app is rebuilt
    Full(String),
}

type Snapshot = BTreeMap<PathBuf, (u64, u64)>;

pub struct Dynamic {
    root: PathBuf,
    /// The component libraries of the project (path dependencies that are Yawn projects)
    libs: Vec<PathBuf>,
    dev_dir: PathBuf,
    exports: BTreeSet<String>,
    server_exports: BTreeSet<String>,
    blocked: BTreeSet<String>,
    seen: std::collections::HashMap<PathBuf, ((std::time::SystemTime, u64), BTreeSet<String>)>,
    snapshot: Option<Snapshot>,
    plan_checkpoint: Option<(Option<Snapshot>, Sigs, Items)>,
    version: u64,
    lld: Option<PathBuf>,
    native: Native,
    learned: BTreeSet<String>,
    runtime_off: bool,
    /// What the next log line of the dev run should say about the exports
    pub notes: Vec<String>,
    runtime_seen:
        std::collections::HashMap<PathBuf, ((std::time::SystemTime, u64), BTreeSet<String>)>,
    failures: Option<BTreeSet<String>>,
    sigs: Sigs,
    items: Items,
    /// What the browser's build of each generated file is made of, as of the last build
    views: BTreeMap<PathBuf, u64>,
    scan_cache: std::collections::HashMap<
        PathBuf,
        (
            (std::time::SystemTime, u64),
            (u64, u64),
            BTreeMap<String, String>,
            Vec<String>,
            Option<Option<u64>>,
        ),
    >,
    pub overlay: Arc<Overlay>,
    pub native_overlay: Arc<Overlay>,
    side_exports: BTreeMap<String, BTreeSet<String>>,
    /// Export lists were loaded from the previous dev session rather than reset to empty
    pub exports_reused: bool,
}

type Sigs = BTreeMap<PathBuf, BTreeMap<String, String>>;
type Items = BTreeMap<PathBuf, Vec<String>>;

static SIDE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The command that builds a crate as a side module: as cargo ran it, but position independent,
/// without optimization, linking into `work` and keeping its incremental state in `incr`
fn side_argv(rec: &Recorded, work: &Path, incr: &Path) -> Vec<String> {
    side_argv_emit(rec, work, incr, "--emit=link")
}

fn side_argv_emit(rec: &Recorded, work: &Path, incr: &Path, emit: &str) -> Vec<String> {
    let mut argv = Vec::new();
    let mut i = 0;
    while i < rec.argv.len() {
        let a = rec.argv[i].as_str();
        let next = rec.argv.get(i + 1).map(String::as_str).unwrap_or("");
        if a == "--emit" || a == "--out-dir" || (a == "-C" && next.starts_with("incremental=")) {
            i += 2;
            continue;
        }
        if a.starts_with("--emit=") || a.starts_with("-Cincremental=") {
            i += 1;
            continue;
        }
        if a == "-C" && next.starts_with("debug-assertions=") {
            argv.extend(["-C".into(), "debug-assertions=off".into()]);
            i += 2;
            continue;
        }
        if a == "-C" && next.starts_with("opt-level=") {
            // UB checks follow debug assertions; -Zub-checks would need nightly
            argv.extend([
                "-C".into(),
                "opt-level=0".into(),
                "-C".into(),
                "debug-assertions=off".into(),
            ]);
            i += 2;
            continue;
        }
        if a.starts_with("-Copt-level=") {
            argv.push("-Copt-level=0".into());
            i += 1;
            continue;
        }
        argv.push(rec.argv[i].clone());
        i += 1;
    }
    argv.extend([emit.into(), "--out-dir".into(), work.to_string_lossy().into_owned()]);
    if emit == "--emit=metadata" {
        argv.extend(["-Z".into(), "always-encode-mir=yes".into()]);
    }
    argv.extend(["-C".into(), "relocation-model=pic".into()]);
    argv.extend(["-C".into(), format!("incremental={}", incr.display())]);
    // the module carries its own copies of generics: with sharing on it refers to instances that
    // live in other crates of the app, which the app does not export
    if huss_core::native::nightly() {
        argv.extend(["-Z".into(), "share-generics=n".into()]);
    }
    argv
}

/// Compiles the crates once in the background, as side modules would be, so that the first edit
/// of each finds its incremental state warm. Nothing it builds is used. Skips crates whose
/// incremental cache is already populated, and stops immediately when `kill` is triggered (e.g.
/// on a user save or shutdown) so warming never blocks or steals CPU from a real edit.
pub fn warm(dev_dir: PathBuf, jobs: Vec<(Leaf, Recorded, bool)>, kill: std::sync::Arc<KillGroup>) {
    let dir_warm = |p: &Path| std::fs::read_dir(p).ok().is_some_and(|mut rd| rd.next().is_some());
    for native in [false, true] {
        let jobs: Vec<(Leaf, Recorded)> =
            jobs.iter().filter(|j| j.2 == native).map(|j| (j.0.clone(), j.1.clone())).collect();
        let (kill, dev_dir) = (kill.clone(), dev_dir.clone());
        std::thread::spawn(move || {
            for (leaf, rec) in jobs {
                if kill.cut() {
                    break;
                }
                if native {
                    if dir_warm(&dev_dir.join("native-incr").join(&leaf.dir)) {
                        continue;
                    }
                    let _ = Dynamic::native_rustc(
                        &dev_dir,
                        "native-tmp",
                        &leaf,
                        &rec,
                        &kill,
                        &mut |_| {},
                    );
                    continue;
                }
                let incr = dev_dir.join("dyn-incr").join(&leaf.dir);
                if dir_warm(&incr) {
                    continue;
                }
                let _turn = SIDE.lock().unwrap_or_else(|e| e.into_inner());
                if kill.cut() {
                    break;
                }
                let work = dev_dir.join("dyn-tmp").join(&leaf.dir);
                let _ = std::fs::remove_dir_all(&work);
                if std::fs::create_dir_all(&work).is_err() {
                    continue;
                }
                let argv = side_argv(&rec, &work, &incr);
                let _ = replay::run_recorded(&argv, &rec.env, &rec.cwd, &kill, &mut |_| {});
                let _ = std::fs::remove_dir_all(&work);
            }
        });
    }
}

/// Whether `name` is a word of `text`
fn mentions(text: &str, name: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(name).any(|(i, _)| {
        !text[..i].chars().next_back().is_some_and(word)
            && !text[i + name.len()..].chars().next().is_some_and(word)
    })
}

/// Whether `name` is called in `text`: a word followed by an opening parenthesis
fn calls(text: &str, name: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(name).any(|(i, _)| {
        !text[..i].chars().next_back().is_some_and(word)
            && text[i + name.len()..].trim_start().starts_with('(')
    })
}

fn item_part(entry: &str) -> Option<(&str, &str)> {
    let (_, rest) = entry.split_once('@')?;
    match rest.split_once(':') {
        Some((kind, name)) => Some((kind, name)),
        None => Some(("", rest)),
    }
}

fn is_test_item(entry: &str) -> bool {
    item_part(entry).is_some_and(|(k, _)| k == "x")
}

fn is_shouting(name: &str) -> bool {
    name.len() > 1
        && name.bytes().any(|c| c.is_ascii_uppercase())
        && !name.bytes().any(|c| c.is_ascii_lowercase())
}

fn outside_known(text: &str) -> Option<BTreeMap<String, usize>> {
    text.lines()
        .rev()
        .take(12)
        .any(|l| l.starts_with("// yawn:outside "))
        .then(|| yawn_rsx::hotfn::outside(text))
}

fn strip_meta(text: &str) -> &str {
    let mut end = text.len();
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("// yawn:") {
            end = line.as_ptr() as usize - text.as_ptr() as usize;
        } else {
            break;
        }
    }
    &text[..end]
}

fn module_stem(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_string_lossy().into_owned();
    let name = if stem == "mod" {
        path.parent()?.file_name()?.to_string_lossy().into_owned()
    } else {
        stem
    };
    if matches!(name.as_str(), "lib" | "main" | "client" | "server") { None } else { Some(name) }
}

fn reexports(code: &str, stems: &BTreeSet<String>) -> bool {
    let mut in_pub_use = false;
    for line in code.lines() {
        let t = line.trim_start();
        if !in_pub_use
            && (t.starts_with("pub use ") || (t.starts_with("pub(") && t.contains(") use ")))
        {
            in_pub_use = true;
        }
        if in_pub_use {
            if stems.iter().any(|s| mentions(line, s)) {
                return true;
            }
            if line.trim_end().ends_with(';') {
                in_pub_use = false;
            }
        }
    }
    false
}

#[derive(Clone, Copy)]
struct SideEnv<'a> {
    dist: &'a Path,
    work: &'a Path,
    lld: &'a Path,
    t0: std::time::Instant,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TouchedItem {
    kind: String,
    name: String,
    modified: bool,
}

fn touched(
    before: Option<&Vec<String>>,
    after: Option<&Vec<String>>,
) -> Option<BTreeSet<TouchedItem>> {
    let (before, after) = (before?, after?);
    let mut left: Vec<&String> = after.iter().filter(|a| !is_test_item(a)).collect();
    let mut removed: Vec<&String> = Vec::new();
    for b in before.iter().filter(|b| !is_test_item(b)) {
        match left.iter().position(|a| *a == b) {
            Some(i) => {
                left.swap_remove(i);
            }
            None => removed.push(b),
        }
    }
    let mut added_names: BTreeSet<(String, String)> = BTreeSet::new();
    for a in &left {
        let (kind, name) = item_part(a)?;
        if name == "-" {
            return None;
        }
        added_names.insert((kind.to_string(), name.to_string()));
    }
    let mut out = BTreeSet::new();
    for r in removed {
        let (kind, name) = item_part(r)?;
        if name == "-" {
            return None;
        }
        let key = (kind.to_string(), name.to_string());
        let modified = added_names.contains(&key);
        out.insert(TouchedItem { kind: key.0, name: key.1, modified });
    }
    Some(out)
}

#[derive(Debug, PartialEq, Eq)]
enum Impact {
    Swap { dependents: Vec<PathBuf>, reexporters: Vec<PathBuf> },
    Full(String),
}

fn is_component_struct(text: &str, name: &str) -> bool {
    text.contains(&format!("impl ::yawn::ui::Component for {name} "))
        || text.contains(&format!("impl ::yawn::ui::Component for {name}\n"))
        || text.contains(&format!("impl ::yawn::ui::Component for {name}{{"))
}

fn assess_skeleton_change(
    path: &Path,
    now_text: &str,
    items: &BTreeSet<TouchedItem>,
    others: &[(PathBuf, String)],
) -> Impact {
    let own_outside = outside_known(now_text);
    for item in items {
        if item.kind == "c" && item.modified && is_shouting(&item.name) {
            let Some(map) = &own_outside else {
                return Impact::Full(format!(
                    "{} changed `{}`, but has no outside list",
                    path.display(),
                    item.name
                ));
            };
            if map.get(&item.name).copied().unwrap_or(0) > 1 {
                return Impact::Full(format!(
                    "{} changed `{}`, which is used outside swapped bodies",
                    path.display(),
                    item.name
                ));
            }
        } else if item.kind == "r" && item.modified {
            let Some(map) = &own_outside else {
                return Impact::Full(format!(
                    "{} changed `{}!`, but has no outside list",
                    path.display(),
                    item.name
                ));
            };
            if map.get(&item.name).copied().unwrap_or(0) > 0 {
                return Impact::Full(format!(
                    "{} changed `{}!`, which is used outside swapped bodies",
                    path.display(),
                    item.name
                ));
            }
        }
    }

    let direct_stem = module_stem(path);
    let mut match_all = direct_stem.is_none();
    let mut stems: BTreeSet<String> = direct_stem.iter().cloned().collect();
    let mut reexporter_paths: BTreeSet<PathBuf> = BTreeSet::new();
    if !match_all {
        loop {
            let before = (stems.len(), reexporter_paths.len(), match_all);
            for (other_path, other_text) in others {
                if reexporter_paths.contains(other_path) {
                    continue;
                }
                if reexports(strip_meta(other_text), &stems) {
                    reexporter_paths.insert(other_path.clone());
                    match module_stem(other_path) {
                        Some(s) => {
                            stems.insert(s);
                        }
                        None => {
                            match_all = true;
                            break;
                        }
                    }
                }
            }
            if (stems.len(), reexporter_paths.len(), match_all) == before {
                break;
            }
        }
    }

    let mut dependents: Vec<PathBuf> = Vec::new();
    let mut used_via_reexport = false;
    for (other_path, other_text) in others {
        let code = strip_meta(other_text);
        let directly = direct_stem.as_deref().is_some_and(|s| mentions(code, s));
        let reachable = match_all
            || directly
            || stems.iter().any(|s| mentions(code, s))
            || code.contains("super::")
            || code.contains("crate::*");
        if !reachable {
            continue;
        }
        for item in items {
            if !mentions(code, &item.name) {
                continue;
            }
            let hot_const_or_macro = item.modified
                && ((item.kind == "c" && is_shouting(&item.name)) || item.kind == "r");
            if hot_const_or_macro {
                let Some(other_outside) = outside_known(other_text) else {
                    return Impact::Full(format!(
                        "{} changed `{}`, and {} has no outside list",
                        path.display(),
                        item.name,
                        other_path.display()
                    ));
                };
                if other_outside.get(&item.name).copied().unwrap_or(0) == 0 {
                    if !dependents.contains(other_path) {
                        dependents.push(other_path.clone());
                    }
                    if !directly || reexporter_paths.contains(other_path) {
                        used_via_reexport = true;
                    }
                    continue;
                }
                return Impact::Full(format!(
                    "{} changed `{}`, which {} uses outside swapped bodies",
                    path.display(),
                    item.name,
                    other_path.display()
                ));
            }
            if item.modified && is_component_struct(now_text, &item.name) {
                if !directly || reexporter_paths.contains(other_path) {
                    used_via_reexport = true;
                }
                continue;
            }
            return Impact::Full(format!(
                "{} changed `{}`, which {} uses",
                path.display(),
                item.name,
                other_path.display()
            ));
        }
    }

    Impact::Swap {
        dependents,
        reexporters: if used_via_reexport {
            reexporter_paths.into_iter().collect()
        } else {
            Vec::new()
        },
    }
}

fn only_added(before: Option<&Vec<String>>, after: Option<&Vec<String>>) -> bool {
    let (Some(before), Some(after)) = (before, after) else { return false };
    let before: Vec<&String> = before.iter().filter(|b| !is_test_item(b)).collect();
    let mut left: Vec<&String> = after.iter().filter(|a| !is_test_item(a)).collect();
    if left.len() <= before.len() {
        return false;
    }
    for b in before {
        match left.iter().position(|a| *a == b) {
            Some(i) => {
                left.swap_remove(i);
            }
            None => return false,
        }
    }
    true
}

fn hash<T: Hash + ?Sized>(v: &T) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

/// (everything, everything but the bodies of components)
fn hashes(text: &str) -> (u64, u64) {
    if let Some(line) = text.lines().rev().find(|l| !l.trim().is_empty())
        && line.starts_with(yawn_rsx::hotfn::SKELETON)
    {
        return (hash(text), hash(line));
    }
    let mut h = DefaultHasher::new();
    let mut inside = false;
    for line in text.lines() {
        let t = line.trim();
        if t == yawn_rsx::codegen::BODY_BEGIN {
            inside = true;
        } else if t == yawn_rsx::codegen::BODY_END {
            inside = false;
        } else if !inside {
            line.hash(&mut h);
        }
    }
    (hash(text), h.finish())
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

impl Dynamic {
    pub fn new(root: &Path, dev_dir: &Path, libs: &[PathBuf]) -> Dynamic {
        let mut d = Dynamic {
            root: root.to_path_buf(),
            libs: libs.to_vec(),
            dev_dir: dev_dir.to_path_buf(),
            exports: BTreeSet::new(),
            server_exports: BTreeSet::new(),
            blocked: BTreeSet::new(),
            seen: Default::default(),
            runtime_off: false,
            notes: Vec::new(),
            runtime_seen: Default::default(),
            snapshot: None,
            plan_checkpoint: None,
            version: 0,
            lld: None,
            native: Native::new(),
            learned: BTreeSet::new(),
            failures: None,
            sigs: Sigs::new(),
            items: Items::new(),
            views: BTreeMap::new(),
            scan_cache: Default::default(),
            overlay: Overlay::new(dev_dir.join("overlay-wasm")),
            native_overlay: Overlay::new(dev_dir.join("overlay-native")),
            side_exports: BTreeMap::new(),
            exports_reused: false,
        };
        d.overlay.clear();
        d.native_overlay.clear();
        let stamp = d.learned_stamp();
        d.learned = std::fs::read_to_string(dev_dir.join("learned.txt"))
            .ok()
            .filter(|t| t.lines().next() == Some(stamp.as_str()))
            .map(|t| t.lines().skip(1).filter(|l| !l.is_empty()).map(str::to_string).collect())
            .unwrap_or_default();
        if !d.load_exports() {
            d.reset_exports();
        }
        d
    }

    /// What the learned exports were learned against: their names carry the hashes of the
    /// crates they come from, which change with the lock file and with `yawn` itself
    fn learned_stamp(&self) -> String {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(
            &std::fs::read(self.root.join("Cargo.lock")).unwrap_or_default(),
            &mut h,
        );
        let exe =
            std::env::current_exe().and_then(std::fs::metadata).and_then(|m| m.modified()).ok();
        std::hash::Hash::hash(&exe, &mut h);
        format!("# {:016x}", std::hash::Hasher::finish(&h))
    }

    fn scan(&mut self) -> (Snapshot, Sigs, Items) {
        let (snapshot, sigs, items, _) = self.scan_inner(false);
        (snapshot, sigs, items)
    }

    fn scan_inner(&mut self, with_views: bool) -> (Snapshot, Sigs, Items, BTreeMap<PathBuf, u64>) {
        let mut files = Vec::new();
        walk(&self.root.join(yawn_rsx::project::OUT_DIR), &mut files);
        for lib in &self.libs {
            walk(&lib.join(yawn_rsx::project::OUT_DIR), &mut files);
        }
        if files.is_empty() {
            self.scan_cache.clear();
            return (Snapshot::new(), Sigs::new(), Items::new(), BTreeMap::new());
        }
        let mut snapshot = Snapshot::new();
        let mut sigs = Sigs::new();
        let mut items = Items::new();
        let mut views = BTreeMap::new();
        let mut next_cache = std::collections::HashMap::with_capacity(files.len());
        let mut to_parse: Vec<(PathBuf, (std::time::SystemTime, u64))> = Vec::new();

        for p in files {
            let Ok(meta) = std::fs::metadata(&p) else { continue };
            let Ok(mtime) = meta.modified() else { continue };
            let stamp = (mtime, meta.len());
            if let Some(entry) = self.scan_cache.remove(&p)
                && entry.0 == stamp
                && (!with_views || entry.4.is_some())
            {
                let (_, h, found, list, view_opt) = entry;
                snapshot.insert(p.clone(), h);
                if !found.is_empty() {
                    sigs.insert(p.clone(), found.clone());
                }
                if !list.is_empty() {
                    items.insert(p.clone(), list.clone());
                }
                if let Some(Some(v)) = view_opt {
                    views.insert(p.clone(), v);
                }
                next_cache.insert(p, (stamp, h, found, list, view_opt));
            } else {
                to_parse.push((p, stamp));
            }
        }

        if !to_parse.is_empty() {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .min(to_parse.len());
            let next = std::sync::atomic::AtomicUsize::new(0);
            let out: std::sync::Mutex<
                Vec<(
                    PathBuf,
                    (std::time::SystemTime, u64),
                    (u64, u64),
                    BTreeMap<String, String>,
                    Vec<String>,
                    Option<Option<u64>>,
                )>,
            > = std::sync::Mutex::new(Vec::with_capacity(to_parse.len()));
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| {
                        let mut local = Vec::new();
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some((p, stamp)) = to_parse.get(i) else { break };
                            let Ok(text) = std::fs::read_to_string(p) else { continue };
                            let h = hashes(&text);
                            let found = yawn_rsx::hotfn::sigs(&text);
                            let list = yawn_rsx::hotfn::items(&text);
                            let view_opt = with_views.then(|| yawn_rsx::hotfn::wasm_view(&text));
                            local.push((p.clone(), *stamp, h, found, list, view_opt));
                        }
                        out.lock().unwrap_or_else(|e| e.into_inner()).extend(local);
                    });
                }
            });
            for (p, stamp, h, found, list, view_opt) in
                out.into_inner().unwrap_or_else(|e| e.into_inner())
            {
                snapshot.insert(p.clone(), h);
                if !found.is_empty() {
                    sigs.insert(p.clone(), found.clone());
                }
                if !list.is_empty() {
                    items.insert(p.clone(), list.clone());
                }
                if let Some(Some(v)) = view_opt {
                    views.insert(p.clone(), v);
                }
                next_cache.insert(p, (stamp, h, found, list, view_opt));
            }
        }
        self.scan_cache = next_cache;
        (snapshot, sigs, items, views)
    }

    /// The route files that live in a crate of their own, with that crate
    /// Back to export lists that name nothing: after a change of the manifests the symbols of the
    /// old lists don't exist any more (and a new session starts without knowing what they were for)
    pub fn reset_exports(&mut self) {
        let _ = std::fs::create_dir_all(&self.dev_dir);
        let _ = std::fs::write(self.dynamic_list(), "{\n__yawn_dynamic;\n};\n");
        let _ = std::fs::write(self.rsp(), "--export-table\n--growable-table\n");
        let _ = std::fs::remove_file(self.dev_dir.join("exports.stamp"));
        let _ = std::fs::remove_file(self.dev_dir.join("blocked.txt"));
        self.exports.clear();
        self.server_exports.clear();
        self.blocked.clear();
        self.exports_reused = false;
    }

    fn exports_stamp(&self) -> String {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&self.learned_stamp(), &mut h);
        std::hash::Hash::hash(
            &std::fs::read(self.root.join(yawn_rsx::manifest::MANIFEST)).unwrap_or_default(),
            &mut h,
        );
        format!("# {:016x}", std::hash::Hasher::finish(&h))
    }

    fn load_exports(&mut self) -> bool {
        let stamp = self.exports_stamp();
        let ok = std::fs::read_to_string(self.dev_dir.join("exports.stamp"))
            .ok()
            .is_some_and(|s| s.trim() == stamp);
        if !ok {
            return false;
        }
        let (Ok(rsp), Ok(dyn_list)) =
            (std::fs::read_to_string(self.rsp()), std::fs::read_to_string(self.dynamic_list()))
        else {
            return false;
        };
        let mut exports = BTreeSet::new();
        for line in rsp.lines() {
            if let Some(name) =
                line.strip_prefix("--export=").or_else(|| line.strip_prefix("--export-if-defined="))
                && !name.is_empty()
            {
                exports.insert(name.to_string());
            }
        }
        let mut server_exports = BTreeSet::new();
        for line in dyn_list.lines() {
            if let Some(name) = line.trim().strip_suffix(';')
                && !name.is_empty()
                && name != "__yawn_dynamic"
                && !name.contains('}')
            {
                server_exports.insert(name.to_string());
            }
        }
        if exports.is_empty() || server_exports.is_empty() {
            return false;
        }
        self.exports = exports;
        self.server_exports = server_exports;
        self.blocked = std::fs::read_to_string(self.dev_dir.join("blocked.txt"))
            .ok()
            .map(|t| t.lines().filter(|l| !l.is_empty()).map(str::to_string).collect())
            .unwrap_or_default();
        self.exports_reused = true;
        true
    }

    fn save_exports_stamp(&self) {
        let _ = std::fs::create_dir_all(&self.dev_dir);
        let _ = std::fs::write(self.dev_dir.join("exports.stamp"), self.exports_stamp());
        let blocked: Vec<&str> = self.blocked.iter().map(String::as_str).collect();
        let _ = std::fs::write(self.dev_dir.join("blocked.txt"), blocked.join("\n"));
    }

    /// Every crate of the split project: the file or folder each one holds a module of, and the crate
    fn owners(&self) -> Vec<(PathBuf, bool, Leaf)> {
        let pkg = yawn_rsx::manifest::package_name(&self.root).unwrap_or_else(|| "app".into());
        let mut out = Vec::new();
        // a library is one crate, everything generated for it belongs to it
        for lib in &self.libs {
            let Some(package) = yawn_rsx::manifest::package_name(lib) else { continue };
            let name =
                lib.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            out.push((
                lib.join(yawn_rsx::project::OUT_DIR),
                true,
                Leaf {
                    dir: format!("lib-{name}"),
                    package,
                    server_only: false,
                    sig: false,
                    lib: Some(lib.clone()),
                    files: Vec::new(),
                },
            ));
        }
        let Ok(rd) = std::fs::read_dir(self.root.join(yawn_rsx::split::CRATES_DIR)) else {
            return out;
        };
        for e in rd.flatten() {
            let dir = e.file_name().to_string_lossy().into_owned();
            let mut text = String::new();
            let Ok(files) = std::fs::read_dir(e.path()) else { continue };
            for f in files.flatten() {
                if f.path().extension().is_some_and(|x| x == "rs") {
                    text.push_str(&std::fs::read_to_string(f.path()).unwrap_or_default());
                    text.push('\n');
                }
            }
            let leaf = Leaf {
                dir: dir.clone(),
                package: yawn_rsx::manifest::member_package(&pkg, &dir),
                server_only: false,
                sig: false,
                lib: None,
                files: Vec::new(),
            };
            let generated = self.root.join(yawn_rsx::project::OUT_DIR);
            let mut queue: Vec<String> = vec![text];
            let mut depth = 0;
            while let Some(text) = queue.pop() {
                depth += 1;
                if depth > 400 {
                    break;
                }
                for line in text.lines() {
                    if let Some(path) =
                        line.strip_prefix("#[path = \"").and_then(|r| r.strip_suffix("\"]"))
                    {
                        let path = PathBuf::from(path);
                        if path.file_name().is_some_and(|n| n == "mod.rs") {
                            if let Some(parent) = path.parent() {
                                out.push((parent.to_path_buf(), true, leaf.clone()));
                            }
                            if path.starts_with(&generated) {
                                queue.push(std::fs::read_to_string(&path).unwrap_or_default());
                            }
                        } else {
                            out.push((path.with_extension(""), true, leaf.clone()));
                            out.push((path, false, leaf.clone()));
                        }
                    }
                }
            }
        }
        out
    }

    /// Which crates of a build are the project's own
    /// The executable the libraries of a swap resolve against
    pub fn set_app_exe(&mut self, exe: &Path) {
        self.native.set_app_exe(exe);
    }

    /// Reads the symbols of the server once it is built, so that the first swap after it does not
    pub fn prewarm_native(&mut self) {
        self.native.prewarm();
    }

    pub fn scope(&self) -> overlay::Scope {
        let app = yawn_rsx::manifest::package_name(&self.root).unwrap_or_else(|| "app".into());
        let libs: Vec<String> =
            self.libs.iter().filter_map(|l| yawn_rsx::manifest::package_name(l)).collect();
        overlay::Scope::new(&app, &libs)
    }

    pub fn crates(&self) -> Vec<Leaf> {
        let mut seen = BTreeSet::new();
        self.owners()
            .into_iter()
            .map(|(_, _, l)| l)
            .filter(|l| seen.insert(l.dir.clone()))
            .collect()
    }

    /// Records the generated code the app was just built from
    pub fn remember(&mut self) {
        let (snapshot, sigs, items, views) = self.scan_inner(true);
        self.views = views;
        self.items = items;
        self.snapshot = Some(snapshot);
        self.plan_checkpoint = None;
        self.sigs = sigs;
    }

    /// Compares the generated code with what the app (or the last side module) was built from
    pub fn commit_plan(&mut self) {
        self.plan_checkpoint = None;
    }

    pub fn rollback_plan(&mut self) {
        if let Some((snapshot, sigs, items)) = self.plan_checkpoint.take() {
            self.snapshot = snapshot;
            self.sigs = sigs;
            self.items = items;
        }
    }

    pub fn plan(&mut self) -> Plan {
        let (next, next_sigs, next_items) = self.scan();
        let prev_sigs = std::mem::replace(&mut self.sigs, next_sigs.clone());
        let prev_items = std::mem::replace(&mut self.items, next_items.clone());
        let mut additive: BTreeSet<PathBuf> = BTreeSet::new();
        let Some(prev) = self.snapshot.replace(next.clone()) else {
            self.plan_checkpoint = None;
            return Plan::Full("no baseline".into());
        };
        self.plan_checkpoint = Some((Some(prev.clone()), prev_sigs.clone(), prev_items.clone()));
        let mut changed = Vec::new();
        let mut dependents: BTreeSet<PathBuf> = BTreeSet::new();
        let mut fresh: Vec<PathBuf> = Vec::new();
        let mut cached_texts: BTreeMap<PathBuf, String> = BTreeMap::new();
        for (path, now) in &next {
            match prev.get(path) {
                Some(before) if before == now => {}
                Some(before) if before.1 != now.1 => {
                    if only_added(prev_items.get(path), next_items.get(path)) {
                        additive.insert(path.clone());
                        changed.push(path.clone());
                        continue;
                    }
                    let Some(items) = touched(prev_items.get(path), next_items.get(path)) else {
                        return Plan::Full(format!("{} changed outside a body", path.display()));
                    };
                    if items.is_empty() {
                        additive.insert(path.clone());
                        changed.push(path.clone());
                        continue;
                    }
                    if cached_texts.is_empty() {
                        for p in next.keys() {
                            if let Ok(text) = std::fs::read_to_string(p) {
                                cached_texts.insert(p.clone(), text);
                            }
                        }
                    }
                    let now_text = cached_texts.get(path).map(String::as_str).unwrap_or("");
                    let others: Vec<(PathBuf, String)> = cached_texts
                        .iter()
                        .filter(|(p, _)| *p != path)
                        .map(|(p, t)| (p.clone(), t.clone()))
                        .collect();
                    match assess_skeleton_change(path, now_text, &items, &others) {
                        Impact::Swap { dependents: deps, reexporters } => {
                            additive.insert(path.clone());
                            changed.push(path.clone());
                            for r in reexporters {
                                additive.insert(r.clone());
                                dependents.insert(r);
                            }
                            for d in deps {
                                dependents.insert(d);
                            }
                            continue;
                        }
                        Impact::Full(why) => return Plan::Full(why),
                    }
                }
                Some(_) => changed.push(path.clone()),
                None => fresh.push(path.clone()),
            }
        }
        for dep in &dependents {
            if !changed.contains(dep) {
                changed.push(dep.clone());
            }
        }
        if prev.keys().any(|p| !next.contains_key(p)) {
            return Plan::Full("a file went away".into());
        }
        let mut skipped: Vec<PathBuf> = Vec::new();
        for path in fresh {
            let stem = match path.file_stem().and_then(|s| s.to_str()) {
                Some("mod") => path.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()),
                other => other,
            };
            let declared = stem.is_some_and(|stem| {
                additive.iter().any(|file| {
                    std::fs::read_to_string(file).is_ok_and(|text| {
                        text.lines().any(|l| l.contains("mod ") && mentions(l, stem))
                    })
                })
            });
            if !declared {
                skipped.push(path);
                continue;
            }
            additive.insert(path.clone());
            changed.push(path);
        }
        if let Some(known) = self.snapshot.as_mut() {
            for path in &skipped {
                known.remove(path);
            }
        }
        if changed.is_empty() {
            return Plan::Nothing;
        }
        let mut sig_files: BTreeSet<PathBuf> = additive;
        let mut sig_names: BTreeSet<String> = BTreeSet::new();
        for path in &changed {
            let (before, after) = (prev_sigs.get(path), next_sigs.get(path));
            for key in before.into_iter().chain(after).flat_map(|m| m.keys()) {
                if before.and_then(|m| m.get(key)) != after.and_then(|m| m.get(key)) {
                    sig_files.insert(path.clone());
                    sig_names.insert(key.clone());
                }
            }
        }
        if !sig_names.is_empty() {
            let stems: BTreeSet<String> = sig_files
                .iter()
                .filter_map(|p| {
                    let stem = p.file_stem()?.to_string_lossy().into_owned();
                    if stem == "mod" {
                        return Some(p.parent()?.file_name()?.to_string_lossy().into_owned());
                    }
                    Some(stem)
                })
                .collect();
            let changed_set: BTreeSet<&PathBuf> = changed.iter().collect();
            for path in next.keys() {
                if changed_set.contains(path) {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(path) else { continue };
                let code = strip_meta(&text);
                if !stems.iter().any(|m| mentions(code, m)) {
                    continue;
                }
                if let Some(name) = sig_names.iter().find(|n| calls(code, n)) {
                    return Plan::Full(format!(
                        "the signature of `{name}` changed and {} uses it",
                        path.display()
                    ));
                }
            }
        }
        let owners = self.owners();
        let mut out: Vec<Leaf> = Vec::new();
        let generated = self.root.join(yawn_rsx::project::OUT_DIR);
        for path in changed {
            let view = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| yawn_rsx::hotfn::wasm_view(&text));
            let browser_same = if dependents.contains(&path) {
                false
            } else {
                match (view, self.views.get(&path)) {
                    (Some(now), Some(before)) => now == *before,
                    _ => false,
                }
            };
            match view {
                Some(now) => {
                    self.views.insert(path.clone(), now);
                }
                None => {
                    self.views.remove(&path);
                }
            }
            let server_side = browser_same
                || path.strip_prefix(&generated).is_ok_and(|rel| {
                    let rel = rel.strip_prefix(yawn_rsx::mirror::DIR).unwrap_or(rel);
                    rel.starts_with("api")
                        || rel.starts_with("server")
                        || rel == Path::new("server.rs")
                });
            let owner = owners
                .iter()
                .filter(|(p, dir, _)| if *dir { path.starts_with(p) } else { *p == path })
                .max_by_key(|(p, _, _)| p.components().count())
                .map(|(_, _, l)| l);
            match owner {
                Some(leaf) => match out.iter_mut().find(|l| l.dir == leaf.dir) {
                    Some(known) => {
                        known.server_only &= server_side;
                        known.sig |= sig_files.contains(&path);
                        known.files.push(path.clone());
                    }
                    None => out.push(Leaf {
                        server_only: server_side,
                        sig: sig_files.contains(&path),
                        files: vec![path.clone()],
                        ..leaf.clone()
                    }),
                },
                None => return Plan::Full(format!("{} belongs to no crate", path.display())),
            }
        }
        Plan::Leaves(out)
    }

    /// The server was rebuilt: the route libraries loaded into the old one are gone with it
    pub fn reset_native(&mut self, dev_dir: &Path) {
        self.native_overlay.clear();
        self.native.reset(dev_dir);
    }

    /// Builds one route for the running server as a shared library it loads on its next request
    pub fn build_native(
        &mut self,
        leaf: &Leaf,
        args: &[&str],
        env: &[(String, String)],
        dev_dir: &Path,
        kill: &KillGroup,
        on: &mut dyn FnMut(&Parsed),
    ) -> Result<(), SideError> {
        let rlib = Self::native_cargo(&self.root, leaf, args, env, kill, on)?;
        self.link_native(leaf, &rlib, dev_dir)
    }

    /// The cargo half of [`build_native`](Self::build_native): compiles the route's library. It
    /// needs nothing of the session, so it can run while a side module is built
    pub fn native_cargo(
        root: &Path,
        leaf: &Leaf,
        args: &[&str],
        env: &[(String, String)],
        kill: &KillGroup,
        on: &mut dyn FnMut(&Parsed),
    ) -> Result<PathBuf, SideError> {
        let fallback = |why: &str| SideError::Fallback(why.to_string());
        if !cfg!(unix) {
            return Err(fallback("route libraries need a unix server"));
        }
        let mut rlib = None;
        let run = cargo::run_with(args, root, kill, env, |p| {
            if let Parsed::Artifact(a) = p {
                for f in &a.files {
                    let name = f.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                    if name.ends_with(".rlib") && name.contains(&leaf.dir) {
                        rlib = Some(f.clone());
                    }
                }
            }
            on(p);
        })
        .map_err(|e| fallback(&e.to_string()))?;
        if !run.ok {
            return Err(SideError::Failed);
        }
        rlib.ok_or_else(|| fallback("cargo reported no library"))
    }

    /// [`native_cargo`](Self::native_cargo) without cargo: the rustc command cargo ran for the crate
    /// runs again, so the build skips cargo's own check of the whole dependency graph
    pub fn native_rustc(
        dev_dir: &Path,
        tmp: &str,
        leaf: &Leaf,
        rec: &Recorded,
        kill: &KillGroup,
        on: &mut dyn FnMut(&Parsed),
    ) -> Result<PathBuf, SideError> {
        huss_core::native::rustc_emit(dev_dir, tmp, &leaf.dir, rec, kill, on, "--emit=link")
    }

    /// [`build_side`](Self::build_side) for leaves one of which changed a public signature, or after
    /// one did: the crates between are rebuilt as metadata and the leaves link as modules, the ones
    /// the others call first
    pub fn build_side_overlay(
        &mut self,
        leaves: &[Leaf],
        recs: &BTreeMap<String, Recorded>,
        dist: &Path,
        kill: &KillGroup,
        on: &mut dyn FnMut(&Parsed),
    ) -> Result<(), SideError> {
        let fallback = |why: &str| SideError::Fallback(why.to_string());
        let lld = self.linker().ok_or_else(|| fallback("rust-lld not found"))?;
        let _turn = SIDE.lock().unwrap_or_else(|e| e.into_inner());
        let scope = self.scope();
        let names: Vec<String> = leaves
            .iter()
            .filter(|l| !l.server_only)
            .map(|l| overlay::crate_name(&l.package))
            .collect();
        if names.is_empty() {
            return Ok(());
        }
        let dev_dir = self.dev_dir.clone();
        let argv = |rec: &Recorded, out: &Path, incr: &Path, emit: &str| {
            side_argv_emit(rec, out, incr, emit)
        };
        let t0 = std::time::Instant::now();
        let built = overlay::run(
            &overlay::Build {
                scope: &scope,
                overlay: &self.overlay,
                recs,
                argv: &argv,
                incr: &|n: &str| dev_dir.join("dyn-incr").join(scope.short(n)),
            },
            &names,
            kill,
            on,
        )?;
        if std::env::var_os("YAWN_PROFILE").is_some() {
            huss_core::profile::push(format!("SIDE-PROF overlay chain {:?}", t0.elapsed()));
        }
        let key = built
            .iter()
            .filter(|(_, _, full)| *full)
            .filter_map(|(name, _, _)| {
                leaves.iter().find(|l| overlay::crate_name(&l.package) == *name)
            })
            .map(|l| l.dir.clone())
            .collect::<Vec<_>>()
            .join("+");
        let parts: Vec<(PathBuf, bool)> =
            built.iter().map(|(_, rlib, full)| (rlib.clone(), !full)).collect();
        let dep_dirs = collect_dep_dirs(recs.values().map(|r| r.argv.as_slice()));
        let work = self.dev_dir.join("dyn-tmp").join(&key);
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).map_err(|e| fallback(&e.to_string()))?;
        self.finish_modules(&key, &parts, &dep_dirs, SideEnv { dist, work: &work, lld: &lld, t0 })?;
        Ok(())
    }

    /// The server's half of [`build_side_overlay`](Self::build_side_overlay): the libraries of the
    /// leaves, in the order to link and load them in
    pub fn native_overlay_chain(
        dev_dir: &Path,
        overlay: &Overlay,
        scope: &overlay::Scope,
        recs: &BTreeMap<String, Recorded>,
        leaves: &[Leaf],
        kill: &KillGroup,
        on: &mut dyn FnMut(&Parsed),
    ) -> Result<Vec<(String, PathBuf, bool)>, SideError> {
        let _turn = NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        let names: Vec<String> = leaves.iter().map(|l| overlay::crate_name(&l.package)).collect();
        let argv = |rec: &Recorded, out: &Path, incr: &Path, emit: &str| {
            let mut v = native_argv(rec, out, incr, emit);
            v.extend([
                "-C".into(),
                "debuginfo=0".into(),
                "-C".into(),
                "debug-assertions=off".into(),
            ]);
            v
        };
        let t0 = std::time::Instant::now();
        let built = overlay::run(
            &overlay::Build {
                scope,
                overlay,
                recs,
                argv: &argv,
                incr: &|n: &str| dev_dir.join("native-incr").join(scope.short(n)),
            },
            &names,
            kill,
            on,
        )?;
        if std::env::var_os("YAWN_PROFILE").is_some() {
            huss_core::profile::push(format!("SIDE-PROF native overlay chain {:?}", t0.elapsed()));
        }
        Ok(built)
    }

    pub fn link_native_parts(
        &mut self,
        key: &str,
        parts: &[(PathBuf, bool)],
        dev_dir: &Path,
    ) -> Result<(), SideError> {
        self.native.link_parts(key, parts, dev_dir)
    }

    /// The linking half of [`build_native`](Self::build_native)
    pub fn link_native(
        &mut self,
        leaf: &Leaf,
        rlib: &Path,
        dev_dir: &Path,
    ) -> Result<(), SideError> {
        self.native.link_parts(&leaf.dir, &[(rlib.to_path_buf(), false)], dev_dir)
    }

    fn dyn_dir(&self, dist: &Path) -> PathBuf {
        dist.join("pkg").join("dyn")
    }

    /// The app was rebuilt: what side modules there were are older than it
    pub fn reset(&mut self, dist: &Path) -> std::io::Result<()> {
        self.overlay.clear();
        self.side_exports.clear();
        let dir = self.dyn_dir(dist);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("manifest.json"), r#"{"modules":[]}"#)?;
        std::fs::write(dist.join("pkg").join("yawn-pic.js"), LOADER)?;
        Ok(())
    }

    /// What `core` and `alloc` define to report a failure: a body compiled differently from the app
    /// can call any of them, and the app only has the ones it calls itself
    fn failure_symbols(&mut self) -> BTreeSet<String> {
        if let Some(found) = &self.failures {
            return found.clone();
        }
        let mut found = BTreeSet::new();
        let sysroot = Command::new("rustc")
            .args(["--print", "sysroot"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        let dir = Path::new(&sysroot).join("lib/rustlib/wasm32-unknown-unknown/lib");
        for lib in ["libcore-", "liballoc-"] {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !(name.starts_with(lib) && name.ends_with(".rlib")) {
                    continue;
                }
                let Ok(data) = std::fs::read(e.path()) else { continue };
                for (_, obj) in ar_objects(&data) {
                    let Some(scan) = wasm_scan(obj) else { continue };
                    for n in scan.defined {
                        let fail = n.contains("9panicking")
                            || n.contains("panic_")
                            || n.contains("expect_failed")
                            || n.contains("unwrap_failed")
                            || n.contains("_fail")
                            || n.contains("handle_alloc_error")
                            || n.contains("capacity_overflow");
                        if fail && n.starts_with("_R") {
                            found.insert(n);
                        }
                    }
                }
            }
        }
        self.failures = Some(found.clone());
        found
    }

    pub fn linker(&mut self) -> Option<PathBuf> {
        if self.lld.is_none() {
            let out = |args: &[&str]| {
                Command::new("rustc")
                    .args(args)
                    .output()
                    .ok()
                    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            };
            let sysroot = out(&["--print", "sysroot"])?;
            let host = out(&["-vV"])?
                .lines()
                .find_map(|l| l.strip_prefix("host: ").map(str::to_string))?;
            let lld = Path::new(sysroot.trim()).join("lib/rustlib").join(host).join("bin/rust-lld");
            lld.is_file().then(|| self.lld = Some(lld))?;
        }
        self.lld.clone()
    }

    /// Builds one route as a side module and adds it to the manifest the page reads. The route
    /// crate is compiled again as cargo compiled it, but position independent, so the module
    /// refers to the app's own code (`std` included) by name instead of carrying a copy
    pub fn build_side(
        &mut self,
        leaf: &Leaf,
        rec: &Recorded,
        dist: &Path,
        kill: &KillGroup,
        on: &mut dyn FnMut(&Parsed),
    ) -> Result<(), SideError> {
        let fallback = |why: &str| SideError::Fallback(why.to_string());
        let lld = self.linker().ok_or_else(|| fallback("rust-lld not found"))?;
        let _turn = SIDE.lock().unwrap_or_else(|e| e.into_inner());
        let work = self.dev_dir.join("dyn-tmp").join(&leaf.dir);
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).map_err(|e| fallback(&e.to_string()))?;
        let incr = self.dev_dir.join("dyn-incr").join(&leaf.dir);
        let prof = std::env::var_os("YAWN_PROFILE").is_some();
        let t0 = std::time::Instant::now();
        let dep_dirs = collect_dep_dirs(std::iter::once(rec.argv.as_slice()));
        match super::patch::wasm_patch(&self.root, &self.dev_dir, leaf, rec, kill, on) {
            Ok(rlib) => match self.finish_side(
                leaf,
                &rlib,
                &dep_dirs,
                SideEnv { dist, work: &work, lld: &lld, t0 },
            ) {
                Ok(()) => return Ok(()),
                Err(SideError::Fallback(why)) => {
                    if prof {
                        huss_core::profile::push(format!(
                            "SIDE-PROF wasm patch link skipped: {why}"
                        ));
                    }
                    let _ = std::fs::remove_dir_all(&work);
                    std::fs::create_dir_all(&work).map_err(|e| fallback(&e.to_string()))?;
                }
                Err(e) => return Err(e),
            },
            Err(SideError::Fallback(why)) if prof => {
                huss_core::profile::push(format!("SIDE-PROF wasm patch skipped: {why}"))
            }
            Err(_) => {}
        }
        let argv = side_argv(rec, &work, &incr);
        let ok = replay::run_recorded(&argv, &rec.env, &rec.cwd, kill, on)
            .map_err(|e| fallback(&e.to_string()))?;
        if prof {
            huss_core::profile::push(format!("SIDE-PROF {} rustc {:?}", leaf.dir, t0.elapsed()));
        }
        if !ok {
            return Err(SideError::Failed);
        }
        let rlib = std::fs::read_dir(&work)
            .ok()
            .and_then(|rd| {
                rd.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "rlib"))
            })
            .ok_or_else(|| fallback("rustc produced no library"))?;
        self.finish_side(leaf, &rlib, &dep_dirs, SideEnv { dist, work: &work, lld: &lld, t0 })
    }

    /// Tries a body-only micro-patch for `leaf` against the active overlay's `.rmeta` files so a
    /// body edit after a signature change does not have to rebuild the whole overlay chain.
    pub fn build_side_patch_overlaid(
        &mut self,
        leaf: &Leaf,
        rec: &Recorded,
        dist: &Path,
        kill: &KillGroup,
        on: &mut dyn FnMut(&Parsed),
    ) -> Result<(), SideError> {
        let fallback = |why: &str| SideError::Fallback(why.to_string());
        let lld = self.linker().ok_or_else(|| fallback("rust-lld not found"))?;
        let _turn = SIDE.lock().unwrap_or_else(|e| e.into_inner());
        let work = self.dev_dir.join("dyn-tmp").join(&leaf.dir);
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).map_err(|e| fallback(&e.to_string()))?;
        let t0 = std::time::Instant::now();
        let dep_dirs = collect_dep_dirs(std::iter::once(rec.argv.as_slice()));
        let overlay = self.overlay.clone();
        let rlib = super::patch::wasm_patch_with_overlay(
            &self.root,
            &self.dev_dir,
            leaf,
            rec,
            &overlay,
            kill,
            on,
        )?;
        let krate = super::overlay::crate_name(&leaf.package);
        let mut parts = vec![(rlib, false)];
        if let Some(ov_rlib) = overlay.rlib(&krate) {
            parts.push((ov_rlib, true));
        }
        self.finish_modules(
            &leaf.dir,
            &parts,
            &dep_dirs,
            SideEnv { dist, work: &work, lld: &lld, t0 },
        )
    }

    /// The linking half of [`build_side`](Self::build_side): the module the page loads, made of the
    /// objects of the library
    fn finish_side(
        &mut self,
        leaf: &Leaf,
        rlib: &Path,
        dep_dirs: &[PathBuf],
        env: SideEnv,
    ) -> Result<(), SideError> {
        self.finish_modules(&leaf.dir, &[(rlib.to_path_buf(), false)], dep_dirs, env)
    }

    /// The module of one or more libraries: the objects of those flagged `false` go in whole, those of
    /// the others only as far as something needs them
    fn finish_modules(
        &mut self,
        key: &str,
        parts: &[(PathBuf, bool)],
        dep_dirs: &[PathBuf],
        env: SideEnv,
    ) -> Result<(), SideError> {
        let SideEnv { dist, work, lld, t0 } = env;
        let fallback = |why: &str| SideError::Fallback(why.to_string());
        let prof = std::env::var_os("YAWN_PROFILE").is_some();
        let mut objects = Vec::new();
        let mut lazy = Vec::new();
        for (n, (rlib, lazily)) in parts.iter().enumerate() {
            let data = std::fs::read(rlib).map_err(|e| fallback(&e.to_string()))?;
            for (i, (name, body)) in ar_objects(&data).into_iter().enumerate() {
                let path = work.join(format!("{n}-{i}-{}", name.replace('/', "_")));
                let body = wasm_unshare(body).map_err(|e| fallback(&e))?;
                std::fs::write(&path, body).map_err(|e| fallback(&e.to_string()))?;
                if *lazily { lazy.push(path) } else { objects.push(path) }
            }
        }
        if objects.is_empty() {
            return Err(fallback("the route library has no object code"));
        }
        if prof {
            huss_core::profile::push(format!(
                "SIDE-PROF {} unshare {:?} objects {}",
                key,
                t0.elapsed(),
                objects.len()
            ));
        }
        self.version += 1;
        let file = format!("{}.{}.wasm", key, self.version);
        let out = work.join("side.wasm");
        let main: BTreeSet<String> = std::fs::read(dist.join("pkg").join("app_bg.wasm"))
            .ok()
            .and_then(|b| wasm_exports(&b))
            .unwrap_or_default()
            .into_iter()
            .collect();
        let glue = std::fs::read_to_string(dist.join("pkg").join("app.js")).unwrap_or_default();
        const SHARED: [&str; 5] = [
            "memory",
            "__indirect_function_table",
            "__stack_pointer",
            "__memory_base",
            "__table_base",
        ];
        let mut pulled_rlibs: BTreeSet<PathBuf> = BTreeSet::new();
        let mut extra_idx: usize = 0;
        let mut bytes = Vec::new();
        let mut own = BTreeSet::new();
        for attempt in 0..4 {
            let status = Command::new(lld)
                .args([
                    "-flavor",
                    "wasm",
                    "-shared",
                    "--experimental-pic",
                    "--unresolved-symbols=import-dynamic",
                    "--no-entry",
                    "--export-dynamic",
                    "-o",
                ])
                .arg(&out)
                .args(&objects)
                .args(if lazy.is_empty() {
                    vec![]
                } else {
                    vec![std::ffi::OsString::from("--start-lib")]
                })
                .args(&lazy)
                .args(if lazy.is_empty() {
                    vec![]
                } else {
                    vec![std::ffi::OsString::from("--end-lib")]
                })
                .output()
                .map_err(|e| fallback(&e.to_string()))?;
            if !status.status.success() {
                let _ = std::fs::remove_dir_all(work);
                return Err(fallback(&String::from_utf8_lossy(&status.stderr)));
            }
            if prof && attempt == 0 {
                huss_core::profile::push(format!("SIDE-PROF {} lld {:?}", key, t0.elapsed()));
            }
            bytes = std::fs::read(&out).map_err(|e| fallback(&e.to_string()))?;
            let imports = wasm_imports(&bytes).ok_or_else(|| fallback("unreadable side module"))?;
            own = wasm_exports(&bytes).unwrap_or_default().into_iter().collect();
            let mut missing = Vec::new();
            for (m, n) in &imports {
                if m == "env" && SHARED.contains(&n.as_str()) {
                    continue;
                }
                // what wasm-bindgen reads the types of the app with; nothing calls it at run time
                if m == "__wbindgen_placeholder__"
                    && (matches!(
                        n.as_str(),
                        "__wbindgen_describe" | "__wbindgen_describe_generic_import"
                    ) || glue.contains(&format!("{n}: function")))
                {
                    continue;
                }
                let in_other_side =
                    self.side_exports.iter().any(|(k, ex)| k != key && ex.contains(n));
                if m == "GOT.func" || m == "GOT.mem" {
                    if own.contains(n) || main.contains(n) || in_other_side {
                        continue;
                    }
                } else if m == "env" && (main.contains(n) || in_other_side) {
                    continue;
                }
                missing.push((m.clone(), n.clone()));
            }
            if missing.is_empty() {
                break;
            }
            // Record learned symbols so future full builds export them too.
            for (_, n) in &missing {
                self.learned.insert(n.clone());
            }
            let stamp = self.learned_stamp();
            let mut text: Vec<&str> = vec![stamp.as_str()];
            text.extend(self.learned.iter().map(String::as_str));
            let _ = std::fs::write(self.dev_dir.join("learned.txt"), text.join("\n"));

            let needed: BTreeSet<String> = missing
                .iter()
                .filter(|(m, _)| matches!(m.as_str(), "env" | "GOT.func" | "GOT.mem"))
                .map(|(_, n)| n.clone())
                .collect();
            let added = if attempt < 3 && !needed.is_empty() && needed.len() == missing.len() {
                pull_dep_objects(&needed, dep_dirs, work, &mut pulled_rlibs, &mut extra_idx)
            } else {
                Vec::new()
            };
            if added.is_empty() {
                let _ = std::fs::remove_dir_all(work);
                let (m, n) = &missing[0];
                return Err(fallback(&format!("the app does not export `{m}.{n}`")));
            }
            lazy.extend(added);
        }
        let _ = std::fs::remove_dir_all(work);
        if prof {
            huss_core::profile::push(format!("SIDE-PROF {} checks {:?}", key, t0.elapsed()));
        }
        self.side_exports.insert(key.to_string(), own);
        let dir = self.dyn_dir(dist);
        std::fs::create_dir_all(&dir).map_err(|e| fallback(&e.to_string()))?;
        std::fs::write(dir.join(&file), &bytes).map_err(|e| fallback(&e.to_string()))?;
        let manifest = dir.join("manifest.json");
        let mut modules: Vec<(String, String)> = std::fs::read_to_string(&manifest)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| {
                v.get("modules")?.as_array().map(|a| {
                    a.iter()
                        .filter_map(|m| {
                            Some((
                                m.get("route")?.as_str()?.to_string(),
                                m.get("url")?.as_str()?.to_string(),
                            ))
                        })
                        .collect()
                })
            })
            .unwrap_or_default();
        for (route, url) in &modules {
            if route == key && *url != file {
                let _ = std::fs::remove_file(dir.join(url));
            }
        }
        modules.retain(|(route, _)| route != key);
        modules.push((key.to_string(), file));
        let json = serde_json::json!({
            "modules": modules.iter().map(|(r, u)| serde_json::json!({"route": r, "url": u})).collect::<Vec<_>>()
        });
        std::fs::write(&manifest, json.to_string()).map_err(|e| fallback(&e.to_string()))?;
        Ok(())
    }

    /// The link argument that makes the app module export what route crates refer to
    pub fn link_arg(&self) -> String {
        format!("-Clink-arg=@{}", self.rsp().display())
    }

    fn rsp(&self) -> PathBuf {
        self.dev_dir.join("exports.rsp")
    }

    /// After the app was built: makes it export every symbol the crates' side modules import. When
    /// that list changed the app's last rustc step runs again with it. `Ok(true)` when it did
    pub fn refresh_exports(
        &mut self,
        out_dir_of: &mut dyn FnMut(&str) -> Option<PathBuf>,
        root: Option<Recorded>,
        wasm: &Path,
        kill: &KillGroup,
    ) -> std::io::Result<bool> {
        let leaves = self.crates();
        let mut wanted = self.scan_all_imports(&leaves, out_dir_of, false)?;
        let routes = yawn_rsx::manifest::member_package(
            &yawn_rsx::manifest::package_name(&self.root).unwrap_or_else(|| "app".into()),
            "routes_",
        )
        .replace('-', "_");
        wanted.extend(self.learned.iter().cloned());
        let project: Vec<String> = leaves.iter().map(|l| l.package.replace('-', "_")).collect();
        let (runtime, soft_deps) = self.runtime_symbols(out_dir_of, &project);
        wanted.extend(runtime.iter().cloned());
        wanted.extend(soft_deps.iter().cloned());
        wanted.extend(self.failure_symbols());
        wanted.retain(|n| !n.contains(&routes) || self.learned.contains(n));
        wanted.retain(|n| !n.starts_with("__yawn_pub_"));
        wanted.retain(|n| {
            !matches!(
                n.as_str(),
                "__stack_pointer"
                    | "__memory_base"
                    | "__table_base"
                    | "__indirect_function_table"
                    | "__heap_base"
                    | "__heap_end"
                    | "__linear_memory"
                    | "__tls_base"
            )
        });
        if wanted == self.exports {
            return Ok(false);
        }
        let Some(root) = root else { return Ok(false) };
        std::fs::write(self.rsp(), export_args(&wanted, &runtime, &soft_deps, &self.learned))?;
        let mut why: Vec<String> = Vec::new();
        let mut ok = false;
        // the linker names the symbols it cannot export (a few at a time): they are left out, and
        // the rest is tried again, before the guess is given up altogether
        for _ in 0..12 {
            why.clear();
            ok = replay::run_recorded(&root.argv, &root.env, &root.cwd, kill, &mut |p| match p {
                Parsed::Diagnostic(_) | Parsed::Other(_) if why.len() < 3 => {
                    why.push(format!("{p:?}").chars().take(6000).collect())
                }
                _ => {}
            })?;
            if ok || (runtime.is_empty() && soft_deps.is_empty()) {
                break;
            }
            let missing = unexportable(&why.join("\n"));
            let before = wanted.len();
            wanted.retain(|n| {
                !(missing.contains(n) && (runtime.contains(n) || soft_deps.contains(n)))
            });
            if wanted.len() == before {
                break;
            }
            std::fs::write(self.rsp(), export_args(&wanted, &runtime, &soft_deps, &self.learned))?;
        }
        if !ok && (!runtime.is_empty() || !soft_deps.is_empty()) {
            let _ = std::fs::write(self.dev_dir.join("runtime-exports.log"), why.join("\n\n"));
            self.notes.push(format!(
                "linking the app with {} extra exports failed, so only what is needed is exported (every new symbol will cost a full build once); the reason is in {}",
                runtime.len() + soft_deps.len(),
                self.dev_dir.join("runtime-exports.log").display()
            ));
            // the guess about what an edit may need was wrong somewhere: keep to what is known
            wanted.retain(|n| {
                (!runtime.contains(n) && !soft_deps.contains(n)) || self.learned.contains(n)
            });
            std::fs::write(self.rsp(), export_args(&wanted, &runtime, &soft_deps, &self.learned))?;
            self.runtime_off = true;
            ok = replay::run_recorded(&root.argv, &root.env, &root.cwd, kill, &mut |_| {})?;
        }
        if !ok {
            return Ok(false);
        }
        let name = wasm.file_name().ok_or_else(|| std::io::Error::other("no file name"))?;
        relink_copy(&root.out_dir.join(name), wasm)?;
        self.exports = wanted;
        self.save_exports_stamp();
        Ok(true)
    }

    /// The functions of the `yawn` crates the app is built from. A side module made from an edit can
    /// call one the app itself never does (the first `{x}` in a text calls the formatter), and the
    /// linker leaves out what nothing calls, so each of them would cost a full build once. The app
    /// exports them all from the start: it only weighs more, and only while developing.
    fn runtime_symbols(
        &mut self,
        out_dir_of: &mut dyn FnMut(&str) -> Option<PathBuf>,
        project: &[String],
    ) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut out = BTreeSet::new();
        let mut soft_deps = BTreeSet::new();
        if self.runtime_off || std::env::var_os("YAWN_NO_RUNTIME_EXPORTS").is_some() {
            return (out, soft_deps);
        }
        out.extend(self.std_symbols());
        let yawn = [
            "yawn_web",
            "huss_runtime",
            "yawn_kit",
            "yawn_reactivity",
            "yawn_router",
            "wasm_bindgen",
        ];
        // the crates of the project too: a generic function a crate of it instantiated (the first
        // `signal("1")` of a text) is shared with the ones above it, which then import it from the
        // app, where nothing calls it as long as no code of the app uses that instantiation
        let build_root: Option<PathBuf> = project.iter().find_map(|k| {
            let dir = out_dir_of(k)?;
            let build = dir.ancestors().nth(3)?;
            (build.file_name()? == "build").then(|| build.to_path_buf())
        });
        let mut rlibs: Vec<(std::time::SystemTime, u64, PathBuf, bool)> = Vec::new();
        let mut seen_rlib: BTreeSet<PathBuf> = BTreeSet::new();
        for krate in yawn.iter().copied().chain(project.iter().map(String::as_str)) {
            // the library of the `yawn-web` package is called `yawn`, and the build knows it by
            // either name
            let lib = if krate == "yawn_web" { "yawn" } else { krate };
            let prefix = format!("lib{lib}-");
            let mut newest = None;
            // whether the crate is in the build at all: `yawn_kit` is optional, and an app without
            // it has nothing missing
            let mut built = false;
            for key in [krate, lib] {
                let Some(dir) = out_dir_of(key) else { continue };
                built = true;
                let Ok(rd) = std::fs::read_dir(&dir) else { continue };
                newest = rd
                    .flatten()
                    .filter(|e| {
                        let n = e.file_name().to_string_lossy().into_owned();
                        n.starts_with(&prefix) && n.ends_with(".rlib")
                    })
                    .filter_map(|e| {
                        let m = e.metadata().ok()?;
                        Some((m.modified().ok()?, m.len(), e.path()))
                    })
                    .max();
                if newest.is_some() {
                    break;
                }
            }
            if newest.is_none()
                && yawn.contains(&krate)
                && let Some(build) = &build_root
            {
                // the build does not record the commands of the libraries it takes from elsewhere,
                // but each of them has a directory next to the ones of the project
                let pkg = krate.replace('_', "-");
                if let Ok(rd) = std::fs::read_dir(build.join(&pkg)) {
                    built = true;
                    newest = rd
                        .flatten()
                        .filter_map(|v| std::fs::read_dir(v.path().join("out")).ok())
                        .flat_map(|files| files.flatten())
                        .filter(|e| {
                            let n = e.file_name().to_string_lossy().into_owned();
                            n.starts_with(&prefix) && n.ends_with(".rlib")
                        })
                        .filter_map(|e| {
                            let m = e.metadata().ok()?;
                            Some((m.modified().ok()?, m.len(), e.path()))
                        })
                        .max();
                }
            }
            match newest {
                Some(entry) => {
                    if seen_rlib.insert(entry.2.clone()) {
                        rlibs.push((entry.0, entry.1, entry.2, false));
                    }
                }
                None => {
                    if built && yawn.contains(&krate) {
                        self.notes.push(format!(
                            "no library of `{lib}` was found among the finished crates, so what it defines is not exported ahead"
                        ));
                    }
                }
            }
        }
        // Also scan all other WASM dependency crates in `build_root` (e.g. serde_json,
        // fluent_bundle, type_map, itoa, hashbrown) so side modules can call any function from
        // them on the very first edit without needing a one-time full build to "learn" it.
        if let Some(build) = &build_root
            && let Ok(pkgs) = std::fs::read_dir(build)
        {
            for pkg_entry in pkgs.flatten() {
                let pkg_name = pkg_entry.file_name().to_string_lossy().into_owned();
                if matches!(pkg_name.as_str(), "web-sys" | "js-sys")
                    || pkg_name.contains("-routes_")
                {
                    continue;
                }
                let Ok(versions) = std::fs::read_dir(pkg_entry.path()) else { continue };
                let newest = versions
                    .flatten()
                    .filter_map(|v| std::fs::read_dir(v.path().join("out")).ok())
                    .flat_map(|files| files.flatten())
                    .filter(|e| {
                        let n = e.file_name().to_string_lossy().into_owned();
                        n.starts_with("lib") && n.ends_with(".rlib")
                    })
                    .filter_map(|e| {
                        let m = e.metadata().ok()?;
                        Some((m.modified().ok()?, m.len(), e.path()))
                    })
                    .max();
                if let Some(entry) = newest
                    && seen_rlib.insert(entry.2.clone())
                {
                    rlibs.push((entry.0, entry.1, entry.2, true));
                }
            }
        }
        let mut to_scan: Vec<(std::time::SystemTime, u64, PathBuf, bool)> = Vec::new();
        for (mtime, len, rlib, is_dep) in rlibs {
            if let Some((stamp, set)) = self.runtime_seen.get(&rlib)
                && *stamp == (mtime, len)
            {
                if is_dep {
                    soft_deps.extend(set.iter().cloned());
                } else {
                    out.extend(set.iter().cloned());
                }
            } else {
                to_scan.push((mtime, len, rlib, is_dep));
            }
        }
        if !to_scan.is_empty() {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .min(to_scan.len());
            let next = std::sync::atomic::AtomicUsize::new(0);
            let results: std::sync::Mutex<
                Vec<(PathBuf, (std::time::SystemTime, u64), BTreeSet<String>, bool)>,
            > = std::sync::Mutex::new(Vec::with_capacity(to_scan.len()));
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| {
                        let mut local = Vec::new();
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some((mtime, len, rlib, is_dep)) = to_scan.get(i) else { break };
                            let Ok(data) = std::fs::read(rlib) else { continue };
                            let mut set = BTreeSet::new();
                            for (_, obj) in ar_objects(&data) {
                                if let Some(scan) = wasm_scan(obj) {
                                    set.extend(
                                        scan.defined.into_iter().filter(|n| n.starts_with("_R")),
                                    );
                                }
                            }
                            local.push((rlib.clone(), (*mtime, *len), set, *is_dep));
                        }
                        results.lock().unwrap_or_else(|e| e.into_inner()).extend(local);
                    });
                }
            });
            for (rlib, stamp, set, is_dep) in
                results.into_inner().unwrap_or_else(|e| e.into_inner())
            {
                if is_dep {
                    soft_deps.extend(set.iter().cloned());
                } else {
                    out.extend(set.iter().cloned());
                }
                self.runtime_seen.insert(rlib, (stamp, set));
            }
        }
        (out, soft_deps)
    }

    /// What the standard library of the wasm target defines that an edit may need first: the
    /// allocator entry points (`__rust_alloc_zeroed`) and the out of line code of `core` and `alloc`
    fn std_symbols(&mut self) -> BTreeSet<String> {
        if let Some((_, set)) = self.runtime_seen.get(Path::new("<std>")) {
            return set.clone();
        }
        let mut set = BTreeSet::new();
        let dir = Command::new("rustc")
            .args(["--print", "target-libdir", "--target", "wasm32-unknown-unknown"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()));
        if let Some(dir) = dir
            && let Ok(rd) = std::fs::read_dir(dir)
        {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                let std_crate = [
                    "libstd-",
                    "liballoc-",
                    "libcore-",
                    "libhashbrown-",
                    "libcompiler_builtins-",
                    "libpanic_abort-",
                    "libdlmalloc-",
                    "libmemchr-",
                    "libcfg_if-",
                ]
                .iter()
                .any(|p| n.starts_with(p));
                if !(std_crate && n.ends_with(".rlib")) {
                    continue;
                }
                let Ok(data) = std::fs::read(e.path()) else { continue };
                for (_, obj) in ar_objects(&data) {
                    if let Some(scan) = wasm_scan(obj) {
                        // the allocator entry points are written by rustc when it links the app: the
                        // libraries only ask for them
                        set.extend(
                            scan.undefined.iter().filter(|n| n.contains("___rustc")).cloned(),
                        );
                        set.extend(
                            scan.defined
                                .into_iter()
                                .filter(|n| n.starts_with("_R") || n.starts_with("__rust_")),
                        );
                    }
                }
            }
        }
        // the library only asks for the entry points it calls itself; an edit may call any of them
        let shim: Option<String> = set
            .iter()
            .find_map(|n| n.find("7___rustc").map(|at| n[..at + "7___rustc".len()].to_string()));
        if let Some(shim) = shim {
            for name in [
                "__rust_alloc",
                "__rust_dealloc",
                "__rust_realloc",
                "__rust_alloc_zeroed",
                "__rdl_alloc",
                "__rdl_dealloc",
                "__rdl_realloc",
                "__rdl_alloc_zeroed",
            ] {
                // an identifier that starts with an underscore is written after one more `_`
                set.insert(format!("{shim}{}_{name}", name.len()));
            }
        }
        self.runtime_seen
            .insert(PathBuf::from("<std>"), ((std::time::SystemTime::UNIX_EPOCH, 0), set.clone()));
        set
    }

    /// The same for the server binary: the symbols the route libraries take from it
    pub fn refresh_server_exports(
        &mut self,
        out_dir_of: &mut dyn FnMut(&str) -> Option<PathBuf>,
        bin: Option<Recorded>,
        exe: &Path,
        kill: &KillGroup,
    ) -> std::io::Result<bool> {
        if !cfg!(target_os = "linux") {
            return Ok(false);
        }
        self.native.set_app_exe(exe);
        let leaves = self.crates();
        let mut wanted = self.scan_all_imports(&leaves, out_dir_of, true)?;
        // Export every writable/TLS variable defined in the server binary (~a few hundred
        // symbols total, vs ~240k functions). Functions and rodata constants are already
        // stubbed by huss without being in .dynsym, while mutable/TLS variables cannot be
        // stubbed and must be resolved via .dynsym.
        if let Some(vars) = huss_core::elf::elf_writable_vars(exe) {
            wanted.extend(vars);
        }
        if wanted == self.server_exports {
            return Ok(false);
        }
        let Some(bin) = bin else { return Ok(false) };
        let mut text = String::from("{\n__yawn_dynamic;\n");
        for n in &wanted {
            text.push_str(n);
            text.push_str(";\n");
        }
        text.push_str("};\n");
        std::fs::write(self.dynamic_list(), text)?;
        let ok = replay::run_recorded(&bin.argv, &bin.env, &bin.cwd, kill, &mut |_| {})?;
        if !ok {
            return Ok(false);
        }
        let name = exe.file_name().ok_or_else(|| std::io::Error::other("no file name"))?;
        let mut linked = bin.out_dir.join(name);
        if !linked.exists() {
            linked = bin.out_dir.join(name.to_string_lossy().replace('-', "_"));
        }
        relink_copy(&linked, exe)?;
        self.server_exports = wanted;
        self.save_exports_stamp();
        Ok(true)
    }

    /// Whether the crate has statics a library of its own could not share with the server
    pub fn native_blocked(&self, dir: &str) -> bool {
        self.blocked.contains(dir)
    }

    fn dynamic_list(&self) -> PathBuf {
        self.dev_dir.join("server-dynamic.list")
    }

    /// What the server binary is linked with so route libraries can resolve against it
    pub fn server_link_arg(&self) -> Option<String> {
        if !cfg!(unix) {
            return None;
        }
        Some(if cfg!(target_os = "macos") {
            "-Clink-arg=-Wl,-export_dynamic".to_string()
        } else {
            format!("-Clink-arg=-Wl,--dynamic-list={}", self.dynamic_list().display())
        })
    }

    /// Scans the newest `.rlib` of every crate in `leaves` in parallel, reading each `deps`
    /// directory once and caching results by `(mtime, len)`
    fn scan_all_imports(
        &mut self,
        leaves: &[Leaf],
        out_dir_of: &mut dyn FnMut(&str) -> Option<PathBuf>,
        elf: bool,
    ) -> std::io::Result<BTreeSet<String>> {
        use std::collections::HashMap;
        use std::time::SystemTime;

        let mut wanted = BTreeSet::new();
        let mut by_dir: HashMap<PathBuf, Vec<(String, String)>> = HashMap::new();
        for leaf in leaves {
            let krate = leaf.package.replace('-', "_");
            let Some(dir) = out_dir_of(&krate) else { continue };
            by_dir.entry(dir).or_default().push((krate, leaf.dir.clone()));
        }

        let mut to_scan: Vec<(PathBuf, (SystemTime, u64), String)> = Vec::new();
        for (dir, crates) in by_dir {
            let mut newest: HashMap<String, (SystemTime, u64, PathBuf)> = HashMap::new();
            for e in std::fs::read_dir(&dir)?.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                let Some(rest) = n.strip_prefix("lib").and_then(|s| s.strip_suffix(".rlib")) else {
                    continue;
                };
                let Some((krate, _)) = rest.rsplit_once('-') else { continue };
                let Ok(m) = e.metadata() else { continue };
                let Ok(mtime) = m.modified() else { continue };
                let entry = (mtime, m.len(), e.path());
                match newest.get_mut(krate) {
                    Some(prev) if entry > *prev => *prev = entry,
                    None => {
                        newest.insert(krate.to_string(), entry);
                    }
                    _ => {}
                }
            }
            for (krate, leaf_dir) in crates {
                let Some((mtime, len, rlib)) = newest.get(&krate).cloned() else { continue };
                if let Some((stamp, set)) = self.seen.get(&rlib)
                    && *stamp == (mtime, len)
                {
                    wanted.extend(set.iter().cloned());
                } else {
                    to_scan.push((rlib, (mtime, len), leaf_dir));
                }
            }
        }

        if to_scan.is_empty() {
            return Ok(wanted);
        }

        let workers =
            std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(to_scan.len());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let results: std::sync::Mutex<
            Vec<(PathBuf, (SystemTime, u64), BTreeSet<String>, Option<String>)>,
        > = std::sync::Mutex::new(Vec::with_capacity(to_scan.len()));
        let err: std::sync::Mutex<Option<std::io::Error>> = std::sync::Mutex::new(None);

        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some((rlib, stamp, leaf_dir)) = to_scan.get(i) else { break };
                        let (mut defined, mut undefined, mut writable) =
                            (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
                        let mut blocked = None;
                        let read = huss_core::elf::ar_each_object(rlib, |_, obj| {
                            let scan = if elf { elf_scan(obj) } else { wasm_scan(obj) };
                            if let Some(scan) = scan {
                                if elf && scan.unshareable {
                                    if std::env::var_os("YAWN_PROFILE").is_some() {
                                        huss_core::profile::push(format!(
                                            "BLOCKED {leaf_dir} {:?}",
                                            scan.reasons.iter().take(3).collect::<Vec<_>>()
                                        ));
                                    }
                                    blocked = Some(leaf_dir.clone());
                                }
                                defined.extend(scan.defined);
                                undefined.extend(scan.undefined);
                                writable.extend(scan.writable);
                            }
                        });
                        if let Err(e) = read {
                            let mut g = err.lock().unwrap_or_else(|x| x.into_inner());
                            if g.is_none() {
                                *g = Some(e);
                            }
                            return;
                        }
                        let mut set: BTreeSet<String> =
                            undefined.difference(&defined).cloned().collect();
                        set.extend(writable);
                        local.push((rlib.clone(), *stamp, set, blocked));
                    }
                    results.lock().unwrap_or_else(|e| e.into_inner()).extend(local);
                });
            }
        });

        if let Some(e) = err.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(e);
        }
        for (rlib, stamp, set, blocked) in results.into_inner().unwrap_or_else(|e| e.into_inner()) {
            if let Some(dir) = blocked {
                self.blocked.insert(dir);
            }
            wanted.extend(set.iter().cloned());
            self.seen.insert(rlib, (stamp, set));
        }
        Ok(wanted)
    }
}

fn relink_copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    if !src.exists() {
        return Err(std::io::Error::other(format!("{} was not built", src.display())));
    }
    let _ = std::fs::remove_file(dst);
    std::fs::hard_link(src, dst).or_else(|_| std::fs::copy(src, dst).map(|_| ()))
}

struct Reader<'a> {
    d: &'a [u8],
    i: usize,
}

impl<'a> Reader<'a> {
    fn u32(&mut self) -> Option<u32> {
        let (mut r, mut s) = (0u32, 0);
        loop {
            let b = *self.d.get(self.i)?;
            self.i += 1;
            r |= ((b & 0x7f) as u32).checked_shl(s).unwrap_or(0);
            s += 7;
            if b & 0x80 == 0 {
                return Some(r);
            }
        }
    }
    fn u8(&mut self) -> Option<u8> {
        let b = *self.d.get(self.i)?;
        self.i += 1;
        Some(b)
    }
    fn name(&mut self) -> Option<String> {
        let l = self.u32()? as usize;
        let s = String::from_utf8_lossy(self.d.get(self.i..self.i + l)?).into_owned();
        self.i += l;
        Some(s)
    }
    fn limits(&mut self) -> Option<()> {
        let f = self.u32()?;
        self.u32()?;
        if f & 1 != 0 {
            self.u32()?;
        }
        Some(())
    }
}

/// `(id, body)` of each section of a wasm module
fn sections(d: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    let mut r = Reader { d, i: 8 };
    while r.i < d.len() {
        let Some(id) = r.u8() else { break };
        let Some(size) = r.u32() else { break };
        let Some(body) = d.get(r.i..r.i + size as usize) else { break };
        out.push((id, body));
        r.i += size as usize;
    }
    out
}

/// `(module, name, kind)` of every import of a wasm module
fn wasm_imports_kind(d: &[u8]) -> Option<Vec<(String, String, u8)>> {
    let mut out = Vec::new();
    for (id, body) in sections(d) {
        if id != 2 {
            continue;
        }
        let mut r = Reader { d: body, i: 0 };
        for _ in 0..r.u32()? {
            let module = r.name()?;
            let name = r.name()?;
            let kind = r.u8()?;
            match kind {
                0 | 4 => {
                    if kind == 4 {
                        r.u8()?;
                    }
                    r.u32()?;
                }
                1 => {
                    r.u8()?;
                    r.limits()?;
                }
                2 => r.limits()?,
                3 => {
                    r.u8()?;
                    r.u8()?;
                }
                _ => return None,
            }
            out.push((module, name, kind));
        }
    }
    Some(out)
}

fn wasm_imports(d: &[u8]) -> Option<Vec<(String, String)>> {
    Some(wasm_imports_kind(d)?.into_iter().map(|(m, n, _)| (m, n)).collect())
}

/// Whether a WASM object file is safe to link into a `--experimental-pic` side module: rejects
/// objects whose `reloc.CODE` section contains absolute non-PIC relocations (which `rust-lld`
/// rejects with `recompile with -fPIC`).
fn wasm_is_pic(d: &[u8]) -> bool {
    for (id, body) in sections(d) {
        if id != 0 {
            continue;
        }
        let mut r = Reader { d: body, i: 0 };
        let Some(name) = r.name() else { continue };
        if name != "reloc.CODE" {
            continue;
        }
        let Some(_) = r.u32() else { return false };
        let Some(count) = r.u32() else { return false };
        for _ in 0..count {
            let Some(kind) = r.u8() else { return false };
            let Some(_) = r.u32() else { return false };
            let Some(_) = r.u32() else { return false };
            // Non-PIC code relocations: R_WASM_TABLE_INDEX_SLEB(1), R_WASM_MEMORY_ADDR_LEB(3),
            // R_WASM_MEMORY_ADDR_SLEB(4), R_WASM_MEMORY_ADDR_SLEB64(14),
            // R_WASM_MEMORY_ADDR_LEB64(15), R_WASM_TABLE_INDEX_SLEB64(18).
            if matches!(kind, 1 | 3 | 4 | 14 | 15 | 18) {
                return false;
            }
            // Relocation types carrying a signed LEB128 addend.
            if matches!(kind, 3 | 4 | 5 | 8 | 9 | 10 | 14 | 15 | 16 | 17 | 19 | 24)
                && r.u32().is_none()
            {
                return false;
            }
        }
    }
    true
}

fn wasm_exports(d: &[u8]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for (id, body) in sections(d) {
        if id != 7 {
            continue;
        }
        let mut r = Reader { d: body, i: 0 };
        for _ in 0..r.u32()? {
            out.push(r.name()?);
            r.u8()?;
            r.u32()?;
        }
    }
    Some(out)
}

fn put_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn put_name(out: &mut Vec<u8>, name: &str) {
    put_u32(out, name.len() as u32);
    out.extend_from_slice(name.as_bytes());
}

/// Walks the symbol table of a relocatable wasm object. `rewrite` gets the new bytes of the module
/// with every mutable static turned into a reference to the app's copy
fn wasm_symbols(d: &[u8], rewrite: bool) -> Option<(Scan, Option<Vec<u8>>)> {
    let imports = wasm_imports_kind(d)?;
    let func_imports: Vec<&(String, String, u8)> = imports.iter().filter(|i| i.2 == 0).collect();
    let global_imports: Vec<&(String, String, u8)> = imports.iter().filter(|i| i.2 == 3).collect();
    let mut scan = Scan::default();
    let mut out = Vec::with_capacity(d.len());
    out.extend_from_slice(d.get(..8)?);
    let mut r = Reader { d, i: 8 };
    let mut changed = false;
    while r.i < d.len() {
        let start = r.i;
        let id = r.u8()?;
        let size = r.u32()? as usize;
        let body_at = r.i;
        let body = d.get(body_at..body_at + size)?;
        r.i = body_at + size;
        let mut replaced: Option<Vec<u8>> = None;
        if id == 0 {
            let mut b = Reader { d: body, i: 0 };
            if b.name()? == "linking" {
                let version = b.u32()?;
                let mut segments: Vec<String> = Vec::new();
                let mut rebuilt = Vec::new();
                put_name(&mut rebuilt, "linking");
                put_u32(&mut rebuilt, version);
                while b.i < body.len() {
                    let sub = b.u8()?;
                    let sub_size = b.u32()? as usize;
                    let sub_body = body.get(b.i..b.i + sub_size)?;
                    b.i += sub_size;
                    let mut new_body: Option<Vec<u8>> = None;
                    if sub == 5 {
                        let mut s = Reader { d: sub_body, i: 0 };
                        for _ in 0..s.u32()? {
                            segments.push(s.name()?);
                            s.u32()?;
                            s.u32()?;
                        }
                    } else if sub == 8 {
                        let mut s = Reader { d: sub_body, i: 0 };
                        let count = s.u32()?;
                        let mut table = Vec::new();
                        put_u32(&mut table, count);
                        for _ in 0..count {
                            let entry = s.i;
                            let kind = s.u8()?;
                            let flags = s.u32()?;
                            let is_undefined = flags & 0x10 != 0;
                            let explicit = flags & 0x40 != 0;
                            let local = flags & 3 == 2;
                            let mut name = None;
                            let mut unshare = false;
                            match kind {
                                1 => {
                                    let n = s.name()?;
                                    if !is_undefined {
                                        let seg = s.u32()? as usize;
                                        s.u32()?;
                                        s.u32()?;
                                        if segments.get(seg).is_some_and(|n| writable_segment(n)) {
                                            if local {
                                                scan.unshareable = true;
                                            } else {
                                                scan.writable.insert(n.clone());
                                                unshare = true;
                                            }
                                        }
                                    }
                                    name = Some((n, is_undefined));
                                }
                                3 => {
                                    s.u32()?;
                                }
                                _ => {
                                    let index = s.u32()? as usize;
                                    let written = if !is_undefined || explicit {
                                        Some(s.name()?)
                                    } else {
                                        None
                                    };
                                    let import = match kind {
                                        0 => func_imports.get(index),
                                        2 => global_imports.get(index),
                                        _ => None,
                                    };
                                    if !(is_undefined && import.is_some_and(|i| i.0 != "env"))
                                        && let Some(n) =
                                            written.or_else(|| import.map(|i| i.1.clone()))
                                    {
                                        name = Some((n, is_undefined));
                                    }
                                }
                            }
                            if let Some((n, undef)) = name {
                                if undef {
                                    scan.undefined.insert(n.clone())
                                } else if !local {
                                    // a local symbol can be neither exported nor referred to from
                                    // another object
                                    scan.defined.insert(n.clone())
                                } else {
                                    false
                                };
                                if unshare && rewrite {
                                    table.push(1);
                                    put_u32(&mut table, flags | 0x10);
                                    put_name(&mut table, &n);
                                    changed = true;
                                    continue;
                                }
                            }
                            table.extend_from_slice(&sub_body[entry..s.i]);
                        }
                        new_body = Some(table);
                    }
                    rebuilt.push(sub);
                    match &new_body {
                        Some(nb) => {
                            put_u32(&mut rebuilt, nb.len() as u32);
                            rebuilt.extend_from_slice(nb);
                        }
                        None => {
                            put_u32(&mut rebuilt, sub_size as u32);
                            rebuilt.extend_from_slice(sub_body);
                        }
                    }
                }
                replaced = Some(rebuilt);
            }
        }
        match replaced {
            Some(b) if rewrite => {
                out.push(id);
                put_u32(&mut out, b.len() as u32);
                out.extend_from_slice(&b);
            }
            _ => out.extend_from_slice(&d[start..r.i]),
        }
    }
    Some((scan, (rewrite && changed).then_some(out)))
}

/// The linker's arguments for the exports: what the edits are known to need is demanded, what was
/// only guessed is exported when something of that name is there
fn export_args(
    wanted: &BTreeSet<String>,
    runtime: &BTreeSet<String>,
    soft_deps: &BTreeSet<String>,
    learned: &BTreeSet<String>,
) -> String {
    let mut text = String::from("--export-table\n--growable-table\n");
    for n in wanted {
        // Extra dependency crates: export only if already linked into the app (no `--undefined`,
        // so wasm-ld still dead-code-strips unused functions and app_bg.wasm does not bloat).
        if soft_deps.contains(n)
            && !runtime.contains(n)
            && !learned.contains(n)
            && !n.contains("___rustc")
        {
            text.push_str(&format!("--export-if-defined={n}\n"));
            continue;
        }
        let _ = runtime.contains(n);
        text.push_str(&format!("--undefined={n}\n--export-if-defined={n}\n"));
    }
    text
}

/// The symbols the linker says it cannot export, in its own report
fn unexportable(report: &str) -> BTreeSet<String> {
    const MARK: &str = "symbol exported via --export not found: ";
    report
        .split(MARK)
        .skip(1)
        .map(|rest| {
            rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect::<String>()
        })
        .filter(|n| !n.is_empty())
        .collect()
}

fn wasm_scan(d: &[u8]) -> Option<Scan> {
    wasm_symbols(d, false).map(|(s, _)| s)
}

/// The object with its mutable statics left to the app; `Err` when one can't be
fn wasm_unshare(d: &[u8]) -> Result<Vec<u8>, String> {
    let (scan, out) = wasm_symbols(d, true).ok_or("unreadable object")?;
    if scan.unshareable {
        return Err("the crate has a private mutable static".into());
    }
    Ok(out.unwrap_or_else(|| d.to_vec()))
}

fn collect_dep_dirs<'a>(argvs: impl IntoIterator<Item = &'a [String]>) -> Vec<PathBuf> {
    let mut dirs = BTreeSet::new();
    for argv in argvs {
        for (i, a) in argv.iter().enumerate() {
            if let Some(rest) = a.strip_prefix("-L") {
                let spec = if rest.is_empty() {
                    argv.get(i + 1).map(String::as_str).unwrap_or("")
                } else {
                    rest
                };
                let path = spec
                    .strip_prefix("dependency=")
                    .or_else(|| spec.strip_prefix("all="))
                    .or_else(|| spec.strip_prefix("native="))
                    .unwrap_or(spec);
                if !path.is_empty() {
                    dirs.insert(PathBuf::from(path));
                }
            }
        }
    }
    if let Ok(out) = Command::new("rustc")
        .args(["--print", "target-libdir", "--target", "wasm32-unknown-unknown"])
        .output()
        && out.status.success()
    {
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !p.is_empty() {
            dirs.insert(PathBuf::from(p));
        }
    }
    dirs.into_iter().collect()
}

fn ar_symtab_matches(data: &[u8], needed: &BTreeSet<String>) -> bool {
    if !data.starts_with(b"!<arch>\n") || data.len() < 68 {
        return false;
    }
    let header = &data[8..68];
    let name = String::from_utf8_lossy(&header[..16]);
    if !name.trim_end().starts_with('/') {
        return false;
    }
    let size: usize = String::from_utf8_lossy(&header[48..58]).trim().parse().unwrap_or(0);
    let Some(body) = data.get(68..68 + size) else { return false };
    if body.len() < 4 {
        return false;
    }
    let count = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
    let names_start = 4 + count.saturating_mul(4);
    let Some(strings) = body.get(names_start..) else { return false };
    for sym in strings.split(|&b| b == 0) {
        if let Ok(s) = std::str::from_utf8(sym)
            && needed.contains(s)
        {
            return true;
        }
    }
    false
}

/// Pulls stateless `.o` members from dependency `.rlib`s that define symbols missing from `app_bg.wasm`.
fn pull_dep_objects(
    needed: &BTreeSet<String>,
    dep_dirs: &[PathBuf],
    work: &Path,
    pulled_rlibs: &mut BTreeSet<PathBuf>,
    extra_idx: &mut usize,
) -> Vec<PathBuf> {
    let mut remaining = needed.clone();
    let mut added = Vec::new();
    for dir in dep_dirs {
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        for entry in rd.flatten() {
            if remaining.is_empty() {
                return added;
            }
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "rlib") || pulled_rlibs.contains(&path) {
                continue;
            }
            if let Some(stem) = path.file_name().and_then(|n| n.to_str())
                && (stem.starts_with("libwasm_bindgen")
                    || stem.starts_with("libjs_sys")
                    || stem.starts_with("libweb_sys"))
            {
                continue;
            }
            let Ok(data) = std::fs::read(&path) else { continue };
            if !ar_symtab_matches(&data, &remaining) {
                continue;
            }
            pulled_rlibs.insert(path.clone());
            for (name, body) in ar_objects(&data) {
                let Some(scan) = wasm_scan(body) else { continue };
                if !scan.writable.is_empty() || scan.unshareable {
                    continue;
                }
                if !scan.defined.iter().any(|d| remaining.contains(d)) {
                    continue;
                }
                // Never pull objects that depend on wasm-bindgen JS glue (side modules are not
                // processed by wasm-bindgen-cli, so those imports would return 0 / corrupt JsValue)
                // or objects compiled without -fPIC (rust-lld --experimental-pic rejects them).
                if wasm_imports(body).is_some_and(|imps| {
                    imps.iter().any(|(m, _)| !matches!(m.as_str(), "env" | "GOT.func" | "GOT.mem"))
                }) || !wasm_is_pic(body)
                {
                    continue;
                }
                let Ok(unshared) = wasm_unshare(body) else { continue };
                for d in &scan.defined {
                    remaining.remove(d);
                }
                *extra_idx += 1;
                let obj = work.join(format!("dep-{extra_idx}-{}", name.replace('/', "_")));
                if std::fs::write(&obj, unshared).is_ok() {
                    added.push(obj);
                }
            }
        }
    }
    added
}

#[cfg(test)]
mod touched_tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_removed_or_changed_item_is_named() {
        let before = v(&["a1@Dupa", "b1@Hero", "c1@Dupa"]);
        let after = v(&["b1@Hero", "d1@Dupa1", "e1@Dupa1"]);
        let items = touched(Some(&before), Some(&after)).unwrap();
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["Dupa"]);
        assert!(touched(Some(&before), Some(&before)).unwrap().is_empty());
    }

    #[test]
    fn an_item_without_a_name_cannot_be_told_apart() {
        let before = v(&["a1@-"]);
        assert_eq!(touched(Some(&before), Some(&v(&[]))), None);
        assert_eq!(touched(None, Some(&before)), None);
    }
}
