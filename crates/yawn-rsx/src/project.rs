use crate::SourceMap;
use crate::diag::Diagnostic;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Where generated code goes, relative to the project root
pub const OUT_DIR: &str = ".yawn/rsx";

const DEV_PID: &str = ".yawn/dev.pid";

/// Marks the project as being served by `yawn dev` for as long as it lives: that process keeps the
/// generated files current (in its own form), so other writers of them (the language server) leave
/// them alone
pub struct DevMark(PathBuf);

impl DevMark {
    pub fn new(root: &Path) -> DevMark {
        let file = root.join(DEV_PID);
        if let Some(dir) = file.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let _ = fs::write(&file, std::process::id().to_string());
        DevMark(file)
    }
}

impl DevMark {
    /// Writes the mark again if it went away (the `.yawn` folder was deleted while this runs)
    pub fn refresh(root: &Path) {
        let file = root.join(DEV_PID);
        if !file.exists() {
            if let Some(dir) = file.parent() {
                let _ = fs::create_dir_all(dir);
            }
            let _ = fs::write(&file, std::process::id().to_string());
        }
    }
}

impl Drop for DevMark {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Whether a `yawn dev` of the project is running
pub fn dev_running(root: &Path) -> bool {
    let Some(pid) =
        fs::read_to_string(root.join(DEV_PID)).ok().and_then(|t| t.trim().parse::<u32>().ok())
    else {
        return false;
    };
    if cfg!(target_os = "linux") {
        Path::new("/proc").join(pid.to_string()).exists()
    } else {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}
/// The entry point of a project
pub const ENTRY: &str = "main.rsx";
/// Generated crate roots (client: WASM library, server: binary) for a project with an entry point
pub const CLIENT_ROOT: &str = ".yawn/client.rs";
pub const SERVER_ROOT: &str = ".yawn/server.rs";

/// The client crate root generated from the Rust of `main.rsx`: that code, then the other modules,
/// then the mount of `App`
pub fn client_root(root: &Path, main_rust: &str) -> String {
    let mut body = String::new();
    for line in main_rust.lines() {
        body.push_str(&path_mod(root, line));
        body.push('\n');
    }
    let api = match crate::api::scan(root) {
        Ok(e) if !e.is_empty() => {
            crate::api::mod_decl(&root.join(OUT_DIR).join(crate::api::MODULE_DIR))
        }
        _ => String::new(),
    };
    format!(
        "{body}{}{api}\ninclude!(\"rsx/modules.rs\");\n\n#[cfg(target_arch = \"wasm32\")]\nyawn::client!(App);\n",
        server_mod(root)
    )
}

fn server_file(root: &Path) -> Option<PathBuf> {
    let src = root.join("src");
    [src.join("server.rs"), src.join("server").join("mod.rs")].into_iter().find(|f| f.is_file())
}

fn server_mod(root: &Path) -> String {
    match server_file(root) {
        Some(f) => format!(
            "\n#[cfg(not(target_arch = \"wasm32\"))]\n#[path = {:?}]\npub mod server;\n",
            slashed(&crate::mirror::redirect(&f))
        ),
        None => String::new(),
    }
}

/// A path as written in a generated `#[path]`: forward slashes on every system, which Rust accepts on
/// Windows too, so the generated code reads the same everywhere
pub(crate) fn slashed(p: &Path) -> String {
    let s = p.to_string_lossy();
    if !cfg!(windows) {
        return s.into_owned();
    }
    let s = s.replace('\\', "/");
    // `canonicalize` answers `\\?\C:\...` there, which Cargo does not read in a manifest
    match s.strip_prefix("//?/") {
        Some(rest) if !rest.starts_with("UNC/") => rest.to_string(),
        _ => s,
    }
}

fn path_mod(root: &Path, line: &str) -> String {
    path_mod_in(&root.join("src"), line)
}

fn path_mod_in(dir: &Path, line: &str) -> String {
    let t = line.trim_start();
    let rest = t.strip_prefix("pub(crate) ").or_else(|| t.strip_prefix("pub ")).unwrap_or(t);
    let Some(name) = rest.strip_prefix("mod ").and_then(|r| r.trim_end().strip_suffix(';')) else {
        return line.to_string();
    };
    if !is_ident(name.trim()) || line.len() != t.len() {
        return line.to_string();
    }
    for file in [dir.join(format!("{}.rs", name.trim())), dir.join(name.trim()).join("mod.rs")] {
        if file.is_file() {
            return format!("#[path = {:?}] {line}", slashed(&crate::mirror::redirect(&file)));
        }
    }
    line.to_string()
}

/// The server binary; `fn_modules` are the modules with server functions (`[]` is `main.rsx`)
fn server_root(root: &Path, fn_modules: &[Vec<String>]) -> String {
    let api = if crate::api::scan(root).is_ok_and(|e| e.iter().any(|e| !e.methods.is_empty())) {
        "let app = app.merge(yawn_app::api::router());\n    "
    } else {
        ""
    };
    let mut fns = String::new();
    if !fn_modules.is_empty() {
        fns.push_str("let fns = ::yawn::server::axum::Router::new();\n    ");
        for m in fn_modules {
            let path: String = m.iter().map(|p| format!("::{p}")).collect();
            fns.push_str(&format!("let fns = yawn_app{path}::__yawn_server_fns(fns);\n    "));
        }
        fns.push_str(
            "let fns = ::yawn::fns::batch_route(fns);\n    let app = app.merge(fns);\n    ",
        );
    }
    let configure = if server_file(root).is_some() {
        "let app = yawn_app::server::configure(app);\n    "
    } else {
        ""
    };
    format!(
        "// @generated by yawn-rsx for src/main.rsx. Do not edit; changes are overwritten.\nfn main() -> std::process::ExitCode {{\n    let app = yawn::server::App::new(env!(\"CARGO_PKG_NAME\")).ssr::<yawn_app::App>();\n    {api}{fns}{configure}app.start()\n}}\n"
    )
}

/// Combined CSS of all `<style>` blocks; served by the dev server as `/pkg/rsx.css`
pub const CSS_FILE: &str = "target/yawn/dist/pkg/rsx.css";

/// A diagnostic together with the file it belongs to
#[derive(Debug, Clone)]
pub struct FileDiagnostic {
    /// Path relative to the project root, with `/` separators
    pub path: String,
    pub source: String,
    pub diagnostic: Diagnostic,
}

impl FileDiagnostic {
    pub fn render(&self) -> String {
        self.diagnostic.render(&self.path, &self.source)
    }

    pub fn render_warning(&self) -> String {
        self.diagnostic.render_as("warning", &self.path, &self.source)
    }
}

/// The selectors in `<style>` blocks that match no element of their component, in every `.rsx`
/// file of the project
pub fn style_warnings(root: &Path) -> Vec<FileDiagnostic> {
    let mut out = Vec::new();
    for rel in find_sources(root) {
        let Ok(source) = fs::read_to_string(root.join("src").join(&rel)) else { continue };
        let path = format!("src/{rel}");
        for diagnostic in crate::style_warnings(&source, &path) {
            out.push(FileDiagnostic { path: path.clone(), source: source.clone(), diagnostic });
        }
    }
    out
}

#[derive(Debug, Default, Clone)]
pub struct Report {
    /// Source files (relative, `/`) compiled
    pub sources: Vec<String>,
    /// Generated files that changed on disk; unchanged ones are left alone so cargo doesn't
    /// rebuild
    pub written: usize,
}

/// Whether `src/routes/` is turned into routes: on unless `Yawn.toml` has `[router] folders =
/// false`
pub fn folders_enabled(root: &Path) -> bool {
    fs::read_to_string(root.join("Yawn.toml"))
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("router")?.get("folders")?.as_bool())
        .unwrap_or(true)
}

/// Name of the generated file (without `.rs`) for the `.rsx` file `stem` (below `src/`, no
/// extension): the stem itself, except in `src/routes/` where `[id]` is `param_id` and so on
pub fn generated_stem(root: &Path, stem: &str) -> String {
    if stem.starts_with("routes/")
        && folders_enabled(root)
        && let Ok(r) = crate::routes::analyze(stem, "_")
    {
        return r.module.join("/");
    }
    stem.to_string()
}

/// Whether the project has route files that folder routing will use
pub fn uses_routes(root: &Path) -> bool {
    folders_enabled(root) && find_sources(root).iter().any(|s| s.starts_with("routes/"))
}

/// URLs of the pages in `src/routes/` without parameters, the ones a static build renders by itself
pub fn static_pages(root: &Path) -> Vec<String> {
    if !folders_enabled(root) {
        return Vec::new();
    }
    let mut out: Vec<String> = find_sources(root)
        .iter()
        .filter_map(|rel| {
            let stem = rel.strip_suffix(".rsx").filter(|s| s.starts_with("routes/"))?;
            let route = crate::routes::analyze(stem, "_").ok()?;
            let crate::routes::Kind::Page(page) = route.kind else { return None };
            let mut segs = route.dirs;
            segs.extend(page.split('/').filter(|s| !s.is_empty()).map(str::to_string));
            if segs.iter().any(|s| s.starts_with([':', '*'])) {
                return None;
            }
            Some(format!("/{}", segs.join("/")))
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn out_dir(root: &Path) -> PathBuf {
    root.join(OUT_DIR)
}

/// All `.rsx` files below `src/`, sorted, as paths relative to `src/` using `/`
pub fn find_sources(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            let path = e.path();
            if path.is_dir() {
                walk(&path, &rel, out);
            } else if name.ends_with(".rsx") {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(&root.join("src"), "", &mut out);
    out
}

fn problem(path: &str, message: String) -> FileDiagnostic {
    FileDiagnostic {
        path: path.to_string(),
        source: String::new(),
        diagnostic: Diagnostic::new(message, 0..0),
    }
}

type FileStamp = (std::time::SystemTime, u64);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let m = fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// What compiling one file gave, valid while its text and the components it may call stay the same
#[derive(Clone)]
struct CachedFile {
    stamp: Option<FileStamp>,
    source: u64,
    known: u64,
    mirror: bool,
    rust: String,
    css: String,
    map: String,
    server_fns: bool,
    written: Option<(PathBuf, FileStamp, PathBuf, FileStamp)>,
}

/// The files compiled earlier in this process: `yawn dev` compiles the whole project after every
/// save, and almost every file is the same as the time before
fn compiled_files() -> &'static std::sync::Mutex<BTreeMap<PathBuf, CachedFile>> {
    static FILES: std::sync::OnceLock<std::sync::Mutex<BTreeMap<PathBuf, CachedFile>>> =
        std::sync::OnceLock::new();
    FILES.get_or_init(Default::default)
}

#[derive(Clone)]
struct CachedHeader {
    stamp: Option<FileStamp>,
    key: u64,
    headers: Vec<(String, crate::codegen::Known)>,
    preload: bool,
}

type Headers = std::sync::Mutex<BTreeMap<PathBuf, CachedHeader>>;

/// The component headers of the files read earlier, by file and text
fn header_cache() -> &'static Headers {
    static HEADERS: std::sync::OnceLock<Headers> = std::sync::OnceLock::new();
    HEADERS.get_or_init(Default::default)
}

fn cached_header(file: &Path) -> Option<CachedHeader> {
    let stamp = file_stamp(file);
    if let Some(st) = stamp
        && let Ok(c) = header_cache().lock()
        && let Some(h) = c.get(file)
        && h.stamp == Some(st)
    {
        return Some(h.clone());
    }
    let text = fs::read_to_string(file).ok()?;
    let key = hash_of(&text);
    if let Ok(mut c) = header_cache().lock()
        && let Some(h) = c.get_mut(file)
        && h.key == key
    {
        h.stamp = stamp;
        return Some(h.clone());
    }
    let headers: Vec<(String, crate::codegen::Known)> = crate::parser::headers(&text)
        .into_iter()
        .map(|h| (h.name, crate::codegen::Known { defaults: h.defaults, into: h.into }))
        .collect();
    let preload = crate::routes::declares_preload(&text);
    let entry = CachedHeader { stamp, key, headers, preload };
    if let Ok(mut c) = header_cache().lock() {
        c.insert(file.to_path_buf(), entry.clone());
    }
    Some(entry)
}

fn hash_of(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// A source file compiled, mirrored and written, ready for the project to take in
struct Prepared {
    css: String,
    server_fns: bool,
    wrote: Result<bool, String>,
}

/// Everything that is done to one file on its own: compiling it (or taking the earlier result), the
/// mirror's changes to the code, and writing the code and the map next to each other
fn prepare_file(
    root: &Path,
    out: &Path,
    display: &str,
    source: Option<&str>,
    stem: &str,
    known: &crate::codegen::Registry,
    known_key: u64,
) -> Result<Prepared, Diagnostic> {
    let known_key = known_key ^ crate::mirror::taint_state(root);
    let abs = root.join(display);
    let mirror_on = crate::mirror::active(root);
    let rs_path = out.join(format!("{stem}.rs"));
    let map_path = out.join(format!("{stem}.map"));
    let stamp = file_stamp(&abs);
    if let Some(st) = stamp
        && let Ok(c) = compiled_files().lock()
        && let Some(f) = c.get(&abs)
        && f.stamp == Some(st)
        && f.known == known_key
        && f.mirror == mirror_on
        && let Some((wr_rs, st_rs, wr_map, st_map)) = &f.written
        && *wr_rs == rs_path
        && *wr_map == map_path
        && file_stamp(&rs_path) == Some(*st_rs)
        && file_stamp(&map_path) == Some(*st_map)
    {
        return Ok(Prepared { css: f.css.clone(), server_fns: f.server_fns, wrote: Ok(false) });
    }
    let owned_source;
    let source = match source {
        Some(s) => s,
        None => {
            owned_source = fs::read_to_string(&abs).unwrap_or_default();
            &owned_source
        }
    };
    let source_key = hash_of(source);
    let cached = compiled_files().lock().ok().and_then(|c| {
        c.get(&abs)
            .filter(|f| f.source == source_key && f.known == known_key && f.mirror == mirror_on)
            .cloned()
    });
    let (mirrored, css, map_text, server_fns) = match cached {
        Some(f) => (f.rust, f.css, f.map, f.server_fns),
        None => {
            let mut c = crate::compile_with(source, display, known)?;
            if let Some(route) = display.strip_prefix("src/").and_then(|d| d.strip_suffix(".rsx"))
                && route.starts_with("routes/")
                && folders_enabled(root)
            {
                c.rust.push_str(&crate::routes::url_fn(route, source));
            }
            let map = SourceMap { source: display.to_string(), ..c.map }.to_text();
            let mirrored = crate::mirror::generated(root, c.rust, &format!("rsx/{stem}"));
            (mirrored, c.css, map, c.server_fns)
        }
    };
    let wrote = write_if_changed(&rs_path, &mirrored)
        .and_then(|a| write_if_changed(&map_path, &map_text).map(|b| a || b))
        .map_err(|e| e.to_string());
    let written = if wrote.is_ok() {
        file_stamp(&rs_path).zip(file_stamp(&map_path)).map(|(a, b)| (rs_path, a, map_path, b))
    } else {
        None
    };
    if let Ok(mut files) = compiled_files().lock() {
        files.insert(
            abs,
            CachedFile {
                stamp,
                source: source_key,
                known: known_key,
                mirror: mirror_on,
                rust: mirrored,
                css: css.clone(),
                map: map_text,
                server_fns,
                written,
            },
        );
    }
    Ok(Prepared { css, server_fns, wrote })
}

/// The files that are sure to be taken in, done on all the cores at once: what the loop over the
/// sources then has left is putting the results together in order. A file the loop is to turn down
/// (a name that clashes, a route that does not analyze) is left out, and so is anything it would
/// write over
fn prepare_all(
    root: &Path,
    out: &Path,
    sources: &[String],
    folders: bool,
    known: &crate::codegen::Registry,
    known_key: u64,
    modules: &BTreeMap<Vec<String>, PathBuf>,
) -> std::collections::HashMap<String, Result<Prepared, Diagnostic>> {
    struct Job {
        rel: String,
        display: String,
        stem: String,
    }
    let mut claimed: std::collections::BTreeSet<Vec<String>> = std::collections::BTreeSet::new();
    let mut jobs: Vec<Job> = Vec::new();
    for rel in sources {
        if rel == ENTRY {
            continue;
        }
        let display = format!("src/{rel}");
        let stem = rel.trim_end_matches(".rsx");
        let abs = root.join(&display);
        let module: Vec<String> = if folders && rel.starts_with("routes/") {
            let component = crate::routes::component_name(stem);
            let Some(hdr) = cached_header(&abs) else { continue };
            if !hdr.headers.iter().any(|(name, _)| name == &component) {
                continue;
            }
            match crate::routes::analyze(stem, &component) {
                Ok(r) => r.module,
                Err(_) => continue,
            }
        } else {
            let module: Vec<String> = stem.split('/').map(str::to_string).collect();
            if module.iter().any(|m| !is_ident(m)) {
                continue;
            }
            module
        };
        if modules.contains_key(&module) || !claimed.insert(module.clone()) {
            continue;
        }
        let stem = module.join("/");
        if root.join("src").join(format!("{stem}.rs")).exists()
            || root.join("src").join(&stem).join("mod.rs").exists()
        {
            continue;
        }
        jobs.push(Job { rel: rel.clone(), display, stem });
    }
    let results = std::sync::Mutex::new(std::collections::HashMap::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let workers =
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(jobs.len());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let spawned =
                std::thread::Builder::new().stack_size(64 << 20).spawn_scoped(scope, || {
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(job) = jobs.get(i) else { break };
                        let done = prepare_file(
                            root,
                            out,
                            &job.display,
                            None,
                            &job.stem,
                            known,
                            known_key,
                        );
                        results
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(job.rel.clone(), done);
                    }
                });
            let _ = spawned;
        }
    });
    results.into_inner().unwrap_or_else(|e| e.into_inner())
}

fn write_if_changed(path: &Path, content: &str) -> std::io::Result<bool> {
    if fs::read_to_string(path).is_ok_and(|old| old == content) {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!(
        ".{}.yawn-tmp",
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    ));
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)?;
    Ok(true)
}

