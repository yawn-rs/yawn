use crate::cli::{BuildArgs, Target};
use crate::dev::project::Project;
use crate::dev::{desktop, rsx, tailwind::Tailwind, wasm_bindgen};
use crate::error::CliError;
use crate::{finalize, optimize, prerender, split, unused};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

const WASM_TARGET: &str = "wasm32-unknown-unknown";
pub(crate) const CLIENT_TARGET_DIR: &str = "target/yawn/cargo/client";
pub(crate) const SERVER_TARGET_DIR: &str = "target/yawn/cargo/server";

fn step(text: &str) {
    eprintln!("yawn: {text}");
}

fn cargo_args(root: &Path, args: &[&str], target_dir: &str) -> Vec<String> {
    let mut v: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    if root.join(yawn_rsx::manifest::MANIFEST).is_file() {
        v.extend(["--manifest-path".into(), yawn_rsx::manifest::MANIFEST.into()]);
    }
    v.extend(["--target-dir".into(), target_dir.into()]);
    v
}

fn cargo(
    root: &Path,
    args: &[&str],
    target_dir: &str,
    what: &str,
    tail: &[&str],
) -> Result<(), CliError> {
    let status = Command::new("cargo")
        .args(cargo_args(root, args, target_dir))
        .args(tail)
        .current_dir(root)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| CliError::new(format!("cannot run cargo: {e}")))?;
    yawn_rsx::manifest::sync_lock_back(root);
    if status.success() {
        Ok(())
    } else {
        let mut e = CliError::new(format!("{what} failed ({status})"));
        if what.starts_with("client") {
            e = e.hint(format!("if the target is missing: rustup target add {WASM_TARGET}"));
        }
        Err(e)
    }
}

fn size(path: &Path) -> String {
    let n = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if n >= 1 << 20 {
        format!("{:.1} MB", n as f64 / (1 << 20) as f64)
    } else {
        format!("{} KB", n.div_ceil(1024))
    }
}

const CLIENT_PROFILE: [(&str, &str); 4] =
    [("opt-level", "\"s\""), ("lto", "\"fat\""), ("codegen-units", "1"), ("panic", "\"abort\"")];

fn has_release_profile(root: &Path) -> bool {
    std::fs::read_to_string(root.join("Cargo.toml"))
        .is_ok_and(|t| t.lines().any(|l| l.trim_start().starts_with("[profile.release")))
}

fn build_client(root: &Path, project: &Project, pkg: &Path) -> Result<(), CliError> {
    let mut args =
        vec!["rustc", "--release", "--lib", "--target", WASM_TARGET, "--crate-type", "cdylib"];
    let profile: Vec<String> = if has_release_profile(root) {
        Vec::new()
    } else {
        CLIENT_PROFILE
            .iter()
            .flat_map(|(k, v)| ["--config".to_string(), format!("profile.release.{k}={v}")])
            .collect()
    };
    args.extend(profile.iter().map(String::as_str));
    if std::fs::read_to_string(root.join(yawn_rsx::manifest::MANIFEST))
        .is_ok_and(|m| m.contains("yawn-link-trap"))
    {
        args.extend(["--features", "yawn-link-trap"]);
    }
    let tail: &[&str] = if std::env::var_os("YAWN_NO_SPLIT").is_some() {
        &[]
    } else {
        &["--", "-Clink-arg=--emit-relocs"]
    };
    cargo(root, &args, CLIENT_TARGET_DIR, "client build", tail)?;
    let lib = if root.join(yawn_rsx::manifest::MANIFEST).is_file() {
        yawn_rsx::manifest::LIB_NAME.to_string()
    } else {
        project.package.replace('-', "_")
    };
    let wasm =
        root.join(CLIENT_TARGET_DIR).join(WASM_TARGET).join("release").join(format!("{lib}.wasm"));
    if !wasm.is_file() {
        return Err(CliError::new(format!("cargo built no {}", wasm.display()))
            .hint("the project needs a library (src/lib.rs, or src/main.rsx)"));
    }
    let log = |m: &str| eprintln!("      {m}");
    let after = Instant::now();
    let tool = wasm_bindgen::tool(root, &log).map_err(CliError::new)?;
    let options = wasm_bindgen::Options {
        out_name: "app",
        demangle: false,
        remove_names: false,
        keep_linker_exports: false,
    };
    wasm_bindgen::run(&tool, &wasm, pkg, &options).map_err(CliError::new)?;
    log(&format!("wasm-bindgen {:.1}s", after.elapsed().as_secs_f32()));
    let split_at = Instant::now();
    if !split::apply(pkg, &wasm, &log, false) {
        optimize::wasm_opt(&pkg.join("app_bg.wasm"), &log);
    }
    log(&format!("split and wasm-opt {:.1}s", split_at.elapsed().as_secs_f32()));
    Ok(())
}

