//! The mirror of the project's plain modules that a dev build compiles instead of `src/`, with the
//! eligible functions made replaceable (see [`crate::hotfn`]).
//!
//! A module and everything under it is mirrored as a whole, or not at all when one of its files
//! can't be (see [`crate::hotfn::transform`]).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Where the mirror lives, relative to the generated code
pub const DIR: &str = "_src";

struct State {
    taint: Option<yawn_taint::rewrite::Taint>,
    root: PathBuf,
    /// Names a library's code apart from the application's (see `hotfn::set_tag`)
    tag: String,
    on: bool,
    trees: BTreeMap<PathBuf, Option<Vec<(PathBuf, String)>>>,
}

fn state() -> &'static Mutex<BTreeMap<PathBuf, State>> {
    static STATE: Mutex<BTreeMap<PathBuf, State>> = Mutex::new(BTreeMap::new());
    &STATE
}

type Cache = BTreeMap<PathBuf, (u64, Option<String>)>;

fn cache() -> &'static Mutex<Cache> {
    static CACHE: Mutex<Cache> = Mutex::new(BTreeMap::new());
    &CACHE
}

/// Whether the compile in progress for `root` makes a mirror
pub fn active(root: &Path) -> bool {
    state().lock().is_ok_and(|s| s.get(root).is_some_and(|s| s.on || s.taint.is_some()))
}

fn flags_for(root: &Path) -> (bool, Option<yawn_taint::rewrite::Taint>) {
    state()
        .lock()
        .ok()
        .and_then(|s| s.get(root).map(|s| (s.on, s.taint.clone())))
        .unwrap_or((false, None))
}

pub fn taint_signature(root: &Path) -> String {
    flags_for(root)
        .1
        .map(|t| t.crates.into_iter().collect::<Vec<_>>().join(","))
        .unwrap_or_default()
}

pub fn taint_state(root: &Path) -> u64 {
    taint_sig(&flags_for(root).1)
}

fn taint_text(
    taint: &Option<yawn_taint::rewrite::Taint>,
    text: &str,
    unit: &str,
) -> Option<String> {
    let t = taint.as_ref()?;
    let out = yawn_taint::rewrite::transform(text, t)?;
    for lift in &out.lifts {
        eprintln!("yawn: lift {unit}: {lift}");
    }
    (out.text != text).then_some(out.text)
}

fn taint_sig(taint: &Option<yawn_taint::rewrite::Taint>) -> u64 {
    taint.as_ref().map_or(0, |t| hash(&format!("{t:?}")))
}

/// Generated code, with what a mirror does to the statics of plain modules
pub fn generated(root: &Path, text: String, unit: &str) -> String {
    if !active(root) {
        return text;
    }
    let (hot, taint) = flags_for(root);
    let text = taint_text(&taint, &text, unit).unwrap_or(text);
    if !hot {
        return text;
    }
    let key = hash(&text);
    if let Ok(c) = cache().lock()
        && let Some((k, Some(out))) = c.get(Path::new(unit))
        && *k == key
    {
        return out.clone();
    }
    let dir = Path::new(unit)
        .strip_prefix("rsx")
        .ok()
        .and_then(Path::parent)
        .map(|d| root.join("src").join(d))
        .unwrap_or_else(|| root.join("src"));
    crate::hotfn::set_tag(&tag_for(root));
    crate::hotfn::PUBLICIZE.store(true, std::sync::atomic::Ordering::Relaxed);
    let out = publicize_wasm_thread_locals(
        crate::hotfn::transform(&text, &dir, unit)
            .map(crate::ext_impl::rewrite_bodies)
            .map(crate::ext_impl::quiet_wrappers)
            .or_else(|| crate::hotfn::statics_only(&text, unit))
            .unwrap_or(text),
    );
    if !unit.starts_with("rsx/")
        && let Ok(mut c) = cache().lock()
    {
        c.insert(PathBuf::from(unit), (key, Some(out.clone())));
    }
    out
}

pub fn enabled(root: &Path) -> bool {
    fs::read_to_string(root.join("Yawn.toml"))
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("dev")?.get("hot_fns")?.as_bool())
        .unwrap_or(true)
}