/// Compiles all `.rsx` files of the project at `root`
pub fn compile_project(root: &Path) -> Result<Report, Vec<FileDiagnostic>> {
    compile_project_with(root, split_enabled(root))
}

/// Whether development splits the project into crates: on unless `Yawn.toml` has `[dev] split =
/// false`
pub fn split_enabled(root: &Path) -> bool {
    fs::read_to_string(root.join("Yawn.toml"))
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("dev")?.get("split")?.as_bool())
        .unwrap_or(true)
}

/// Whether development lets a running page swap component bodies: on unless `Yawn.toml` has
/// `[dev] dynamic = false` (see `yawn::dynamic`)
pub fn dynamic_enabled(root: &Path) -> bool {
    fs::read_to_string(root.join("Yawn.toml"))
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("dev")?.get("dynamic")?.as_bool())
        .unwrap_or(true)
}

fn path_dependencies_of(root: &Path) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(root.join("Cargo.toml")) else {
        return vec![];
    };
    let Ok(manifest) = text.parse::<toml::Table>() else {
        return vec![];
    };
    let mut tables: Vec<&toml::Table> = ["dependencies", "build-dependencies"]
        .iter()
        .filter_map(|k| manifest.get(*k)?.as_table())
        .collect();
    if let Some(targets) = manifest.get("target").and_then(|t| t.as_table()) {
        tables.extend(targets.values().filter_map(|t| t.get("dependencies")?.as_table()));
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for deps in tables {
        for dep in deps.values() {
            let Some(path) = dep.as_table().and_then(|t| t.get("path")).and_then(|p| p.as_str())
            else {
                continue;
            };
            let dir = root.join(path);
            if dir.is_dir() {
                let dir = fs::canonicalize(&dir).unwrap_or(dir);
                if !out.contains(&dir) {
                    out.push(dir);
                }
            }
        }
    }
    out
}

