//! Public functions whose signature changed. A crate that calls one is compiled against the metadata
//! of the crate that has it, and so is every crate between the two, so the dev build rebuilds those
//! like cargo does (their code is the same) and the two ends as the modules the page and the
//! server load. The metadata lives in an overlay directory that replaces the files of the last full
//! build until the next one.

use super::cargo::{KillGroup, Parsed};
use super::dynamic::SideError;
use super::replay::{self, Recorded};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub struct Overlay {
    dir: PathBuf,
    sigs: Mutex<BTreeSet<String>>,
}

impl Overlay {
    pub fn new(dir: PathBuf) -> Arc<Overlay> {
        Arc::new(Overlay { dir, sigs: Mutex::new(BTreeSet::new()) })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn active(&self) -> bool {
        !self.sigs.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    pub fn add(&self, names: impl IntoIterator<Item = String>) {
        self.sigs.lock().unwrap_or_else(|e| e.into_inner()).extend(names);
    }

    pub fn sigs(&self) -> BTreeSet<String> {
        self.sigs.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn clear(&self) {
        self.sigs.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// Finds the overlay's compiled `lib<krate>-*ov.rlib`, if present.
    pub fn rlib(&self, krate: &str) -> Option<PathBuf> {
        let prefix = format!("lib{krate}-");
        std::fs::read_dir(&self.dir).ok()?.flatten().map(|e| e.path()).find(|p| {
            p.file_name().is_some_and(|n| {
                let s = n.to_string_lossy();
                s.starts_with(&prefix) && s.ends_with("ov.rlib")
            })
        })
    }
}

fn ov_dir_cache() -> &'static Mutex<BTreeMap<PathBuf, ((std::time::SystemTime, u64), u64)>> {
    static CACHE: std::sync::OnceLock<
        Mutex<BTreeMap<PathBuf, ((std::time::SystemTime, u64), u64)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Prepares a directory of all ELF objects from `ov_rlib` with any symbol already defined in
/// `patch_rlib` downgraded from `STB_GLOBAL` to `STB_WEAK`, so `link_native_parts` can lazily
/// pull any `ov`-hashed symbol in a single pass with zero `multiple definition` errors.
///
/// The directory is reused across saves whenever `ov_rlib` and `patch_rlib`'s defined-symbol set
/// are unchanged (0 ms on repeated body edits), and extracted in parallel across CPU cores on the
/// first body edit after a signature change.
pub fn prepare_native_support_dir(
    patch_rlib: &Path,
    ov_rlib: &Path,
    out_dir: &Path,
) -> Option<PathBuf> {
    let meta = std::fs::metadata(ov_rlib).ok()?;
    let ov_stamp = (meta.modified().ok()?, meta.len());

    let patch_data = std::fs::read(patch_rlib).ok()?;
    let mut patch_defined = BTreeSet::new();
    for (_, obj) in huss_core::elf::ar_objects(&patch_data) {
        if let Some(scan) = huss_core::elf::elf_scan(obj) {
            patch_defined.extend(scan.defined);
        }
    }
    let def_hash = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        patch_defined.hash(&mut h);
        h.finish()
    };

    if out_dir.is_dir()
        && ov_dir_cache().lock().ok().is_some_and(|c| c.get(out_dir) == Some(&(ov_stamp, def_hash)))
    {
        return Some(out_dir.to_path_buf());
    }

    let ov_data = std::fs::read(ov_rlib).ok()?;
    let raw_objs: Vec<(String, &[u8])> = huss_core::elf::ar_objects(&ov_data)
        .into_iter()
        .map(|(name, obj)| (name.to_string(), obj))
        .collect();
    if raw_objs.is_empty() {
        return None;
    }

    let _ = std::fs::remove_dir_all(out_dir);
    std::fs::create_dir_all(out_dir).ok()?;

    let workers =
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(raw_objs.len());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let written = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((name, obj)) = raw_objs.get(i) else { break };
                    let mut bytes = obj.to_vec();
                    elf64_weaken_defined(&mut bytes, &patch_defined);
                    let safe = name.replace('/', "_");
                    if std::fs::write(out_dir.join(safe), bytes).is_ok() {
                        written.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            });
        }
    });
    if written.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        return None;
    }
    if let Ok(mut c) = ov_dir_cache().lock() {
        c.insert(out_dir.to_path_buf(), (ov_stamp, def_hash));
    }
    Some(out_dir.to_path_buf())
}