/// Whether public functions are replaced like private ones (`[dev] hot_pub`, on by default)
pub fn hot_pub(config: &Path) -> bool {
    fs::read_to_string(config.join("Yawn.toml"))
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("dev")?.get("hot_pub")?.as_bool())
        .unwrap_or(true)
}

/// Starts a compile of the project `root`: which modules get mirrored is decided again. The settings
/// are those of the application (`config`), also when `root` is one of its libraries
pub fn begin(root: &Path, on: bool, config: &Path) {
    let all = fs::read_to_string(config.join("Yawn.toml"))
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("dev")?.get("hot_async")?.as_bool())
        .unwrap_or(true);
    crate::hotfn::ASYNC_ALL.store(all, std::sync::atomic::Ordering::Relaxed);
    let hot_pub = fs::read_to_string(config.join("Yawn.toml"))
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("dev")?.get("hot_pub")?.as_bool())
        .unwrap_or(true);
    crate::hotfn::HOT_PUB.store(hot_pub, std::sync::atomic::Ordering::Relaxed);
    let lines = fs::read_to_string(config.join("Yawn.toml"))
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("dev")?.get("split_lines")?.as_integer())
        .map_or(2000, |n| n.max(0) as usize);
    crate::split_nodes::MAX_LINES.store(lines, std::sync::atomic::Ordering::Relaxed);
    let taint = yawn_taint::deps::taint_for(
        &fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default(),
        &fs::read_to_string(config.join("Yawn.toml")).unwrap_or_default(),
    )
    .map(|mut t| {
        t.force = yawn_taint::heal::load(config);
        if let Some(c) = t.client.as_mut() {
            c.force = yawn_taint::heal::load_client(config);
        }
        t
    });
    if let Ok(mut s) = state().lock() {
        s.insert(
            root.to_path_buf(),
            State {
                taint,
                root: root.to_path_buf(),
                tag: tag_of(root, config),
                on,
                trees: BTreeMap::new(),
            },
        );
    }
}

fn tag_of(root: &Path, config: &Path) -> String {
    if root == config {
        return String::new();
    }
    format!(
        "lib_{}",
        root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    )
}

fn tag_for(root: &Path) -> String {
    state().lock().ok().and_then(|s| s.get(root).map(|s| s.tag.clone())).unwrap_or_default()
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

fn mirrored(root: &Path, file: &Path) -> Option<PathBuf> {
    let rel = file.strip_prefix(root.join("src")).ok()?;
    Some(root.join(crate::project::OUT_DIR).join(DIR).join(rel))
}

fn hash(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(text, &mut h);
    std::hash::Hasher::finish(&h)
}

fn transformed(
    root: &Path,
    file: &Path,
    tag: &str,
    hot: bool,
    taint: &Option<yawn_taint::rewrite::Taint>,
) -> Option<String> {
    let original = fs::read_to_string(file).ok()?;
    let unit = file.strip_prefix(root.join("src")).ok()?.to_string_lossy().into_owned();
    let text = taint_text(taint, &original, &unit).unwrap_or_else(|| original.clone());
    let changed = text != original;
    let key = hash(&text) ^ taint_sig(taint) ^ (hot as u64);
    if let Ok(c) = cache().lock()
        && let Some((k, out)) = c.get(file)
        && *k == key
    {
        return out.clone();
    }
    crate::hotfn::set_tag(tag);
    crate::hotfn::PUBLICIZE.store(true, std::sync::atomic::Ordering::Relaxed);
    let out = if hot {
        crate::hotfn::transform(&text, file.parent()?, &unit)
            .map(crate::ext_impl::rewrite_bodies)
            .map(crate::ext_impl::quiet_wrappers)
            .map(publicize_wasm_thread_locals)
            .or_else(|| changed.then(|| text.clone()))
    } else {
        changed.then(|| text.clone())
    };
    let out = out.map(|t| absolute_includes(&t, file.parent().unwrap_or(file)));
    if let Ok(mut c) = cache().lock() {
        c.insert(file.to_path_buf(), (key, out.clone()));
    }
    out
}

fn absolute_includes(text: &str, dir: &Path) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = ["include_str!", "include_bytes!", "include!"]
        .iter()
        .filter_map(|m| rest.find(m).map(|i| (i, m.len())))
        .min_by_key(|(i, _)| *i)
    {
        let (i, len) = at;
        let (head, tail) = rest.split_at(i + len);
        out.push_str(head);
        let after = tail.trim_start();
        let Some(inner) = after.strip_prefix('(').map(str::trim_start) else {
            rest = tail;
            continue;
        };
        let inner = match inner.strip_prefix("concat!") {
            Some(c) => c.trim_start().strip_prefix('(').map_or(inner, str::trim_start),
            None => inner,
        };
        let Some(lit) = inner.strip_prefix('"') else {
            rest = tail;
            continue;
        };
        let Some(end) = lit.find('"') else {
            rest = tail;
            continue;
        };
        let path = &lit[..end];
        let skipped = tail.len() - inner.len();
        if Path::new(path).is_absolute() || path.contains('\\') {
            rest = tail;
            continue;
        }
        out.push_str(&tail[..skipped]);
        out.push('"');
        out.push_str(&dir.join(path).to_string_lossy());
        rest = &lit[end..];
    }
    out.push_str(rest);
    out
}