/// Library crates of the project: dependencies in its `Cargo.toml` that are Yawn projects of their
/// own (they have a `Yawn.toml`). Those from a registry or a git repository are copies in
/// `.yawn/libs/` (see [`crate::vendor`]).
pub fn libraries(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = path_dependencies_of(root)
        .into_iter()
        .filter(|dir| dir.join("Yawn.toml").is_file())
        .collect();
    for lib in crate::vendor::libs(root) {
        if !out.contains(&lib.dir) {
            out.push(lib.dir);
        }
    }
    out
}

/// The crates the project is built from besides itself and its component libraries: path
/// dependencies that are plain Rust crates (a shared model, a text renderer), followed through the
/// dependencies of the libraries and of each other
pub fn source_crates(root: &Path) -> Vec<PathBuf> {
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut seen: Vec<PathBuf> = vec![root.clone()];
    let mut queue = vec![root];
    let mut out = Vec::new();
    while let Some(dir) = queue.pop() {
        for dep in path_dependencies_of(&dir) {
            if seen.contains(&dep) {
                continue;
            }
            seen.push(dep.clone());
            queue.push(dep.clone());
            if !dep.join("Yawn.toml").is_file() {
                out.push(dep);
            }
        }
    }
    out
}

/// The packages that are the application's own code, as cargo names them: the component libraries,
/// the plain path crates, and the crates a split project is cut into
pub fn app_packages(root: &Path) -> Vec<String> {
    let framework = |name: &str| {
        name == "yawn"
            || (name.starts_with("yawn-") && !name.starts_with(crate::manifest::MEMBER_PREFIX))
    };
    let mut out: Vec<String> = Vec::new();
    for dir in libraries(root).into_iter().chain(source_crates(root)) {
        if let Some(name) = crate::manifest::package_name(&dir).filter(|n| !framework(n))
            && !out.contains(&name)
        {
            out.push(name);
        }
    }
    // the generated members of a split project (`.yawn/crates/<dir>/Cargo.toml`)
    if let Ok(entries) = fs::read_dir(root.join(".yawn").join("crates")) {
        for entry in entries.flatten() {
            if let Some(name) = crate::manifest::package_name(&entry.path())
                && !out.contains(&name)
            {
                out.push(name);
            }
        }
    }
    out
}