pub(crate) fn scan_objects() -> bool {
    !cfg!(target_os = "linux") || std::env::var_os("YAWN_SCAN_OBJECTS").is_some()
}

pub(crate) fn relocs_flags() -> String {
    let base = std::env::var("RUSTFLAGS").unwrap_or_default();
    let extra = if scan_objects() { "-C save-temps" } else { "-C link-arg=-Wl,--emit-relocs" };
    format!("{base} {extra}").trim().to_string()
}

fn objects_of(exe: &Path) -> Vec<PathBuf> {
    let Some(parent) = exe.parent() else { return Vec::new() };
    let mut found = Vec::new();
    if let Ok(crates) = std::fs::read_dir(parent.join("build")) {
        for krate in crates.flatten() {
            let Ok(units) = std::fs::read_dir(krate.path()) else { continue };
            for unit in units.flatten() {
                let Ok(files) = std::fs::read_dir(unit.path().join("out")) else { continue };
                found.extend(files.flatten().map(|f| f.path()).filter(|p| {
                    let name = p.to_string_lossy();
                    name.ends_with(".rcgu.o") && !name.contains("build_script_build")
                }));
            }
        }
    }
    if let Ok(files) = std::fs::read_dir(parent.join("deps")) {
        found.extend(
            files.flatten().map(|f| f.path()).filter(|p| p.to_string_lossy().ends_with(".rcgu.o")),
        );
    }
    found
}

type Stamp = (std::time::SystemTime, u64);

fn cached_graph(
    path: &Path,
    object: bool,
) -> Option<std::sync::Arc<Result<yawn_taint::scan_native::Graph, String>>> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    static CACHE: OnceLock<
        Mutex<HashMap<PathBuf, (Stamp, Arc<Result<yawn_taint::scan_native::Graph, String>>)>>,
    > = OnceLock::new();
    let meta = std::fs::metadata(path).ok()?;
    let stamp = (meta.modified().ok()?, meta.len());
    let mut cache = CACHE.get_or_init(Default::default).lock().ok()?;
    if let Some((seen, graph)) = cache.get(path)
        && *seen == stamp
    {
        return Some(graph.clone());
    }
    let id = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        path.hash(&mut h);
        h.finish()
    };
    let graph = Arc::new(std::fs::read(path).map_err(|e| e.to_string()).and_then(|b| {
        if object {
            yawn_taint::scan_native::read_object(id, &b)
        } else {
            yawn_taint::scan_native::read(id, &b)
        }
    }));
    cache.insert(path.to_path_buf(), (stamp, graph.clone()));
    Some(graph)
}