/// The file the generated code should name for the source file `file`: its mirror, or itself
pub fn redirect(file: &Path) -> PathBuf {
    let Ok(mut guard) = state().lock() else { return file.to_path_buf() };
    let Some(st) = guard
        .values_mut()
        .filter(|s| s.on || s.taint.is_some())
        .find(|s| file.starts_with(&s.root))
    else {
        return file.to_path_buf();
    };
    let root = st.root.clone();
    let tag = st.tag.clone();
    let (hot, taint) = (st.on, st.taint.clone());
    if file.strip_prefix(root.join("src")).is_err() {
        return file.to_path_buf();
    }
    let plain_mod = file.file_name().is_some_and(|n| n == "mod.rs");
    let (key, dir) = if plain_mod {
        let parent = file.parent().unwrap_or(file).to_path_buf();
        (parent.clone(), parent)
    } else {
        (file.to_path_buf(), file.with_extension(""))
    };
    if !st.trees.contains_key(&key) {
        let mut files = Vec::new();
        if !plain_mod {
            files.push(file.to_path_buf());
        }
        rs_files(&dir, &mut files);
        let mut done = Vec::new();
        let mut ok = true;
        let mut any = false;
        for f in files {
            match transformed(&root, &f, &tag, hot, &taint) {
                Some(text) => {
                    any = true;
                    done.push((f, text));
                }
                None if !hot => {
                    if let Ok(text) = fs::read_to_string(&f) {
                        let text = absolute_includes(&text, f.parent().unwrap_or(&f));
                        done.push((f, text));
                    }
                }
                None => {
                    ok = false;
                    break;
                }
            }
        }
        st.trees.insert(key.clone(), (ok && (hot || any)).then_some(done));
    }
    match st.trees.get(&key) {
        Some(Some(_)) => mirrored(&root, file).unwrap_or_else(|| file.to_path_buf()),
        _ => file.to_path_buf(),
    }
}

/// Writes every mirror decided on since [`begin`]; the files it wrote go into `keep`
pub fn write_all(root: &Path, keep: &mut Vec<PathBuf>) -> std::io::Result<usize> {
    let Ok(guard) = state().lock() else { return Ok(0) };
    let Some(st) = guard.get(root).filter(|s| s.on || s.taint.is_some()) else { return Ok(0) };
    let mut written = 0;
    for files in st.trees.values().flatten() {
        for (file, text) in files {
            let Some(to) = mirrored(&st.root, file) else { continue };
            if let Some(dir) = to.parent() {
                fs::create_dir_all(dir)?;
            }
            if fs::read_to_string(&to).ok().as_deref() != Some(text.as_str()) {
                fs::write(&to, text)?;
                written += 1;
            }
            keep.push(to);
        }
    }
    Ok(written)
}