/// [`compile_project`] with the split decided by the caller: `yawn build` passes `false` (one
/// crate, see `split`)
type Checkpoint = *mut (dyn FnMut() + 'static);

thread_local! {
    static CHECKPOINT: std::cell::Cell<Option<Checkpoint>> = const { std::cell::Cell::new(None) };
}

struct CheckpointGuard;

impl Drop for CheckpointGuard {
    fn drop(&mut self) {
        CHECKPOINT.with(|c| c.set(None));
    }
}

pub fn compile_project_checkpoint(
    root: &Path,
    after_files: &mut dyn FnMut(),
) -> Result<Report, Vec<FileDiagnostic>> {
    let erased: Checkpoint = unsafe {
        std::mem::transmute::<*mut (dyn FnMut() + '_), Checkpoint>(after_files as *mut _)
    };
    CHECKPOINT.with(|c| c.set(Some(erased)));
    let _guard = CheckpointGuard;
    compile_project(root)
}

fn checkpoint() {
    if let Some(cp) = CHECKPOINT.with(|c| c.get()) {
        unsafe { (*cp)() }
    }
}

pub fn compile_project_with(root: &Path, split: bool) -> Result<Report, Vec<FileDiagnostic>> {
    let dynamic = split && dynamic_enabled(root);
    let mirror = dynamic && crate::mirror::enabled(root);
    let stamp_path = root.join(".yawn").join("rsx.stamp");
    let fp = project_fingerprint(root, split, dynamic, mirror);
    if let Some(report) = check_project_stamp(root, &stamp_path, &fp) {
        crate::codegen::set_dynamic(dynamic);
        crate::mirror::begin(root, mirror, root);
        return Ok(report);
    }
    if mirror && !crate::mirror::hot_pub(root) {
        // what a public function is called from is looked for in the libraries too, and the libraries
        // compile first
        let mut dirs = vec![root.join("src")];
        dirs.extend(libraries(root).into_iter().map(|l| l.join("src")));
        crate::hotfn::index_words(&dirs);
    }
    let result = compile_tree(root, split, dynamic, mirror, root);
    if let Ok(report) = &result {
        write_project_stamp(&stamp_path, &fp, report);
    }
    result
}

fn project_fingerprint(root: &Path, split: bool, dynamic: bool, mirror: bool) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    split.hash(&mut h);
    dynamic.hash(&mut h);
    mirror.hash(&mut h);
    if let Ok(exe) = std::env::current_exe() {
        file_stamp(&exe).hash(&mut h);
    }
    fn hash_dir(dir: &Path, h: &mut impl Hasher) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            if p.is_dir() {
                e.file_name().hash(h);
                hash_dir(&p, h);
            } else if p.extension().is_some_and(|x| x == "rsx" || x == "rs") {
                e.file_name().hash(h);
                if let Ok(m) = e.metadata() {
                    m.len().hash(h);
                    m.modified().ok().hash(h);
                }
            }
        }
    }
    let mut roots = vec![root.to_path_buf()];
    roots.extend(libraries(root));
    for r in roots {
        r.hash(&mut h);
        file_stamp(&r.join("Cargo.toml")).hash(&mut h);
        file_stamp(&r.join("Yawn.toml")).hash(&mut h);
        file_stamp(&root.join(yawn_taint::heal::CACHE)).hash(&mut h);
        hash_dir(&r.join("src"), &mut h);
    }
    format!("# {:016x}", h.finish())
}

fn check_project_stamp(root: &Path, stamp_path: &Path, fp: &str) -> Option<Report> {
    if !root.join(OUT_DIR).join("modules.rs").is_file() {
        return None;
    }
    if root.join("src").join(ENTRY).is_file()
        && (!root.join(crate::manifest::MANIFEST).is_file()
            || !root.join(CLIENT_ROOT).is_file()
            || !root.join(SERVER_ROOT).is_file())
    {
        return None;
    }
    if root.join("src").join(ENTRY).is_file() && !crate::assets::check(root).is_empty() {
        return None;
    }
    let text = fs::read_to_string(stamp_path).ok()?;
    let mut lines = text.lines();
    if lines.next()? != fp {
        return None;
    }
    let sources: Vec<String> = lines.map(str::to_string).collect();
    Some(Report { sources, written: 0 })
}

fn write_project_stamp(stamp_path: &Path, fp: &str, report: &Report) {
    if let Some(parent) = stamp_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut text = String::with_capacity(fp.len() + report.sources.len() * 32 + 2);
    text.push_str(fp);
    text.push('\n');
    for s in &report.sources {
        text.push_str(s);
        text.push('\n');
    }
    let _ = fs::write(stamp_path, text);
}

/// Updates the fingerprint header of `.yawn/rsx.stamp` after an incremental plain-`.rs` mirror
/// refresh (`mirror::refresh_plain`), keeping the previously recorded `.rsx` source list intact.
pub fn refresh_project_stamp(root: &Path) {
    let stamp_path = root.join(".yawn").join("rsx.stamp");
    let Ok(old) = fs::read_to_string(&stamp_path) else {
        return;
    };
    let Some((_, rest)) = old.split_once('\n') else {
        return;
    };
    let split = split_enabled(root);
    let dynamic = split && dynamic_enabled(root);
    let mirror = dynamic && crate::mirror::enabled(root);
    let fp = project_fingerprint(root, split, dynamic, mirror);
    let mut text = String::with_capacity(fp.len() + 1 + rest.len());
    text.push_str(&fp);
    text.push('\n');
    text.push_str(rest);
    let _ = fs::write(&stamp_path, text);
}

/// The project and its libraries, which are compiled the way the project is: a dev build with
/// replaceable functions has them in its libraries too
fn compile_tree(
    root: &Path,
    split: bool,
    dynamic: bool,
    mirror: bool,
    config: &Path,
) -> Result<Report, Vec<FileDiagnostic>> {
    // component libraries first: the project's own files use them
    let mut lib_errors = Vec::new();
    let mut lib_report = Report::default();
    for lib in libraries(root) {
        let name = lib.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        match compile_tree(&lib, false, dynamic, mirror, config) {
            Ok(r) => {
                lib_report.written += r.written;
                lib_report.sources.extend(r.sources.into_iter().map(|s| format!("{name}/{s}")));
            }
            Err(errs) => lib_errors.extend(errs.into_iter().map(|mut e| {
                e.path = format!("{name}/{}", e.path);
                e
            })),
        }
    }
    match compile_own(root, split, dynamic, mirror, config) {
        Ok(mut report) => {
            report.written += lib_report.written;
            report.sources.extend(lib_report.sources);
            if lib_errors.is_empty() { Ok(report) } else { Err(lib_errors) }
        }
        Err(mut errs) => {
            lib_errors.append(&mut errs);
            Err(lib_errors)
        }
    }
}