/// Mutates an ELF64 little-endian relocatable object in-place: any defined `STB_GLOBAL` symbol
/// present in `weaken` is downgraded to `STB_WEAK`, so the patch's `STB_GLOBAL` symbol overrides
/// it without linker `multiple definition` errors.
fn elf64_weaken_defined(elf: &mut [u8], weaken: &BTreeSet<String>) {
    if elf.len() < 64 || &elf[0..4] != b"\x7fELF" || elf[4] != 2 || elf[5] != 1 {
        return;
    }
    let u16_at = |d: &[u8], o: usize| -> Option<u16> {
        Some(u16::from_le_bytes(d.get(o..o + 2)?.try_into().ok()?))
    };
    let u32_at = |d: &[u8], o: usize| -> Option<u32> {
        Some(u32::from_le_bytes(d.get(o..o + 4)?.try_into().ok()?))
    };
    let u64_at = |d: &[u8], o: usize| -> Option<u64> {
        Some(u64::from_le_bytes(d.get(o..o + 8)?.try_into().ok()?))
    };
    let Some(e_shoff) = u64_at(elf, 40).map(|v| v as usize) else { return };
    let Some(e_shentsize) = u16_at(elf, 58).map(|v| v as usize) else { return };
    let Some(e_shnum) = u16_at(elf, 60).map(|v| v as usize) else { return };
    if e_shentsize < 64 || e_shoff == 0 {
        return;
    }

    let mut symtabs: Vec<(usize, usize, usize, usize, usize)> = Vec::new();
    for i in 0..e_shnum {
        let sh = e_shoff + i * e_shentsize;
        let Some(sh_type) = u32_at(elf, sh + 4) else { continue };
        if sh_type != 2 {
            // SHT_SYMTAB
            continue;
        }
        let Some(sh_offset) = u64_at(elf, sh + 24).map(|v| v as usize) else { continue };
        let Some(sh_size) = u64_at(elf, sh + 32).map(|v| v as usize) else { continue };
        let Some(sh_link) = u32_at(elf, sh + 40).map(|v| v as usize) else { continue };
        let Some(sh_entsize) = u64_at(elf, sh + 56).map(|v| v as usize) else { continue };
        if sh_entsize < 24 || sh_link >= e_shnum {
            continue;
        }
        let str_sh = e_shoff + sh_link * e_shentsize;
        let Some(str_off) = u64_at(elf, str_sh + 24).map(|v| v as usize) else { continue };
        let Some(str_size) = u64_at(elf, str_sh + 32).map(|v| v as usize) else { continue };
        if str_off + str_size <= elf.len() && sh_offset + sh_size <= elf.len() {
            symtabs.push((sh_offset, sh_size, sh_entsize, str_off, str_size));
        }
    }

    for (sh_offset, sh_size, sh_entsize, str_off, str_size) in symtabs {
        let mut pos = sh_offset;
        while pos + sh_entsize <= sh_offset + sh_size {
            let Some(st_name) = u32_at(elf, pos).map(|v| v as usize) else { break };
            let st_info = elf[pos + 4];
            let bind = st_info >> 4;
            let Some(st_shndx) = u16_at(elf, pos + 6) else { break };
            if bind == 1 && st_shndx != 0 && st_name < str_size {
                let start = str_off + st_name;
                let end = elf[start..str_off + str_size]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| start + p)
                    .unwrap_or(str_off + str_size);
                if let Ok(name) = std::str::from_utf8(&elf[start..end])
                    && weaken.contains(name)
                {
                    // STB_GLOBAL (1) -> STB_WEAK (2), preserving STT_* type nibble
                    elf[pos + 4] = (2 << 4) | (st_info & 0x0f);
                }
            }
            pos += sh_entsize;
        }
    }
}

