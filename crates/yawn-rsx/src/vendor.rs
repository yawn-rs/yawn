//! Component libraries that come from a registry or a git repository. A dependency that is a Yawn
//! project (its package has a `Yawn.toml`) is copied to `.yawn/libs/<name>-<version>/` and from then
//! on is one of the project's libraries, as a path dependency would be: its `.rsx` files are compiled
//! with the application's, and the components it defines are known to the files that use them.

use std::collections::HashMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use toml::{Table, Value};

/// Where the copies are, relative to the project root
pub const DIR: &str = ".yawn/libs";
const INDEX: &str = ".yawn/libs/index.json";
const MARKER: &str = ".vendored";
const SKIPPED: &[&str] = &["target", ".yawn", ".git", "Cargo.lock", MARKER];

/// A library copied into the project
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lib {
    pub name: String,
    pub version: String,
    pub dir: PathBuf,
}

fn stamp(root: &Path) -> String {
    let mut h = DefaultHasher::new();
    // raised when the copies are made differently, so that those on disk are made again
    2.hash(&mut h);
    for f in ["Cargo.toml", "Cargo.lock"] {
        fs::read_to_string(root.join(f)).unwrap_or_default().hash(&mut h);
    }
    format!("{:016x}", h.finish())
}

/// The libraries of the project that come from a registry or a git repository. They are looked for
/// with `cargo metadata` once for each state of `Cargo.toml` and `Cargo.lock`.
pub fn libs(root: &Path) -> Vec<Lib> {
    type Remembered = HashMap<PathBuf, (String, Vec<Lib>)>;
    static MEMORY: OnceLock<Mutex<Remembered>> = OnceLock::new();
    let memory = MEMORY.get_or_init(|| Mutex::new(HashMap::new()));
    let key = root.to_path_buf();
    let now = stamp(root);
    if let Some((s, libs)) = memory.lock().unwrap_or_else(|e| e.into_inner()).get(&key)
        && *s == now
    {
        return libs.clone();
    }
    let found = read_index(root, &now).unwrap_or_else(|| {
        let libs = find(root).unwrap_or_default();
        write_index(root, &now, &libs);
        libs
    });
    memory.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (now, found.clone()));
    found
}

fn read_index(root: &Path, stamp: &str) -> Option<Vec<Lib>> {
    let text = fs::read_to_string(root.join(INDEX)).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    if v.get("stamp")?.as_str()? != stamp {
        return None;
    }
    let mut out = Vec::new();
    for l in v.get("libs")?.as_array()? {
        let dir = PathBuf::from(l.get("dir")?.as_str()?);
        if !dir.join("Cargo.toml").is_file() {
            return None;
        }
        out.push(Lib {
            name: l.get("name")?.as_str()?.to_string(),
            version: l.get("version")?.as_str()?.to_string(),
            dir,
        });
    }
    Some(out)
}

fn write_index(root: &Path, stamp: &str, libs: &[Lib]) {
    let list: Vec<serde_json::Value> = libs
        .iter()
        .map(|l| {
            serde_json::json!({
                "name": l.name,
                "version": l.version,
                "dir": l.dir.to_string_lossy(),
            })
        })
        .collect();
    let text = serde_json::json!({ "stamp": stamp, "libs": list }).to_string();
    let path = root.join(INDEX);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, text);
}

fn absolute_paths(deps: &mut Table, root: &Path) {
    for (_, dep) in deps.iter_mut() {
        if let Some(path) = dep.as_table_mut().and_then(|t| t.get_mut("path"))
            && let Some(p) = path.as_str()
            && !Path::new(p).is_absolute()
        {
            let abs = root.join(p);
            *path = Value::String(crate::project::slashed(&fs::canonicalize(&abs).unwrap_or(abs)));
        }
    }
}