fn compile_own(
    root: &Path,
    split: bool,
    dynamic: bool,
    mirror: bool,
    config: &Path,
) -> Result<Report, Vec<FileDiagnostic>> {
    crate::codegen::set_dynamic(dynamic);
    crate::mirror::begin(root, mirror, config);
    let out = out_dir(root);
    let sources = find_sources(root);
    let mut errors = Vec::new();
    let mut report = Report::default();
    // module path -> generated file
    let mut modules: BTreeMap<Vec<String>, PathBuf> = BTreeMap::new();
    let mut keep: Vec<PathBuf> = Vec::new();
    let mut css = String::new();

    // which props of which components may be left out, read from every file before any is compiled
    let mut known = crate::codegen::Registry::new();
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut twice: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    // components of the project's libraries are called from its files, so their defaults count too
    let mut header_files: Vec<PathBuf> =
        sources.iter().map(|rel| root.join(format!("src/{rel}"))).collect();
    for lib in libraries(root) {
        header_files
            .extend(find_sources(&lib).into_iter().map(|rel| lib.join(format!("src/{rel}"))));
    }
    for file in &header_files {
        if let Some(hdr) = cached_header(file) {
            for (name, entry) in hdr.headers {
                if !seen.insert(name.clone()) {
                    twice.insert(name.clone());
                }
                if !entry.defaults.is_empty() || !entry.into.is_empty() {
                    known.insert(name, entry);
                }
            }
        }
    }
    // two components of one name can't be told apart at a call site: leaving a prop out is an error there
    known.retain(|name, _| !twice.contains(name));
    let known_key = hash_of(&format!("{known:?}{dynamic}"));
    let mut has_entry = false;
    let mut client_text: Option<String> = None;
    let mut router = false;
    let folders = folders_enabled(root);
    let mut route_files: Vec<crate::routes::Route> = Vec::new();
    let mut fn_modules: Vec<Vec<String>> = Vec::new();
    let mut prepared = prepare_all(root, &out, &sources, folders, &known, known_key, &modules);
    for rel in &sources {
        let display = format!("src/{rel}");
        let stem = rel.trim_end_matches(".rsx");
        if rel == ENTRY {
            has_entry = true;
            let source = match fs::read_to_string(root.join(&display)) {
                Ok(s) => s,
                Err(e) => {
                    errors.push(problem(&display, format!("cannot read file: {e}")));
                    continue;
                }
            };
            if !crate::parser::headers(&source).iter().any(|h| h.name == "App") {
                errors.push(FileDiagnostic {
                    path: display,
                    source,
                    diagnostic: Diagnostic::new("`src/main.rsx` must declare `component App()`: it is the component the browser mounts", 0..0),
                });
                continue;
            }
            match crate::compile_with(&source, &display, &known) {
                Ok(c) => {
                    css.push_str(&c.css);
                    let map_path = out.join("main.map");
                    let map_text = SourceMap { source: display.clone(), ..c.map }.to_text();
                    // the client root is written below, once the module list is known (the split may move modules out of it)
                    client_text = Some(client_root(root, &c.rust));
                    if c.server_fns {
                        fn_modules.push(Vec::new());
                    }
                    match write_if_changed(&map_path, &map_text) {
                        Ok(changed) => report.written += changed as usize,
                        Err(e) => errors
                            .push(problem(&display, format!("cannot write generated code: {e}"))),
                    }
                    if let Err(problems) = crate::api::scan(root) {
                        for (path, message) in problems {
                            errors.push(problem(&path, message));
                        }
                    }
                    errors.extend(crate::assets::check(root));
                    router = folders && sources.iter().any(|s| s.starts_with("routes/"));
                    for old in
                        ["src/lib.rs", "src/main.rs", "src/.yawn-client.rs", "src/.yawn-server.rs"]
                    {
                        let path = root.join(old);
                        if fs::read_to_string(&path).is_ok_and(|t| t.starts_with("// @generated")) {
                            // left by an earlier version, which wrote the crate roots into src/
                            let _ = fs::remove_file(&path);
                        } else if (old.ends_with("lib.rs") || old.ends_with("main.rs"))
                            && path.is_file()
                        {
                            errors.push(problem(old, format!("`{old}` would be ignored: with `src/main.rsx` the crate roots are generated; delete it or `src/main.rsx`")));
                        }
                    }
                    keep.push(map_path);
                    report.sources.push(display);
                }
                Err(diagnostic) => {
                    errors.push(FileDiagnostic { path: display, source, diagnostic })
                }
            }
            continue;
        }
        let abs = root.join(&display);
        let module: Vec<String> = if folders && rel.starts_with("routes/") {
            let component = crate::routes::component_name(stem);
            let hdr = match cached_header(&abs) {
                Some(h) => h,
                None => {
                    let msg = fs::read_to_string(&abs)
                        .err()
                        .map(|e| format!("cannot read file: {e}"))
                        .unwrap_or_else(|| "cannot read file".into());
                    errors.push(problem(&display, msg));
                    continue;
                }
            };
            if !hdr.headers.iter().any(|(name, _)| name == &component) {
                let source = fs::read_to_string(&abs).unwrap_or_default();
                errors.push(FileDiagnostic {
                    path: display,
                    source,
                    diagnostic: Diagnostic::new(format!("a route file must declare the component `{component}`, named after the file: `component {component}() {{ ... }}`"), 0..0),
                });
                continue;
            }
            match crate::routes::analyze(stem, &component) {
                Ok(mut r) => {
                    r.preload = hdr.preload;
                    let module = r.module.clone();
                    route_files.push(r);
                    module
                }
                Err(e) => {
                    errors.push(problem(&display, e));
                    continue;
                }
            }
        } else {
            let module: Vec<String> = stem.split('/').map(str::to_string).collect();
            if let Some(bad) = module.iter().find(|m| !is_ident(m)) {
                errors.push(problem(&display, format!("`{bad}` is not a valid Rust module name; rename the file (letters, digits, `_`)")));
                continue;
            }
            module
        };
        if modules.contains_key(&module) {
            errors.push(problem(
                &display,
                format!("another file is already module `{}`", module.join("::")),
            ));
            continue;
        }
        // generated files are named after the module (`[id].rsx` is `param_id.rs`)
        let stem = &module.join("/");
        let rust_name = format!("{stem}.rs");
        if root.join("src").join(&rust_name).exists()
            || root.join("src").join(stem).join("mod.rs").exists()
        {
            errors.push(problem(
                &display,
                format!(
                    "`src/{rust_name}` already exists: both would be module `{}`",
                    module.join("::")
                ),
            ));
            continue;
        }
        let done = match prepared.remove(rel.as_str()) {
            Some(done) => done,
            None => prepare_file(root, &out, &display, None, stem, &known, known_key),
        };
        match done {
            Ok(p) => {
                css.push_str(&p.css);
                let gen_path = out.join(&rust_name);
                let map_path = out.join(format!("{stem}.map"));
                match p.wrote {
                    Ok(changed) => report.written += changed as usize,
                    Err(e) => {
                        errors.push(problem(&display, format!("cannot write generated code: {e}")))
                    }
                }
                keep.push(gen_path.clone());
                keep.push(map_path);
                if p.server_fns {
                    fn_modules.push(module.clone());
                }
                modules.insert(module, gen_path);
                report.sources.push(display);
            }
            Err(diagnostic) => {
                let source = fs::read_to_string(&abs).unwrap_or_default();
                errors.push(FileDiagnostic { path: display, source, diagnostic });
            }
        }
    }
    // written once every file is compiled: it routes the server functions of all of them
    if client_text.is_some() {
        match write_if_changed(&root.join(SERVER_ROOT), &server_root(root, &fn_modules)) {
            Ok(changed) => report.written += changed as usize,
            Err(e) => {
                errors.push(problem(SERVER_ROOT, format!("cannot write generated code: {e}")))
            }
        }
    }
    if !errors.is_empty() {
        // a project with errors still gets its crate root and manifest once; the split waits for a build that succeeds
        if let Some(client) = &client_text
            && !root.join(CLIENT_ROOT).is_file()
        {
            let _ = write_if_changed(&root.join(CLIENT_ROOT), client);
            let _ = crate::manifest::write(root, router, &[]);
        }
        return Err(errors);
    }
    if root == config {
        checkpoint();
    }

    if !has_entry {
        // The entry point went away: so do the roots generated from it.
        for f in [CLIENT_ROOT, SERVER_ROOT, crate::manifest::MANIFEST, crate::manifest::LOCK] {
            if fs::read_to_string(root.join(f)).is_ok_and(|t| {
                t.starts_with("// @generated")
                    || t.starts_with("# @generated")
                    || f.ends_with(".lock")
            }) {
                let _ = fs::remove_file(root.join(f));
            }
        }
    }
    let css_path = root.join(CSS_FILE);
    if css.is_empty() {
        let _ = fs::remove_file(&css_path);
    } else if let Err(e) = write_if_changed(&css_path, &css) {
        return Err(vec![problem(CSS_FILE, format!("cannot write: {e}"))]);
    }

    let (mut modules_rs, mut folder_files) = modules_file(root, &out, &modules);
    if !has_entry {
        modules_rs.push_str(&library_modules(root, &modules));
    }
    if !route_files.is_empty() {
        // the route table lives in the `routes` module, so using it's an explicit import
        let mod_rs = out.join("routes").join("mod.rs");
        if let Some((_, text)) = folder_files.iter_mut().find(|(p, _)| *p == mod_rs) {
            let mut roots = vec![root.to_path_buf()];
            roots.extend(libraries(root));
            let server = crate::server_routes::find(&roots);
            for route in &mut route_files {
                let file = root.join("src");
                route.server = server.iter().any(|(path, name)| {
                    *name == route.component
                        && path.strip_prefix(&file).is_ok_and(|p| {
                            crate::routes::analyze(
                                crate::project::slashed(p).trim_end_matches(".rsx"),
                                name,
                            )
                            .is_ok_and(|r| r.module == route.module)
                        })
                });
            }
            text.push_str(&crate::routes::table(&route_files));
        }
    }
    if let Ok(endpoints) = crate::api::scan(root)
        && !endpoints.is_empty()
    {
        folder_files
            .extend(crate::api::module_files(&out.join(crate::api::MODULE_DIR), &endpoints));
    }
    match crate::mirror::write_all(root, &mut keep) {
        Ok(n) => report.written += n,
        Err(e) => return Err(vec![problem(".yawn/rsx", format!("cannot write the mirror: {e}"))]),
    }
    // one crate, or several (see `split`); before the module files are written, since the split
    // rewrites some of them
    let split = client_text
        .as_ref()
        .filter(|_| split)
        .and_then(|c| crate::split::apply(root, c, &modules_rs, &folder_files));
    if let Some(sp) = &split {
        for (path, text) in &sp.folder_files {
            if let Some(slot) = folder_files.iter_mut().find(|(p, _)| p == path) {
                slot.1 = text.clone();
            }
        }
    }
    let (modules_rs, members) = match &split {
        Some(sp) => (sp.modules.clone(), sp.members.clone()),
        None => (modules_rs, Vec::new()),
    };
    let crates_dir = root.join(crate::split::CRATES_DIR);
    let mut keep_crates: Vec<PathBuf> = Vec::new();
    for (path, text) in split.iter().flat_map(|sp| sp.files.iter()) {
        match write_if_changed(path, text) {
            Ok(changed) => report.written += changed as usize,
            Err(e) => {
                return Err(vec![problem(
                    ".yawn/crates",
                    format!("cannot write {}: {e}", path.display()),
                )]);
            }
        }
        keep_crates.push(path.clone());
        keep_crates.push(path.with_file_name("Cargo.toml"));
    }
    // the manifests come after the crates' sources: whoever reads the workspace between two writes finds
    // every crate the manifest lists complete, never one without its `lib.rs` or with a stale dependency list
    if split.is_some() || client_text.is_some() {
        match crate::manifest::write(root, router, &members) {
            Ok(changed) => report.written += changed as usize,
            Err(e) => return Err(vec![problem("Cargo.toml", e)]),
        }
    }
    // what names a split crate is written last: a build that reads the project between two writes (the client and the server
    // are compiled side by side) must never see a module file or the client root pointing at a crate it has no manifest for
    if let Some(client) = split.as_ref().map(|sp| &sp.client).or(client_text.as_ref()) {
        match write_if_changed(&root.join(CLIENT_ROOT), client) {
            Ok(changed) => report.written += changed as usize,
            Err(e) => {
                return Err(vec![problem(
                    CLIENT_ROOT,
                    format!("cannot write generated code: {e}"),
                )]);
            }
        }
    }
    for (path, text) in folder_files {
        match write_if_changed(&path, &text) {
            Ok(changed) => report.written += changed as usize,
            Err(e) => {
                return Err(vec![problem(
                    ".yawn/rsx",
                    format!("cannot write {}: {e}", path.display()),
                )]);
            }
        }
        keep.push(path);
    }
    remove_stale(&crates_dir, &keep_crates);
    keep.push(out.join("modules.rs"));
    match write_if_changed(&out.join("modules.rs"), &modules_rs) {
        Ok(changed) => report.written += changed as usize,
        Err(e) => return Err(vec![problem(".yawn/rsx/modules.rs", format!("cannot write: {e}"))]),
    }
    remove_stale(&out, &keep);
    Ok(report)
}