/// Fast path for incremental edits that only touch existing mirrored `.rs` files (outside
/// `src/api/`): updates their mirror files in place without re-scanning `.rsx` files or running
/// `split::apply`. Returns `None` if a full `compile_project` is needed instead.
pub fn refresh_plain(root: &Path, files: &[PathBuf]) -> Option<usize> {
    if files.is_empty() || !active(root) {
        return None;
    }
    let tag = tag_for(root);
    let (hot, taint) = flags_for(root);
    let mut pending: Vec<(PathBuf, String, bool)> = Vec::with_capacity(files.len());
    for rel in files {
        if rel.extension().is_none_or(|e| e != "rs") || rel.starts_with("src/api") {
            return None;
        }
        let abs = if rel.is_absolute() { rel.clone() } else { root.join(rel) };
        if !abs.is_file() {
            return None;
        }
        let to = mirrored(root, &abs)?;
        if !to.is_file() {
            return None;
        }
        let old = fs::read_to_string(&to).ok()?;
        let new = transformed(root, &abs, &tag, hot, &taint)?;
        if mod_lines(&old) != mod_lines(&new) {
            return None;
        }
        let changed = old != new;
        pending.push((to, new, changed));
    }
    let mut written = 0;
    for (to, text, changed) in pending {
        if changed {
            fs::write(&to, text).ok()?;
            written += 1;
        }
    }
    Some(written)
}

fn mod_lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|l| {
            l.starts_with("mod ")
                || l.starts_with("pub mod ")
                || l.starts_with("pub(crate) mod ")
                || l.starts_with("#[path")
        })
        .collect()
}

/// `huss_transform` turns module-level `thread_local! { static X: ... }` into
/// `#[cfg(target_arch = "wasm32")] thread_local! { static X: ... } #[cfg(not(target_arch = "wasm32"))] ... pub static X: ...`,
/// leaving the `wasm32` `thread_local!` private so `wasm-patch` (`extern crate host; pub use host::*;`)
/// cannot resolve `X`. Promote `static X:` to `pub static X:` inside the `wasm32` `thread_local!`
/// whenever the native counterpart on the same line is `pub static X:`.
fn publicize_wasm_thread_locals(text: String) -> String {
    const MARK: &str = "#[cfg(target_arch = \"wasm32\")] thread_local! {";
    const NATIVE: &str = "} #[cfg(not(target_arch = \"wasm32\"))]";
    if !text.contains(MARK) {
        return text;
    }
    let mut out = String::with_capacity(text.len() + 64);
    let mut rest = text.as_str();
    while let Some(start) = rest.find(MARK) {
        out.push_str(&rest[..start]);
        let after_mark = &rest[start + MARK.len()..];
        let Some(end) = after_mark.find(NATIVE) else {
            out.push_str(&rest[start..]);
            return out;
        };
        let body = &after_mark[..end];
        let after_native = &after_mark[end + NATIVE.len()..];
        let line_end = after_native.find('\n').unwrap_or(after_native.len());
        let native_line = &after_native[..line_end];

        let mut pub_names: Vec<&str> = Vec::new();
        let mut scan = native_line;
        while let Some(pos) = scan.find("pub static ") {
            let after = &scan[pos + "pub static ".len()..];
            let name_len = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            if name_len > 0 && after[name_len..].trim_start().starts_with(':') {
                pub_names.push(&after[..name_len]);
            }
            scan = &after[name_len..];
        }

        out.push_str(MARK);
        if pub_names.is_empty() {
            out.push_str(body);
        } else {
            let mut fixed = body.to_string();
            for name in pub_names {
                let needle = format!("static {name}:");
                let pub_needle = format!("pub static {name}:");
                if !fixed.contains(&pub_needle) {
                    fixed = fixed.replacen(&needle, &pub_needle, 1);
                }
            }
            out.push_str(&fixed);
        }
        out.push_str(NATIVE);
        rest = after_native;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publicizes_module_level_wasm_thread_locals_only() {
        let input = "\
#[cfg(target_arch = \"wasm32\")] thread_local! {
    static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
} #[cfg(not(target_arch = \"wasm32\"))] #[unsafe(export_name = \"x\")] pub static ACTIVE: DevLocal<i32> = DevLocal::new(|| 0);
fn f() {
    #[cfg(target_arch = \"wasm32\")] thread_local! {
        static SEEN: RefCell<usize> = RefCell::new(0);
    } #[cfg(not(target_arch = \"wasm32\"))] #[unsafe(export_name = \"y\")] static SEEN: DevLocal<usize> = DevLocal::new(|| 0);
}
";
        let got = publicize_wasm_thread_locals(input.to_string());
        assert!(got.contains("    pub static ACTIVE: RefCell"), "{got}");
        assert!(got.contains("        static SEEN: RefCell"), "{got}");
        assert!(!got.contains("pub static SEEN"), "{got}");
    }
}