/// A manifest with the dependencies of the project and nothing else: the project's own
/// `Cargo.toml` has no target for cargo to start from (its entry point is a `.rsx` file)
fn probe(root: &Path) -> Result<PathBuf, String> {
    let user = fs::read_to_string(root.join("Cargo.toml"))
        .map_err(|e| format!("cannot read Cargo.toml: {e}"))?;
    let user: Table = user.parse().map_err(|e: toml::de::Error| format!("Cargo.toml: {e}"))?;
    let mut t = Table::new();
    let mut package = Table::new();
    package.insert("name".into(), Value::String("yawn-vendor-probe".into()));
    package.insert("version".into(), Value::String("0.0.0".into()));
    package.insert("edition".into(), Value::String("2024".into()));
    t.insert("package".into(), Value::Table(package));
    let mut lib = Table::new();
    lib.insert("path".into(), Value::String("lib.rs".into()));
    t.insert("lib".into(), Value::Table(lib));
    for key in ["dependencies", "build-dependencies", "target", "patch", "replace"] {
        let Some(mut v) = user.get(key).cloned() else { continue };
        if let Some(table) = v.as_table_mut() {
            match key {
                "target" => {
                    for target in table.iter_mut().filter_map(|(_, v)| v.as_table_mut()) {
                        for k in ["dependencies", "build-dependencies"] {
                            if let Some(deps) = target.get_mut(k).and_then(Value::as_table_mut) {
                                absolute_paths(deps, root);
                            }
                        }
                    }
                }
                "patch" => {
                    for source in table.iter_mut().filter_map(|(_, v)| v.as_table_mut()) {
                        absolute_paths(source, root);
                    }
                }
                _ => absolute_paths(table, root),
            }
        }
        t.insert(key.into(), v);
    }
    t.insert("workspace".into(), Value::Table(Table::new()));
    let dir = root.join(DIR).join("probe");
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {DIR}/probe: {e}"))?;
    fs::write(dir.join("lib.rs"), "").map_err(|e| e.to_string())?;
    if let Ok(lock) = fs::read_to_string(root.join("Cargo.lock")) {
        fs::write(dir.join("Cargo.lock"), lock).map_err(|e| e.to_string())?;
    }
    let manifest = dir.join("Cargo.toml");
    fs::write(&manifest, t.to_string()).map_err(|e| e.to_string())?;
    Ok(manifest)
}

fn metadata(root: &Path) -> Result<serde_json::Value, String> {
    let manifest = probe(root)?;
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let out = std::process::Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--manifest-path"])
        .arg(&manifest)
        .current_dir(root)
        .output()
        .map_err(|e| format!("cannot run cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(format!("cargo metadata: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("cargo metadata: {e}"))
}

/// The packages from a registry or a git repository that are Yawn projects: name, version and the
/// directory cargo keeps them in
fn sources(meta: &serde_json::Value) -> Vec<(String, String, PathBuf)> {
    let mut out: Vec<(String, String, PathBuf)> = Vec::new();
    for p in meta.get("packages").and_then(|p| p.as_array()).into_iter().flatten() {
        if p.get("source").is_none_or(|s| s.is_null()) {
            continue;
        }
        let (Some(name), Some(version), Some(manifest)) = (
            p.get("name").and_then(|v| v.as_str()),
            p.get("version").and_then(|v| v.as_str()),
            p.get("manifest_path").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        let Some(dir) = Path::new(manifest).parent() else { continue };
        if dir.join("Yawn.toml").is_file() && !out.iter().any(|(n, _, _)| n == name) {
            out.push((name.to_string(), version.to_string(), dir.to_path_buf()));
        }
    }
    out
}

/// The directory and source of every package that comes from a git repository
fn from_git(meta: &serde_json::Value) -> HashMap<PathBuf, String> {
    meta.get("packages")
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let source = p.get("source")?.as_str()?;
            let dir = Path::new(p.get("manifest_path")?.as_str()?).parent()?;
            source.starts_with("git+").then(|| (dir.to_path_buf(), source.to_string()))
        })
        .collect()
}