fn is_ident(s: &str) -> bool {
    !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && !matches!(
            s,
            "crate"
                | "self"
                | "super"
                | "mod"
                | "fn"
                | "use"
                | "type"
                | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "pub"
                | "mut"
                | "ref"
                | "move"
                | "static"
                | "const"
        )
}

#[derive(Default)]
struct Tree {
    files: BTreeMap<String, PathBuf>,
    dirs: BTreeMap<String, Tree>,
}

fn modules_file(
    root: &Path,
    out: &Path,
    modules: &BTreeMap<Vec<String>, PathBuf>,
) -> (String, Vec<(PathBuf, String)>) {
    let mut tree = Tree::default();
    for (path, file) in modules {
        let mut node = &mut tree;
        for dir in &path[..path.len() - 1] {
            node = node.dirs.entry(dir.clone()).or_default();
        }
        node.files.insert(path.last().unwrap().clone(), file.clone());
    }
    fn declarations(
        root: &Path,
        t: &Tree,
        rel: &Path,
        dir: &Path,
        text: &mut String,
        files: &mut Vec<(PathBuf, String)>,
    ) {
        // a file with a folder of its name (`docs.rsx` and `docs/`) is declared by the folder
        for (name, file) in t.files.iter().filter(|(name, _)| !t.dirs.contains_key(*name)) {
            text.push_str(&format!("#[path = {:?}]\npub mod {name};\n", slashed(file)));
        }
        for (name, sub) in &t.dirs {
            let sub_dir = dir.join(name);
            let mod_rs = sub_dir.join("mod.rs");
            text.push_str(&format!("#[path = {:?}]\npub mod {name};\n", slashed(&mod_rs)));
            let mut sub_text =
                String::from("// @generated by yawn-rsx: the modules of this folder.\n");
            // a folder that has plain Rust of its own (`src/<folder>/mod.rs`) keeps it: its `mod x;` lines point at the files next to it
            let src_dir = root.join("src").join(rel).join(name);
            if let Ok(plain) = fs::read_to_string(src_dir.join("mod.rs")) {
                for line in plain.lines() {
                    sub_text.push_str(&path_mod_in(&src_dir, line));
                    sub_text.push('\n');
                }
            }
            // the file's items become the folder module's own, so their paths and `super::` stay
            if let Some(file) = t.files.get(name) {
                sub_text.push_str(&format!("include!({:?});\n", slashed(file)));
            }
            declarations(root, sub, &rel.join(name), &sub_dir, &mut sub_text, files);
            files.push((mod_rs, sub_text));
        }
    }
    let mut text = String::from("// @generated by yawn-rsx: the `.rsx` modules of this crate.\n");
    let mut files = Vec::new();
    declarations(root, &tree, Path::new(""), out, &mut text, &mut files);
    (text, files)
}