pub fn server_trap(exe: &Path, libs: &[PathBuf]) -> Option<String> {
    let mut graphs = Vec::new();
    if scan_objects() {
        for path in objects_of(exe).iter().chain(libs) {
            graphs.push(cached_graph(path, true)?);
        }
    } else {
        for path in std::iter::once(exe).chain(libs.iter().map(PathBuf::as_path)) {
            graphs.push(cached_graph(path, false)?);
        }
    }
    let mut views = Vec::new();
    for g in &graphs {
        match g.as_ref() {
            Ok(g) => views.push(g),
            Err(e) => {
                eprintln!("warning: browser-only code in the server build was not checked: {e}");
                return None;
            }
        }
    }
    let report = match yawn_taint::scan_native::scan_graphs(&views) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("warning: browser-only code in the server build was not checked: {e}");
            return None;
        }
    };
    let hit = report.traps.first()?;
    Some(format!(
        "reached through:\n  {}\ncall it from an event handler or `spawn_local`, or pick the side with `server_or`",
        hit.trace.join("\n  -> ")
    ))
}

fn build_server(root: &Path, project: &Project) -> Result<PathBuf, CliError> {
    let mut args = vec!["build", "--release", "--bin", &project.package];
    if std::fs::read_to_string(root.join(yawn_rsx::manifest::MANIFEST))
        .is_ok_and(|m| m.contains("yawn-link-trap"))
    {
        args.extend(["--features", "yawn-link-trap"]);
    }
    let mut cmd = Command::new("cargo");
    cmd.env("RUSTFLAGS", relocs_flags())
        .args(cargo_args(root, &args, "target"))
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| CliError::new(format!("cannot run cargo: {e}")))?;
    let mut captured = String::new();
    if let Some(mut err) = child.stderr.take() {
        use std::io::BufRead;
        let mut reader = std::io::BufReader::new(&mut err);
        let mut raw = Vec::new();
        while reader.read_until(b'\n', &mut raw).unwrap_or(0) > 0 {
            let line = String::from_utf8_lossy(&raw).into_owned();
            eprint!("{line}");
            captured.push_str(&line);
            raw.clear();
        }
    }
    let status = child.wait().map_err(|e| CliError::new(format!("cannot run cargo: {e}")))?;
    yawn_rsx::manifest::sync_lock_back(root);
    if !status.success() {
        let mut e = CliError::new(format!("server build failed ({status})"));
        if captured.contains("__yawn_client_only_trap") {
            let mut who: Vec<String> = captured
                .lines()
                .filter(|l| l.contains("in function") || l.contains(">>> referenced by"))
                .map(|l| l.trim().to_string())
                .collect();
            who.dedup();
            who.truncate(8);
            e = CliError::new("browser-only code is reachable from the server build")
                .hint(format!(
                    "call it from an event handler or `spawn_local`, or pick the side with `server_or`\n{}",
                    who.join("\n")
                ));
        }
        return Err(e);
    }
    let exe = root.join("target/release").join(&project.package);
    if !exe.is_file() {
        return Err(CliError::new(format!("cargo built no {}", exe.display())));
    }
    if let Some(message) = server_trap(&exe, &[]) {
        return Err(
            CliError::new("browser-only code is reachable from the server build").hint(message)
        );
    }
    Ok(exe)
}