fn percent_decoded(value: &str) -> String {
    let mut out = Vec::new();
    let mut bytes = value.bytes();
    while let Some(b) = bytes.next() {
        let escaped = (b == b'%')
            .then(|| [bytes.next()?, bytes.next()?].into())
            .flatten()
            .and_then(|h: [u8; 2]| u8::from_str_radix(std::str::from_utf8(&h).ok()?, 16).ok());
        out.push(escaped.unwrap_or(b));
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A `path` dependency of a package in a git repository is another package of that repository. The
/// copy is elsewhere, so it names the repository, the way cargo resolved it.
fn point_at_git(t: &mut Table, from: &Path, git: &HashMap<PathBuf, String>) {
    for key in ["dependencies", "build-dependencies", "dev-dependencies"] {
        let Some(Value::Table(deps)) = t.get_mut(key) else { continue };
        for (_, dep) in deps.iter_mut() {
            let Value::Table(dep) = dep else { continue };
            let Some(path) = dep.get("path").and_then(Value::as_str) else { continue };
            let Ok(dir) = fs::canonicalize(from.join(path)) else { continue };
            let Some((_, source)) =
                git.iter().find(|(d, _)| fs::canonicalize(d).is_ok_and(|d| d == dir))
            else {
                continue;
            };
            let source = source.trim_start_matches("git+");
            let source = source.split_once('#').map_or(source, |(s, _)| s);
            let (url, query) = source.split_once('?').unwrap_or((source, ""));
            dep.remove("path");
            dep.insert("git".into(), Value::String(url.to_string()));
            for (k, v) in query.split('&').filter_map(|p| p.split_once('=')) {
                dep.insert(k.into(), Value::String(percent_decoded(v)));
            }
        }
    }
    if let Some(Value::Table(targets)) = t.get_mut("target") {
        for (_, v) in targets.iter_mut() {
            if let Value::Table(target) = v {
                point_at_git(target, from, git);
            }
        }
    }
}

fn find(root: &Path) -> Result<Vec<Lib>, String> {
    if !root.join("Cargo.toml").is_file() {
        return Ok(Vec::new());
    }
    let meta = metadata(root)?;
    vendor(root, &sources(&meta), &from_git(&meta))
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if SKIPPED.iter().any(|s| name == *s) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &to.join(&name))?;
        } else if kind.is_file() {
            fs::copy(entry.path(), to.join(&name))?;
        }
    }
    Ok(())
}

fn vendor(
    root: &Path,
    found: &[(String, String, PathBuf)],
    git: &HashMap<PathBuf, String>,
) -> Result<Vec<Lib>, String> {
    let base = root.join(DIR);
    let base = fs::canonicalize(&base)
        .or_else(|_| fs::create_dir_all(&base).and_then(|_| fs::canonicalize(&base)))
        .map_err(|e| format!("cannot create {DIR}: {e}"))?;
    let mut libs = Vec::new();
    for (name, version, source) in found {
        let dir = base.join(format!("{name}-{version}"));
        let marker = fs::read_to_string(dir.join(MARKER)).unwrap_or_default();
        if marker != source.to_string_lossy() || !dir.join("Cargo.toml").is_file() {
            let _ = fs::remove_dir_all(&dir);
            copy_tree(source, &dir).map_err(|e| format!("cannot copy {name}: {e}"))?;
            fs::write(dir.join(MARKER), source.to_string_lossy().as_bytes())
                .map_err(|e| format!("cannot copy {name}: {e}"))?;
        }
        libs.push(Lib { name: name.clone(), version: version.clone(), dir });
    }
    for lib in &libs {
        let manifest = lib.dir.join("Cargo.toml");
        let original = source_manifest(found, lib);
        let Ok(source) = fs::read_to_string(&original) else { continue };
        let from = original.parent().unwrap_or(root);
        let text = standalone(&source, &libs, from, git);
        if fs::read_to_string(&manifest).ok().as_deref() != Some(text.as_str()) {
            fs::write(&manifest, text).map_err(|e| format!("cannot write {}: {e}", lib.name))?;
        }
    }
    if let Ok(read) = fs::read_dir(&base) {
        for e in read.flatten() {
            if e.path().is_dir()
                && e.file_name() != "probe"
                && !libs.iter().any(|l| l.dir == e.path())
            {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
    Ok(libs)
}

fn source_manifest(found: &[(String, String, PathBuf)], lib: &Lib) -> PathBuf {
    found
        .iter()
        .find(|(n, _, _)| *n == lib.name)
        .map(|(_, _, dir)| dir.join("Cargo.toml"))
        .unwrap_or_default()
}

/// The manifest of a copy: it joins the workspace of the generated manifest, and the libraries it uses are the other copies
fn standalone(manifest: &str, libs: &[Lib], from: &Path, git: &HashMap<PathBuf, String>) -> String {
    let Ok(mut t) = manifest.parse::<Table>() else { return manifest.to_string() };
    point_at_git(&mut t, from, git);
    rewrite_table(&mut t, libs);
    t.remove("workspace");
    t.to_string()
}

fn rewrite_deps(deps: &mut Table, libs: &[Lib]) {
    for (key, dep) in deps.iter_mut() {
        let package = match dep {
            Value::Table(t) => t.get("package").and_then(Value::as_str).unwrap_or(key).to_string(),
            _ => key.clone(),
        };
        let Some(lib) = libs.iter().find(|l| l.name == package) else { continue };
        let mut out = Table::new();
        out.insert("path".into(), Value::String(crate::project::slashed(&lib.dir)));
        if let Value::Table(t) = dep {
            for k in ["features", "default-features", "optional", "package"] {
                if let Some(v) = t.get(k) {
                    out.insert(k.into(), v.clone());
                }
            }
        }
        *dep = Value::Table(out);
    }
}

fn rewrite_table(t: &mut Table, libs: &[Lib]) {
    for key in ["dependencies", "build-dependencies", "dev-dependencies"] {
        if let Some(Value::Table(deps)) = t.get_mut(key) {
            rewrite_deps(deps, libs);
        }
    }
    if let Some(Value::Table(targets)) = t.get_mut("target") {
        for (_, v) in targets.iter_mut() {
            if let Value::Table(target) = v {
                rewrite_table(target, libs);
            }
        }
    }
}

/// `manifest` with the dependencies that are libraries of the project pointing at their copies
pub fn rewrite(root: &Path, manifest: &str) -> String {
    let libs = libs(root);
    if libs.is_empty() {
        return manifest.to_string();
    }
    let Ok(mut t) = manifest.parse::<Table>() else { return manifest.to_string() };
    rewrite_table(&mut t, &libs);
    t.to_string()
}

/// The entries cargo knows for the libraries: those of the project's lockfile and of the one it wrote
/// while the libraries were looked for
pub fn known_lock(root: &Path, own: &Path) -> String {
    let mut text = fs::read_to_string(own).unwrap_or_default();
    text.push('\n');
    text.push_str(&fs::read_to_string(root.join(DIR).join("probe/Cargo.lock")).unwrap_or_default());
    text
}

fn blocks(lock: &str) -> (&str, Vec<&str>) {
    let mut starts = Vec::new();
    let mut at = 0;
    for line in lock.split_inclusive('\n') {
        if line.starts_with("[[package]]") {
            starts.push(at);
        }
        at += line.len();
    }
    let Some(&first) = starts.first() else { return (lock, Vec::new()) };
    let blocks = starts
        .iter()
        .enumerate()
        .map(|(i, &s)| &lock[s..starts.get(i + 1).copied().unwrap_or(lock.len())])
        .collect();
    (&lock[..first], blocks)
}

fn field<'a>(block: &'a str, key: &str) -> Option<&'a str> {
    block.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(" = \"")?.strip_suffix('"'))
}