/// The plain Rust modules of a library that its `lib.rs` leaves to `yawn`: every file or folder of
/// `src/` it does not declare itself, as a public module. They are declared here so a dev build can
/// name their mirror instead of the file (`lib.rs` is the library's own and cannot be rewritten).
fn library_modules(root: &Path, rsx: &BTreeMap<Vec<String>, PathBuf>) -> String {
    let src = root.join("src");
    let Ok(lib) = fs::read_to_string(src.join("lib.rs")) else { return String::new() };
    let declared: Vec<String> = lib
        .lines()
        .filter_map(|l| {
            let t = l.trim_start();
            let t = t.strip_prefix("pub(crate) ").or_else(|| t.strip_prefix("pub ")).unwrap_or(t);
            let name = t.strip_prefix("mod ")?.trim_end().strip_suffix(';')?;
            Some(name.trim().to_string())
        })
        .collect();
    let Ok(entries) = fs::read_dir(&src) else { return String::new() };
    let mut names: Vec<String> = Vec::new();
    for e in entries.flatten() {
        let path = e.path();
        let stem = path.file_stem().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        let plain = if path.is_dir() {
            path.join("mod.rs").is_file()
        } else {
            path.extension().is_some_and(|x| x == "rs") && !matches!(stem.as_str(), "lib" | "main")
        };
        if plain
            && is_ident(&stem)
            && !declared.contains(&stem)
            && !rsx.keys().any(|m| m.first() == Some(&stem))
        {
            names.push(stem);
        }
    }
    names.sort();
    names.dedup();
    let mut text = String::new();
    for name in names {
        text.push_str(&path_mod_in(&src, &format!("pub mod {name};")));
        text.push('\n');
    }
    text
}

fn remove_stale(dir: &Path, keep: &[PathBuf]) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            remove_stale(&p, keep);
            let _ = fs::remove_dir(&p); // only succeeds when empty
        } else if !keep.contains(&p) {
            let _ = fs::remove_file(&p);
        }
    }
}

#[cfg(test)]
mod path_mod_tests {
    use super::*;