pub fn crate_name(package: &str) -> String {
    package.replace('-', "_")
}

/// Which crates are the application's own: the crates its split is cut into and its libraries
pub struct Scope {
    prefix: String,
    libs: Vec<String>,
}

impl Scope {
    pub fn new(app: &str, libs: &[String]) -> Scope {
        Scope {
            prefix: yawn_rsx::manifest::member_package(app, "").replace('-', "_"),
            libs: libs.iter().map(|l| crate_name(l)).collect(),
        }
    }

    pub fn has(&self, name: &str) -> bool {
        name.starts_with(&self.prefix) || self.libs.iter().any(|l| l == name)
    }

    /// A crate's name without what all the crates of the split share
    pub fn short<'a>(&self, name: &'a str) -> &'a str {
        name.strip_prefix(&self.prefix).unwrap_or(name)
    }
}

fn externs<'a>(argv: &'a [String], scope: &'a Scope) -> impl Iterator<Item = String> + 'a {
    argv.iter().enumerate().filter_map(move |(i, a)| {
        if i == 0 || argv[i - 1] != "--extern" {
            return None;
        }
        let name = a.split('=').next()?;
        scope.has(name).then(|| name.to_string())
    })
}

/// The recorded commands of `roots` and of every recorded crate of the project they depend on.
/// Only crates in `roots` itself are required to have a recorded command; fresh upstream crates
/// cached by cargo are not recompiled by the overlay and do not need to trigger a full rebuild.
pub fn collect(
    scope: &Scope,
    roots: &[String],
    rec: &mut dyn FnMut(&str) -> Option<Recorded>,
) -> Result<BTreeMap<String, Recorded>, Vec<String>> {
    let root_set: BTreeSet<&str> = roots.iter().map(String::as_str).collect();
    let mut out = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut missing = BTreeSet::new();
    let mut queue: Vec<String> = roots.to_vec();
    while let Some(name) = queue.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(r) = rec(&name) else {
            if root_set.contains(name.as_str()) {
                missing.insert(name);
            }
            continue;
        };
        queue.extend(externs(&r.argv, scope));
        out.insert(name, r);
    }
    if missing.is_empty() { Ok(out) } else { Err(missing.into_iter().collect()) }
}

fn deps_of(recs: &BTreeMap<String, Recorded>, scope: &Scope) -> BTreeMap<String, BTreeSet<String>> {
    recs.iter()
        .map(|(n, r)| {
            (n.clone(), externs(&r.argv, scope).filter(|d| recs.contains_key(d)).collect())
        })
        .collect()
}

fn level(
    deps: &BTreeMap<String, BTreeSet<String>>,
    name: &str,
    memo: &mut BTreeMap<String, usize>,
) -> usize {
    if let Some(l) = memo.get(name) {
        return *l;
    }
    let l =
        deps.get(name).into_iter().flatten().map(|d| level(deps, d, memo) + 1).max().unwrap_or(0);
    memo.insert(name.to_string(), l);
    l
}

/// `names` with the crates they depend on first
pub fn sorted(scope: &Scope, recs: &BTreeMap<String, Recorded>, names: &[String]) -> Vec<String> {
    let deps = deps_of(recs, scope);
    let mut memo = BTreeMap::new();
    let mut out = names.to_vec();
    out.sort_by_key(|n| (level(&deps, n, &mut memo), n.clone()));
    out
}

const SUFFIX: &str = "ov";