/// The lockfile cargo wrote for the generated manifest, with the libraries that are copies given
/// back the entries (registry or git source, checksum) of the project's own `Cargo.lock`
pub fn restore_lock(generated: &str, own: &str, libs: &[Lib]) -> String {
    if libs.is_empty() {
        return generated.to_string();
    }
    let (_, own_blocks) = blocks(own);
    let (head, gen_blocks) = blocks(generated);
    let mut out = String::with_capacity(generated.len());
    out.push_str(head);
    for block in gen_blocks {
        let copy = field(block, "name")
            .and_then(|n| libs.iter().find(|l| l.name == n && field(block, "source").is_none()));
        let original = copy.and_then(|l| {
            own_blocks.iter().find(|b| {
                field(b, "name") == Some(l.name.as_str())
                    && field(b, "version") == Some(l.version.as_str())
                    && field(b, "source").is_some()
            })
        });
        out.push_str(original.unwrap_or(&block));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib(name: &str, dir: &str) -> Lib {
        Lib { name: name.into(), version: "0.3.0".into(), dir: PathBuf::from(dir) }
    }

    #[test]
    fn dependencies_that_are_libraries_point_at_their_copies() {
        let libs = [lib("yawn-image", "/p/.yawn/libs/yawn-image-0.3.0")];
        let mut t: Table = "[package]\nname = \"app\"\n[dependencies]\nyawn-image = { version = \"0.3\", features = [\"avif\"], default-features = false }\nserde = \"1\"\nimg = { package = \"yawn-image\", version = \"0.3\" }\n[target.'cfg(unix)'.dependencies]\nyawn-image = \"0.3\"\n[dev-dependencies]\nyawn-image = \"0.3\"\n".parse().unwrap();
        rewrite_table(&mut t, &libs);
        let deps = t["dependencies"].as_table().unwrap();
        assert_eq!(deps["yawn-image"]["path"].as_str(), Some("/p/.yawn/libs/yawn-image-0.3.0"));
        assert_eq!(deps["yawn-image"]["features"].as_array().unwrap().len(), 1);
        assert_eq!(deps["yawn-image"]["default-features"].as_bool(), Some(false));
        assert!(deps["yawn-image"].get("version").is_none());
        assert_eq!(deps["serde"].as_str(), Some("1"));
        assert_eq!(deps["img"]["package"].as_str(), Some("yawn-image"));
        assert!(deps["img"]["path"].as_str().is_some());
        assert!(t["target"]["cfg(unix)"]["dependencies"]["yawn-image"]["path"].as_str().is_some());
        assert!(t["dev-dependencies"]["yawn-image"]["path"].as_str().is_some());
    }

    #[test]
    fn a_copy_has_no_workspace_of_its_own_and_uses_the_other_copies() {
        let libs = [lib("a", "/p/a"), lib("b", "/p/b")];
        let text = standalone(
            "[package]\nname = \"a\"\n[dependencies]\nb = \"0.3\"\n",
            &libs,
            Path::new("/"),
            &HashMap::new(),
        );
        let t: Table = text.parse().unwrap();
        assert!(t.get("workspace").is_none());
        assert_eq!(t["dependencies"]["b"]["path"].as_str(), Some("/p/b"));
    }

    #[test]
    fn the_lock_of_the_project_gets_the_registry_entry_of_a_copy_back() {
        let own = "# header\nversion = 4\n\n[[package]]\nname = \"yawn-image\"\nversion = \"0.3.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"abc\"\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+x\"\nchecksum = \"def\"\n";
        let generated = "# header\nversion = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"yawn-image\",\n \"serde\",\n]\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.1\"\nsource = \"registry+x\"\nchecksum = \"new\"\n\n[[package]]\nname = \"yawn-image\"\nversion = \"0.3.0\"\n";
        let libs = [lib("yawn-image", "/p/yawn-image")];
        let out = restore_lock(generated, own, &libs);
        assert!(out.contains("name = \"yawn-image\"\nversion = \"0.3.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"abc\""), "{out}");
        assert!(out.contains("checksum = \"new\""), "{out}");
        assert!(out.contains("name = \"app\""), "{out}");
        assert_eq!(out.matches("name = \"yawn-image\"").count(), 1, "{out}");
        assert_eq!(restore_lock(generated, own, &[]), generated);
    }

    #[test]
    fn only_packages_with_a_source_and_a_yawn_toml_are_libraries() {
        let base = std::env::temp_dir().join(format!("yawn-vendor-src-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        for d in ["lib", "plain", "local"] {
            fs::create_dir_all(base.join(d)).unwrap();
        }
        fs::write(base.join("lib/Yawn.toml"), "").unwrap();
        fs::write(base.join("local/Yawn.toml"), "").unwrap();
        let meta = serde_json::json!({ "packages": [
            { "name": "lib", "version": "1.0.0", "source": "registry+x", "manifest_path": base.join("lib/Cargo.toml") },
            { "name": "plain", "version": "1.0.0", "source": "registry+x", "manifest_path": base.join("plain/Cargo.toml") },
            { "name": "local", "version": "1.0.0", "source": null, "manifest_path": base.join("local/Cargo.toml") },
        ]});
        let found = sources(&meta);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "lib");
        let _ = fs::remove_dir_all(&base);
    }

    fn git(dir: &Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t.test", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[test]
    fn a_git_dependency_that_is_a_yawn_project_is_compiled_with_the_app() {
        if !git(Path::new("."), &["--version"]) {
            return;
        }
        let base = std::env::temp_dir().join(format!("yawn-vendor-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (lib, app) = (base.join("lib"), base.join("app"));
        for d in [&lib, &app] {
            fs::create_dir_all(d.join("src")).unwrap();
        }
        fs::write(
            lib.join("Cargo.toml"),
            "[package]\nname = \"gitlib\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nhelper = { path = \"helper\" }\n",
        )
        .unwrap();
        fs::create_dir_all(lib.join("helper/src")).unwrap();
        fs::write(
            lib.join("helper/Cargo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(lib.join("helper/src/lib.rs"), "").unwrap();
        fs::write(lib.join("Yawn.toml"), "").unwrap();
        fs::write(lib.join("src/lib.rs"), "yawn::rsx_modules!();\npub use crate::card::Card;\n")
            .unwrap();
        fs::write(
            lib.join("src/card.rsx"),
            "component Card(title: String, size: u32 = 4) {\n    <view><div class=\"card\">{title}</div></view>\n}\n",
        )
        .unwrap();
        assert!(git(&lib, &["init", "-q"]));
        assert!(git(&lib, &["add", "."]));
        assert!(git(&lib, &["commit", "-q", "-m", "lib"]));
        let path = crate::project::slashed(&lib);
        let url = if path.starts_with('/') {
            format!("file://{path}")
        } else {
            format!("file:///{path}")
        };
        fs::write(
            app.join("Cargo.toml"),
            format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\ngitlib = {{ git = \"{url}\" }}\n"),
        )
        .unwrap();
        fs::write(app.join("Yawn.toml"), "").unwrap();
        fs::write(
            app.join("src/main.rsx"),
            "use gitlib::Card;\n\ncomponent App() {\n    <view><Card title=\"hi\" /></view>\n}\n",
        )
        .unwrap();
        if let Err(e) = find(&app) {
            panic!("{e}");
        }
        let libs = crate::project::libraries(&app);
        assert_eq!(libs.len(), 1, "{libs:?}");
        let copy = &libs[0];
        assert!(copy.starts_with(fs::canonicalize(app.join(DIR)).unwrap()), "{copy:?}");
        assert!(copy.join("Yawn.toml").is_file() && copy.join("src/card.rsx").is_file());
        assert!(!copy.join(".git").exists());
        let copied = fs::read_to_string(copy.join("Cargo.toml")).unwrap();
        assert!(!copied.contains("[workspace]"), "{copied}");
        // the sibling crate of the repository is asked from the repository, not from beside the copy
        let t: Table = copied.parse().unwrap();
        assert_eq!(t["dependencies"]["helper"]["git"].as_str(), Some(url.as_str()), "{copied}");
        crate::project::compile_project_with(&app, false).unwrap();
        assert!(copy.join(".yawn/rsx/card.rs").is_file());
        let main = fs::read_to_string(app.join(".yawn/client.rs")).unwrap();
        assert!(main.contains("Card::__default_size"), "{main}");
        let manifest = fs::read_to_string(app.join(".yawn/Cargo.toml")).unwrap();
        assert!(manifest.contains(".yawn/libs/gitlib-0.1.0"), "{manifest}");
        assert!(!manifest.contains("git = "), "{manifest}");
        let resolved =
            std::process::Command::new(std::env::var_os("CARGO").unwrap_or("cargo".into()))
                .args(["metadata", "--format-version", "1", "--manifest-path"])
                .arg(app.join(".yawn/Cargo.toml"))
                .output()
                .unwrap();
        assert!(resolved.status.success(), "{}", String::from_utf8_lossy(&resolved.stderr));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_path_within_a_git_repository_names_the_repository_in_the_copy() {
        let repo = std::env::temp_dir().join(format!("yawn-vendor-git-{}", std::process::id()));
        for name in ["web", "image"] {
            fs::create_dir_all(repo.join(name)).unwrap();
        }
        let git = HashMap::from([(
            repo.join("web"),
            "git+https://example.com/yawn?branch=a%2Fb#0123".to_string(),
        )]);
        let manifest = "[package]\nname = \"image\"\n[dependencies]\nyawn-web = { path = \"../web\", version = \"0.3\" }\n[target.'cfg(unix)'.dependencies]\nweb = { path = \"../web\", package = \"yawn-web\", features = [\"http\"] }\n";
        let text = standalone(manifest, &[], &repo.join("image"), &git);
        fs::remove_dir_all(&repo).unwrap();
        let t: Table = text.parse().unwrap();
        for dep in
            [&t["dependencies"]["yawn-web"], &t["target"]["cfg(unix)"]["dependencies"]["web"]]
        {
            assert_eq!(dep["git"].as_str(), Some("https://example.com/yawn"), "{text}");
            assert_eq!(dep["branch"].as_str(), Some("a/b"), "{text}");
            assert!(dep.get("path").is_none(), "{text}");
        }
    }
}