    #[test]
    fn top_level_mod_declarations_point_into_src() {
        let root = std::env::temp_dir().join(format!("yawn-rsx-pathmod-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src/sub")).unwrap();
        fs::write(root.join("src/helpers.rs"), "").unwrap();
        fs::write(root.join("src/sub/mod.rs"), "").unwrap();
        assert!(
            path_mod(&root, "mod helpers;").starts_with("#[path = \""),
            "{}",
            path_mod(&root, "mod helpers;")
        );
        assert!(path_mod(&root, "pub mod helpers;").ends_with("] pub mod helpers;"));
        assert!(path_mod(&root, "mod sub;").contains("sub/mod.rs"));
        assert_eq!(path_mod(&root, "mod missing;"), "mod missing;");
        assert_eq!(path_mod(&root, "    mod helpers;"), "    mod helpers;");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn path_dependencies_that_are_yawn_projects_are_libraries_and_compiled_with_the_app() {
        let base = std::env::temp_dir().join(format!("yawn-rsx-libs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (app, lib, plain) = (base.join("app"), base.join("kit"), base.join("plain"));
        for d in [&app, &lib, &plain] {
            fs::create_dir_all(d.join("src")).unwrap();
        }
        fs::write(app.join("Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\nkit = { path = \"../kit\" }\nplain = { path = \"../plain\" }\nserde = \"1\"\n").unwrap();
        fs::write(app.join("Yawn.toml"), "").unwrap();
        fs::write(lib.join("Yawn.toml"), "").unwrap();
        fs::write(
            lib.join("src/card.rsx"),
            "component Card() {\n    <view><div></div></view>\n}\n",
        )
        .unwrap();
        // a plain path dependency has no Yawn.toml: it isn't touched
        fs::write(plain.join("src/x.rsx"), "component X() {\n    <view><i></i></view>\n}\n")
            .unwrap();
        let libs = libraries(&app);
        assert_eq!(libs, vec![fs::canonicalize(&lib).unwrap()]);
        let report = compile_project_with(&app, false).unwrap();
        assert!(
            lib.join(".yawn/rsx/card.rs").is_file() && lib.join(".yawn/rsx/modules.rs").is_file()
        );
        assert!(!plain.join(".yawn").exists());
        assert!(
            report.sources.contains(&"kit/card.rsx".to_string())
                || report.sources.contains(&"kit/src/card.rsx".to_string()),
            "{:?}",
            report.sources
        );
        // a mistake in the library is reported against the library's file
        fs::write(lib.join("src/card.rsx"), "component Card( {\n").unwrap();
        let errs = compile_project_with(&app, false).unwrap_err();
        assert!(
            errs.iter().any(|e| e.path == "kit/src/card.rsx"),
            "{:?}",
            errs.iter().map(|e| e.path.clone()).collect::<Vec<_>>()
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn generated_stem_maps_route_names_only_in_src_routes() {
        let root = std::env::temp_dir().join(format!("yawn-rsx-stem-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        assert_eq!(generated_stem(&root, "routes/users/[id]"), "routes/users/param_id");
        assert_eq!(generated_stem(&root, "ui/card"), "ui/card");
        fs::write(root.join("Yawn.toml"), "[router]\nfolders = false\n").unwrap();
        assert_eq!(generated_stem(&root, "routes/users/[id]"), "routes/users/[id]");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn static_pages_are_the_routes_without_parameters() {
        let root = std::env::temp_dir().join(format!("yawn-rsx-static-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for f in [
            "main.rsx",
            "ui/card.rsx",
            "routes/index.rsx",
            "routes/about.rsx",
            "routes/layout.rsx",
            "routes/not_found.rsx",
            "routes/users/index.rsx",
            "routes/users/[id].rsx",
            "routes/users/[id]/edit.rsx",
            "routes/(docs)/guide.rsx",
            "routes/files/[...path].rsx",
        ] {
            let path = root.join("src").join(f);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        assert_eq!(static_pages(&root), ["/", "/about", "/guide", "/users"]);
        fs::write(root.join("Yawn.toml"), "[router]\nfolders = false\n").unwrap();
        assert!(static_pages(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_and_a_folder_of_one_name_are_one_module() {
        let modules: BTreeMap<Vec<String>, PathBuf> = [
            (vec!["docs".to_string()], PathBuf::from("/out/docs.rs")),
            (vec!["docs".into(), "intro".into()], PathBuf::from("/out/docs/intro.rs")),
        ]
        .into();
        let (top, folders) = modules_file(Path::new("/app"), Path::new("/out"), &modules);
        assert_eq!(top.matches("pub mod docs;").count(), 1, "{top}");
        assert!(top.contains("/out/docs/mod.rs"), "{top}");
        let (_, docs) = &folders[0];
        assert!(docs.contains("include!(\"/out/docs.rs\");"), "{docs}");
        assert!(docs.contains("pub mod intro;"), "{docs}");
    }

    #[test]
    fn api_files_are_wired_into_both_roots() {
        let root = std::env::temp_dir().join(format!("yawn-rsx-api-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src/api")).unwrap();
        assert!(!server_root(&root, &[]).contains("api::router"));
        fs::write(root.join("src/api/ping.rs"), "pub async fn get() -> &'static str { \"pong\" }")
            .unwrap();
        assert!(server_root(&root, &[]).contains("app.merge(yawn_app::api::router())"));
        let fns = server_root(&root, &[vec![], vec!["todos".into()]]);
        assert!(
            fns.contains("let fns = yawn_app::__yawn_server_fns(fns);")
                && fns.contains("let fns = yawn_app::todos::__yawn_server_fns(fns);")
                && fns.contains("let app = app.merge(fns);"),
            "{fns}"
        );
        let client = client_root(&root, "");
        assert!(client.contains("pub mod api;") && client.contains("_api/mod.rs"), "{client}");
        // the module is a real file: rust-analyzer can't follow `#[path]` in an inline module
        let files = crate::api::module_files(
            &root.join(OUT_DIR).join(crate::api::MODULE_DIR),
            &crate::api::scan(&root).unwrap(),
        );
        assert!(
            files.iter().any(|(_, t)| t.contains("\"/api/ping\"") && t.contains("pub mod ping;")),
            "{files:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_server_file_is_wired_into_both_roots() {
        let root = std::env::temp_dir().join(format!("yawn-rsx-server-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        assert!(!server_root(&root, &[]).contains("configure"));
        assert!(!client_root(&root, "").contains("pub mod server"));
        fs::write(root.join("src/server.rs"), "").unwrap();
        assert!(server_root(&root, &[]).contains("yawn_app::server::configure(app)"));
        let client = client_root(&root, "");
        assert!(
            client.contains("not(target_arch = \"wasm32\")") && client.contains("pub mod server;"),
            "{client}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn splitting_makes_crates_and_a_whole_build_undoes_it() {
        let root = std::env::temp_dir().join(format!("yawn-rsx-split-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src/ui")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"shop\"\nversion = \"0.1.0\"\n[dependencies]\nyawn-web = \"0.1\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/main.rsx"),
            "mod util;\ncomponent App() { <view><p>\"x\"</p></view> }\n",
        )
        .unwrap();
        fs::write(root.join("src/util.rs"), "pub fn n() -> u32 { 1 }\n").unwrap();
        fs::write(
            root.join("src/ui/card.rsx"),
            "use crate::util;\ncomponent Card() { <view><p>{util::n()}</p></view> }\n",
        )
        .unwrap();
        compile_project_with(&root, true).unwrap();
        let client = fs::read_to_string(root.join(CLIENT_ROOT)).unwrap();
        assert!(
            client.contains("pub use yawn_split_shop_base::util;")
                && client.contains("pub use yawn_split_shop_ui::ui;"),
            "{client}"
        );
        assert!(!client.contains("#[path") || !client.contains("mod util;"));
        assert!(
            fs::read_to_string(root.join(".yawn/crates/ui/lib.rs"))
                .unwrap()
                .contains("pub use yawn_split_shop_base::util;")
        );
        let manifest = fs::read_to_string(root.join(crate::manifest::MANIFEST)).unwrap();
        assert!(
            manifest.contains("yawn-split-shop-ui") && manifest.contains("crates/base"),
            "{manifest}"
        );
        assert!(
            !fs::read_to_string(root.join(".yawn/rsx/modules.rs")).unwrap().contains("pub mod ui;")
        );
        // one crate again: the modules are declared in the root and the member crates are gone
        compile_project_with(&root, false).unwrap();
        let client = fs::read_to_string(root.join(CLIENT_ROOT)).unwrap();
        assert!(client.contains("mod util;") && !client.contains("yawn_split"), "{client}");
        assert!(!root.join(".yawn/crates/ui/lib.rs").exists());
        assert!(
            fs::read_to_string(root.join(".yawn/rsx/modules.rs")).unwrap().contains("pub mod ui;")
        );
        assert!(
            !fs::read_to_string(root.join(crate::manifest::MANIFEST))
                .unwrap()
                .contains("yawn-split")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plain_path_crates_are_found_through_libraries_and_each_other() {
        let base = std::env::temp_dir().join(format!("yawn-rsx-crates-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        for d in ["app", "lib", "core", "deep"] {
            fs::create_dir_all(base.join(d).join("src")).unwrap();
        }
        let manifest = |deps: &str| {
            format!("[package]\nname = \"x\"\nversion = \"0.1.0\"\n[dependencies]\n{deps}")
        };
        fs::write(
            base.join("app/Cargo.toml"),
            manifest("lib = { path = \"../lib\" }\ncore = { path = \"../core\" }\nserde = \"1\"\n"),
        )
        .unwrap();
        fs::write(base.join("lib/Cargo.toml"), manifest("core = { path = \"../core\" }\n"))
            .unwrap();
        fs::write(base.join("lib/Yawn.toml"), "").unwrap();
        fs::write(base.join("core/Cargo.toml"), manifest("deep = { path = \"../deep\" }\n"))
            .unwrap();
        fs::write(base.join("deep/Cargo.toml"), manifest("")).unwrap();
        let canon = |d: &str| fs::canonicalize(base.join(d)).unwrap();
        let mut found = source_crates(&base.join("app"));
        found.sort();
        let mut want = vec![canon("core"), canon("deep")];
        want.sort();
        assert_eq!(found, want, "the library is not a plain crate; core and what core needs are");
        assert_eq!(libraries(&base.join("app")), vec![canon("lib")]);
        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod app_package_tests {
    use super::*;

    #[test]
    fn app_packages_are_the_libraries_crates_and_split_members_but_not_the_framework() {
        let dir = std::env::temp_dir().join(format!("yawn-apppk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let write = |rel: &str, text: &str| {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        };
        write(
            "app/Cargo.toml",
            "[package]\nname = \"app\"\n[dependencies]\nmodel = { path = \"../model\" }\nui = { path = \"../ui\" }\nyawn-web = { path = \"../yawn-web\" }\n",
        );
        write("model/Cargo.toml", "[package]\nname = \"model\"\n");
        write("ui/Cargo.toml", "[package]\nname = \"ui\"\n");
        write("ui/Yawn.toml", "");
        write("yawn-web/Cargo.toml", "[package]\nname = \"yawn-web\"\n");
        write("app/.yawn/crates/base/Cargo.toml", "[package]\nname = \"yawn-split-app-base\"\n");
        let mut got = app_packages(&dir.join("app"));
        got.sort();
        assert_eq!(got, ["model", "ui", "yawn-split-app-base"]);
        let _ = fs::remove_dir_all(&dir);
    }
}