/// Gives an overlay crate a distinct output filename (`extra-filename`) without changing
/// `-C metadata=`. Keeping `metadata` identical preserves the crate's `StableCrateId` (and
/// therefore every `TypeId` and symbol hash), so types defined in an overlay crate stay compatible
/// with un-rebuilt crates in the running host binary.
fn reidentify(argv: &mut [String]) {
    let mut i = 0;
    while i < argv.len() {
        let hit = |a: &str, key: &str| a.strip_prefix(key).map(str::to_string);
        if argv[i] == "-C" && i + 1 < argv.len() {
            if let Some(v) = hit(&argv[i + 1], "extra-filename=") {
                argv[i + 1] = format!("extra-filename={v}{SUFFIX}");
            }
        } else if let Some(v) = hit(&argv[i], "-Cextra-filename=") {
            argv[i] = format!("-Cextra-filename={v}{SUFFIX}");
        }
        i += 1;
    }
}

/// `argv` with the metadata of the crates of the overlay in place of the files it was recorded with
fn overlaid(
    mut argv: Vec<String>,
    overlay: &Path,
    sigs: &BTreeSet<String>,
    own: bool,
) -> Vec<String> {
    if own {
        reidentify(&mut argv);
    }
    let mut out = Vec::with_capacity(argv.len() + 2);
    let mut i = 0;
    while i < argv.len() {
        if argv[i] == "--extern"
            && let Some(spec) = argv.get(i + 1)
            && let Some((name, path)) = spec.split_once('=')
            && sigs.contains(name)
        {
            let p = Path::new(path);
            let stem = p.file_stem().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            let file = overlay.join(format!("{stem}{SUFFIX}.rmeta"));
            if file.exists() {
                out.push("--extern".to_string());
                out.push(format!("{name}={}", file.display()));
                i += 2;
                continue;
            }
        }
        out.push(argv[i].clone());
        i += 1;
    }
    out.extend(["-L".into(), format!("dependency={}", overlay.display())]);
    out
}

pub struct Build<'a> {
    pub scope: &'a Scope,
    pub overlay: &'a Overlay,
    pub recs: &'a BTreeMap<String, Recorded>,
    /// How a crate is compiled as `(recorded command, output directory, incremental directory, emit)`
    pub argv: &'a (dyn Fn(&Recorded, &Path, &Path, &str) -> Vec<String> + Sync),
    pub incr: &'a (dyn Fn(&str) -> PathBuf + Sync),
}