pub fn run(args: &BuildArgs) -> Result<ExitCode, CliError> {
    let started = Instant::now();
    let project = Project::detect(&std::env::current_dir()?)?;
    if args.target == Target::Desktop {
        return run_desktop(args, &project, started);
    }
    let root = project.root.clone();
    let pages = if args.static_site { static_pages(&project)? } else { Vec::new() };
    let out: PathBuf = match &args.out {
        Some(o) if o.is_absolute() => o.clone(),
        Some(o) => std::env::current_dir()?.join(o),
        None => root.join("dist"),
    };
    // a separate directory from `yawn dev`'s, so a running dev server keeps its files
    let work = root.join("target/yawn/build");
    let pkg = work.join("pkg");
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&pkg)?;

    step("compiling .rsx");
    match rsx::compile_whole(&root) {
        Ok(r) => {
            eprintln!("      {} file(s)", r.sources.len());
            for l in rsx::style_warnings(&root) {
                eprintln!("{}", l.rendered);
            }
        }
        Err(diags) => {
            for d in &diags {
                eprintln!("{}", rsx::locate(d).rendered);
            }
            return Err(CliError::new(format!("{} error(s) in .rsx files", diags.len())));
        }
    }
    // CSS of the components' `<style>` blocks, written by the compile above
    let rsx_css = root.join(yawn_rsx::project::CSS_FILE);
    if rsx_css.is_file() {
        std::fs::copy(&rsx_css, pkg.join("rsx.css"))?;
    }

    if project.config.tailwind.enabled {
        step("building Tailwind CSS");
        let log = |m: &str| eprintln!("      {m}");
        let tw = Tailwind::prepare(&root, &work, &project.config.tailwind, &log)
            .map_err(CliError::new)?
            .minified();
        tw.build().map_err(CliError::new)?;
    }

    // the client (WASM) and the server are different targets, so cargo builds them side by side
    step("building the client (WASM) and the server (release), in parallel");
    let (client, server_build) = std::thread::scope(|s| {
        let client = s.spawn(|| build_client(&root, &project, &pkg));
        let server = build_server(&root, &project);
        (client.join().unwrap_or_else(|_| Err(CliError::new("client build panicked"))), server)
    });
    let mut client = client;
    let mut server_build = server_build;
    let mut healed = 0;
    let mut unmarked = false;
    while (client.is_err() || server_build.is_err())
        && healed < 4
        && (crate::heal::attempt(&root)
            || client
                .as_ref()
                .err()
                .is_some_and(|e| crate::heal::unmark(&root, &e.message, &mut unmarked))
            || server_build.as_ref().err().is_some_and(|e| {
                let text = format!("{}\n{}", e.message, e.hint.as_deref().unwrap_or_default());
                crate::heal::unmark_client(&root, &text, &mut unmarked)
            }))
    {
        healed += 1;
        step("code for the other side found in a build; marking it and retrying");
        if let Err(diags) = rsx::compile_whole(&root) {
            for d in &diags {
                eprintln!("{}", rsx::locate(d).rendered);
            }
            return Err(CliError::new(format!("{} error(s) in .rsx files", diags.len())));
        }
        if client.is_err() {
            client = build_client(&root, &project, &pkg);
        }
        if server_build.is_err() {
            server_build = build_server(&root, &project);
        }
    }
    client?;
    let exe = server_build?;

    let compiled = project.dist.join("sass");
    let _ = std::fs::remove_dir_all(&compiled);
    if !crate::sass::entries(&project.assets).is_empty() {
        step("compiling sass");
        let outcome = crate::sass::compile(&project.assets, &compiled, true);
        if let Some(f) = outcome.failures.first() {
            return Err(CliError::new(format!("{}: {}", f.file, f.message)));
        }
    }

    step("hashing files");
    std::fs::create_dir_all(&out)?;
    let public = out.join("public");
    let all = finalize::entries(&project.assets, &compiled)
        .map_err(|e| CliError::new(format!("cannot read the assets: {e}")))?;
    let unused = unused::find(&root, &all);
    let prune = project.config.build.prune_assets;
    let skipped: std::collections::BTreeSet<String> =
        if prune { unused.iter().cloned().collect() } else { Default::default() };
    let manifest = finalize::run(&finalize::Inputs {
        assets: &project.assets,
        compiled: &compiled,
        public: &root.join(project.config.public_dir()),
        unused: &skipped,
        pkg: &pkg,
        out: &public,
    })
    .map_err(|e| CliError::new(format!("cannot write {}: {e}", public.display())))?;
    if !unused.is_empty() {
        let shown = unused.iter().take(6).cloned().collect::<Vec<_>>().join(", ");
        let rest = unused.len().saturating_sub(6);
        let more = if rest > 0 { format!(" and {rest} more") } else { String::new() };
        if prune {
            eprintln!(
                "yawn: left out {} asset(s) that nothing refers to: {shown}{more}",
                unused.len()
            );
        } else {
            eprintln!(
                "yawn: {} asset(s) are shipped though nothing in src/ refers to them ({shown}{more}); `[build] prune_assets = true` leaves them out",
                unused.len()
            );
        }
    }
    if args.static_site {
        step("rendering pages");
        let host = project.config.server.host;
        let written = prerender::run(&exe, &root, &public, host, &pages)?;
        eprintln!();
        eprintln!("yawn: built in {:.1}s", started.elapsed().as_secs_f32());
        eprintln!("      {} page(s), {} data file(s)", written.pages, written.data);
        eprintln!();
        eprintln!("host it:  {}", public.display());
        return Ok(ExitCode::SUCCESS);
    }
    step("compressing with brotli");
    let packing = Instant::now();
    let packed = optimize::precompress(&public)?;
    eprintln!("      {packed} file(s) in {:.1}s", packing.elapsed().as_secs_f32());
    if std::env::var_os("YAWN_DICTIONARY").is_none_or(|v| v != "0") {
        let store = root.join("target").join("yawn").join("dictionaries");
        let started_dict = Instant::now();
        let (whole, deltas) = optimize::dictionary_chunks(&public.join("pkg"), &store)?;
        eprintln!(
            "      {whole} chunk(s) against the main module, {deltas} file(s) against earlier builds ({:.1}s)",
            started_dict.elapsed().as_secs_f32()
        );
    }
    let server = out.join(&project.package);
    std::fs::copy(&exe, &server)?;
    if root.join(yawn::config::CONFIG_FILE).is_file() {
        std::fs::copy(root.join(yawn::config::CONFIG_FILE), out.join(yawn::config::CONFIG_FILE))?;
    }

    copy_extra(&project, &out)?;

    eprintln!();
    eprintln!("yawn: built in {:.1}s", started.elapsed().as_secs_f32());
    eprintln!("      server   {} ({})", server.display(), size(&server));
    for key in ["/pkg/app_bg.wasm", "/pkg/app.js", "/pkg/tailwind.css"] {
        if let Some(served) = manifest.get(key) {
            eprintln!(
                "      {key:<18} {} ({})",
                served,
                size(&public.join(served.trim_start_matches('/')))
            );
        }
    }
    eprintln!("      {} file(s) in the manifest", manifest.iter().count());
    eprintln!();
    eprintln!("run it:  cd {} && ./{}", out.display(), project.package);
    Ok(ExitCode::SUCCESS)
}