/// Compiles `full` (as libraries) and every crate between them and the crates of the overlay (as
/// metadata). The libraries of `full` come back in the order they must be loaded in
pub fn run(
    b: &Build,
    full: &[String],
    kill: &KillGroup,
    on: &mut dyn FnMut(&Parsed),
) -> Result<Vec<(String, PathBuf, bool)>, SideError> {
    let fallback = |why: &str| SideError::Fallback(why.to_string());
    let deps = deps_of(b.recs, b.scope);
    let mut sigs = b.overlay.sigs();
    let mut touches_sigs = sigs.clone();
    loop {
        let before = touches_sigs.len();
        for (c, ds) in &deps {
            if !touches_sigs.contains(c) && ds.iter().any(|d| touches_sigs.contains(d)) {
                touches_sigs.insert(c.clone());
            }
        }
        if touches_sigs.len() == before {
            break;
        }
    }
    let mut dirty: BTreeSet<String> = full.iter().cloned().collect();
    loop {
        let before = dirty.len();
        for (c, ds) in &deps {
            if !dirty.contains(c) && ds.iter().any(|d| dirty.contains(d)) {
                dirty.insert(c.clone());
            }
        }
        if dirty.len() == before {
            break;
        }
    }
    let mut needed: BTreeSet<String> = full.iter().cloned().collect();
    let mut seen_up: BTreeSet<String> = full.iter().cloned().collect();
    let mut queue: Vec<String> = full.to_vec();
    let mut extra_sigs: Vec<String> = Vec::new();
    while let Some(cur) = queue.pop() {
        if let Some(ds) = deps.get(&cur) {
            for d in ds {
                if !touches_sigs.contains(d) {
                    continue;
                }
                if sigs.insert(d.clone()) {
                    extra_sigs.push(d.clone());
                }
                if b.overlay.rlib(d).is_none() || dirty.contains(d) {
                    needed.insert(d.clone());
                }
                if seen_up.insert(d.clone()) {
                    queue.push(d.clone());
                }
            }
        }
    }
    if !extra_sigs.is_empty() {
        b.overlay.add(extra_sigs);
    }
    let sigs = &sigs;
    let mut memo = BTreeMap::new();
    let mut levels: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for n in &needed {
        levels.entry(level(&deps, n, &mut memo)).or_default().push(n.clone());
    }
    std::fs::create_dir_all(b.overlay.dir()).map_err(|e| fallback(&e.to_string()))?;
    let mut failed = false;
    for names in levels.values() {
        let lt = std::time::Instant::now();
        let ran: Vec<(String, std::io::Result<bool>, Vec<Parsed>)> = std::thread::scope(|scope| {
            let jobs: Vec<_> = names
                .iter()
                .map(|n| {
                    scope.spawn(move || {
                        let rec = &b.recs[n];
                        let incr = (b.incr)(n);
                        let argv = overlaid(
                            (b.argv)(rec, b.overlay.dir(), &incr, "--emit=metadata,link"),
                            b.overlay.dir(),
                            sigs,
                            sigs.contains(n),
                        );
                        let mut seen = Vec::new();
                        let ok = replay::run_recorded(&argv, &rec.env, &rec.cwd, kill, &mut |p| {
                            seen.push(p.clone())
                        });
                        (n.clone(), ok, seen)
                    })
                })
                .collect();
            jobs.into_iter().filter_map(|j| j.join().ok()).collect()
        });
        if std::env::var_os("YAWN_PROFILE_LEVELS").is_some() {
            huss_core::profile::push(format!("LEVEL {:?} {:?}", lt.elapsed(), names));
        }
        let mut mismatch = false;
        for (name, ok, seen) in ran {
            let is_overlay_err = |msg: &str| {
                msg.contains("different versions of crate")
                    || msg.contains("colliding StableCrateId")
                    || msg.contains("found possibly newer version of crate")
                    || (msg.contains("can't find crate for") && msg.contains("yawn_split_"))
            };
            let diag_mismatch = seen.iter().any(|p| match p {
                Parsed::Diagnostic(d) => is_overlay_err(&d.message),
                Parsed::Other(s) => is_overlay_err(s),
                _ => false,
            });
            if diag_mismatch {
                mismatch = true;
                continue;
            }
            for p in &seen {
                on(p);
            }
            match ok {
                Ok(true) => {}
                Ok(false) => failed = true,
                Err(e) => return Err(fallback(&format!("{name}: {e}"))),
            }
        }
        if mismatch {
            return Err(fallback("two different versions of a crate in overlay"));
        }
        if failed {
            return Err(SideError::Failed);
        }
    }
    let mut out = Vec::new();
    let all: Vec<String> = needed.iter().cloned().collect();
    for name in sorted(b.scope, b.recs, &all) {
        let wanted = format!("lib{name}-");
        let rlib = std::fs::read_dir(b.overlay.dir())
            .ok()
            .and_then(|rd| {
                rd.flatten().map(|e| e.path()).find(|p| {
                    p.extension().is_some_and(|x| x == "rlib")
                        && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(&wanted))
                })
            })
            .ok_or_else(|| fallback(&format!("no library of {name}")))?;
        let is_full = full.contains(&name);
        out.push((name, rlib, is_full));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reidentify_renames_extra_filename_without_changing_metadata() {
        let mut argv: Vec<String> = [
            "rustc",
            "-C",
            "metadata=abc123",
            "-C",
            "extra-filename=-abc123",
            "-Cmetadata=def456",
            "-Cextra-filename=-def456",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        reidentify(&mut argv);
        assert_eq!(
            argv,
            vec![
                "rustc",
                "-C",
                "metadata=abc123",
                "-C",
                "extra-filename=-abc123ov",
                "-Cmetadata=def456",
                "-Cextra-filename=-def456ov",
            ]
        );
    }
}