/// The pages a static build renders: `src/routes/` without parameters (or `/` without folder
/// routing), then `[build] prerender`
fn static_pages(project: &Project) -> Result<Vec<String>, CliError> {
    let mut pages = yawn_rsx::project::static_pages(&project.root);
    if !yawn_rsx::project::uses_routes(&project.root) {
        pages.push("/".to_string());
    }
    for page in &project.config.build.prerender {
        prerender::check_page(page).map_err(CliError::new)?;
        if !pages.contains(page) {
            pages.push(page.clone());
        }
    }
    Ok(pages)
}

/// The directories of `[build] copy`, under their own names in `out`
fn copy_extra(project: &Project, out: &Path) -> Result<(), CliError> {
    for dir in &project.config.build.copy {
        let from = project.root.join(dir);
        let name = from
            .canonicalize()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_owned()))
            .ok_or_else(|| CliError::new(format!("[build] copy: {dir} does not exist")))?;
        let to = out.join(name);
        if to.exists() {
            std::fs::remove_dir_all(&to)?;
        }
        copy_dir(&from, &to).map_err(|e| CliError::new(format!("cannot copy {dir}: {e}")))?;
    }
    Ok(())
}

/// `yawn build --target desktop`: one program with the assets and stylesheets inside
fn run_desktop(
    args: &BuildArgs,
    project: &Project,
    started: Instant,
) -> Result<ExitCode, CliError> {
    let root = &project.root;
    let out = match &args.out {
        Some(o) => std::env::current_dir()?.join(o),
        None => root.join("dist/desktop"),
    };
    let work = root.join("target/yawn/build-desktop");
    let (pkg, compiled) = (work.join("pkg"), work.join("sass"));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&pkg)?;

    for warning in desktop::unsupported(project) {
        eprintln!("warning: {warning}");
    }
    step("compiling .rsx");
    if let Err(diags) = rsx::compile_whole(root) {
        for d in &diags {
            eprintln!("{}", rsx::locate(d).rendered);
        }
        return Err(CliError::new(format!("{} error(s) in .rsx files", diags.len())));
    }
    for l in rsx::style_warnings(root).into_iter().chain(rsx::desktop_warnings(root)) {
        eprintln!("{}", l.rendered);
    }
    let rsx_css = root.join(yawn_rsx::project::CSS_FILE);
    if rsx_css.is_file() {
        std::fs::copy(&rsx_css, pkg.join("rsx.css"))?;
    }
    if project.config.tailwind.enabled {
        step("building Tailwind CSS");
        let log = |m: &str| eprintln!("      {m}");
        Tailwind::prepare(root, &work, &project.config.tailwind, &log)
            .and_then(|tw| tw.minified().build())
            .map_err(CliError::new)?;
    }
    if let Some(f) = crate::sass::compile(&project.assets, &compiled, true).failures.first() {
        return Err(CliError::new(format!("{}: {}", f.file, f.message)));
    }

    let files = desktop_files(project, &pkg, &compiled)
        .map_err(|e| CliError::new(format!("cannot read the assets: {e}")))?;
    let count = files.len();
    let embedded = yawn_rsx::manifest::Embedded { files, styles: desktop::styles(project) };
    yawn_rsx::manifest::write_window(root, desktop::title(project), &[], Some(&embedded))
        .map_err(CliError::new)?;

    step("building the desktop program (release)");
    const TARGET_DIR: &str = "target/yawn/cargo/desktop";
    let status = Command::new("cargo")
        .args(["build", "--release", "--target-dir", TARGET_DIR, "--manifest-path"])
        .arg(format!("{}/Cargo.toml", yawn_rsx::manifest::WINDOW_BUILD))
        .current_dir(root)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| CliError::new(format!("cannot run cargo: {e}")))?;
    if !status.success() {
        return Err(CliError::new(format!("desktop build failed ({status})")));
    }
    let suffix = std::env::consts::EXE_SUFFIX;
    let built = yawn_rsx::manifest::window_package(&project.package);
    let program = out.join(format!("{}{suffix}", project.package));
    std::fs::create_dir_all(&out)?;
    // a running copy cannot be written over, it can be replaced
    let _ = std::fs::remove_file(&program);
    std::fs::copy(
        root.join(TARGET_DIR).join("release").join(format!("{built}{suffix}")),
        &program,
    )?;
    copy_extra(project, &out)?;

    eprintln!();
    eprintln!("yawn: built in {:.1}s", started.elapsed().as_secs_f32());
    eprintln!("      program  {} ({}), {count} file(s) inside", program.display(), size(&program));
    Ok(ExitCode::SUCCESS)
}

/// Address and place of every file that goes into the program
fn desktop_files(
    project: &Project,
    pkg: &Path,
    compiled: &Path,
) -> std::io::Result<Vec<(String, PathBuf)>> {
    let assets = finalize::entries(&project.assets, compiled)?;
    let unused = if project.config.build.prune_assets {
        unused::find(&project.root, &assets)
    } else {
        Vec::new()
    };
    let mut all: Vec<_> = assets.into_iter().filter(|e| !unused.contains(&e.url)).collect();
    all.extend(finalize::files(pkg, "/pkg")?);
    all.extend(finalize::files(&project.public, "")?);
    all.into_iter().map(|e| Ok((e.url, std::fs::canonicalize(e.source)?))).collect()
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}
