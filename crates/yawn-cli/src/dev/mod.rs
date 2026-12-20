pub mod cargo;
pub mod changes;
pub mod dynamic;
pub mod fetch;
mod literals;
pub mod loading;
pub mod memory;
pub mod overlay;
mod patch;
pub mod project;
pub mod replay;
pub mod rsx;
pub mod tailwind;
pub mod wasm_bindgen;

use crate::build::{CLIENT_TARGET_DIR, SERVER_TARGET_DIR};
use crate::event::{BuildEvent, Event, Level, Location, LogEvent, fmt_duration};
use crate::pipeline::{EventSink, EventSource};
use cargo::{KillGroup, Parsed};
use changes::ChangeSet;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use project::Project;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use yawn::config;

const DEBOUNCE: Duration = Duration::from_millis(15);
const MAX_BURST: Duration = Duration::from_millis(400);
const WASM_TARGET: &str = "wasm32-unknown-unknown";
const CLIENT_BUNDLE: &str = "app";

pub struct DevSource {
    pub project: Project,
    /// `--port`, passed to the server
    pub port: Option<u16>,
}

impl EventSource for DevSource {
    fn run(self: Box<Self>, sink: EventSink) {
        Dev::new(*self, sink).run();
    }
}

enum Cmd {
    Fs(Vec<PathBuf>, Instant),
    Server {
        r#gen: u64,
        line: String,
        err: bool,
    },
    ServerExit {
        r#gen: u64,
        status: String,
    },
    /// `r` in the TUI
    Reload,
    TailwindDone {
        rev: u64,
        tw: tailwind::Tailwind,
        built: Result<tailwind::Built, String>,
    },
    Stop,
}

enum CargoMsg {
    Event(&'static str, Parsed),
    Done(&'static str, Box<Finished>),
}

struct Finished {
    run: std::io::Result<cargo::CargoRun>,
    wasm: Option<(PathBuf, bool)>,
    exe: Option<(PathBuf, bool)>,
}

enum ClientStage {
    Done(bool, Duration, Option<Duration>),
    NeedsBindgen {
        run_dur: Duration,
        wasm_path: PathBuf,
        out: PathBuf,
        tool: wasm_bindgen::Tool,
        demangle: bool,
        remove_names: bool,
        keep_linker_exports: bool,
    },
}

struct CargoDone {
    ok: bool,
    client: Option<(bool, Duration, Option<Duration>)>,
    server: Option<Duration>,
}

struct ServerProc {
    stdin: std::cell::RefCell<Option<ChildStdin>>,
    done: Arc<(Mutex<bool>, Condvar)>,
}

fn bundle_is_current(wasm: &std::path::Path, bundle: &std::path::Path) -> bool {
    let modified = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    matches!((modified(wasm), modified(bundle)), (Some(w), Some(b)) if b >= w)
}

fn has_dev_debug_assertions(root: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(root.join("Cargo.toml")) else {
        return false;
    };
    let mut in_dev = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_dev = t.starts_with("[profile.dev");
        } else if in_dev && t.starts_with("debug-assertions") {
            return true;
        }
    }
    false
}

struct Dev {
    project: Project,
    port: Option<u16>,
    sink: EventSink,
    rx: Receiver<Cmd>,
    tx: Sender<Cmd>,
    build_kill: Arc<KillGroup>,
    warm_kill: Arc<KillGroup>,
    server_kill: Arc<KillGroup>,
    stop: Arc<AtomicBool>,
    server: Option<ServerProc>,
    loading: Option<loading::Loading>,
    tailwind: Option<tailwind::Tailwind>,
    tailwind_running: bool,
    tailwind_pending: bool,
    r#gen: u64,
    server_exe: Option<PathBuf>,
    server_rebuilt: bool,
    server_baseline: Option<literals::Snapshot>,
    snapshot_cache: literals::Cache,
    lanes: [Option<Arc<Mutex<replay::Lane>>>; 2],
    dynamic: Option<dynamic::Dynamic>,
    dropped_dynamic: bool,
    retry_exports: bool,
    needs_prewarm: bool,
    needs_remember: bool,
    prewarm_job: Option<std::thread::JoinHandle<dynamic::Dynamic>>,
    warmed: bool,
    rev: u64,
    pending: ChangeSet,
    assets_signature: u64,
    saves_seen: Arc<AtomicU64>,
    cycle_saves: u64,
    carry: ChangeSet,
    build_id: u32,
    last_progress: std::cell::Cell<Option<Instant>>,
    held: std::cell::RefCell<Option<Vec<LogEvent>>>,
    saves: HashMap<u64, Instant>,
    last_error: Option<String>,
    bindgen: Option<wasm_bindgen::Tool>,
    literal_baseline: Option<literals::Snapshot>,
    literal_patch: bool,
    early_patched: Option<u64>,
    /// The last build only made modules the open page can load
    module_swap: bool,
    _watcher: Option<RecommendedWatcher>,
}

impl Dev {
    fn new(src: DevSource, sink: EventSink) -> Dev {
        let (tx, rx) = mpsc::channel();
        replay::set_extra_manifest(".yawn/Cargo.toml");
        let lane = |name: &str| {
            replay::Lane::new(
                &src.project.root,
                &src.project.watched_crates(),
                src.project.dev_dir.join(name),
            )
            .map(|l| Arc::new(Mutex::new(l)))
        };
        let wanted = yawn_rsx::project::split_enabled(&src.project.root)
            && yawn_rsx::project::dynamic_enabled(&src.project.root);
        let dynamic = if wanted {
            match dynamic::available() {
                Ok(()) => Some(dynamic::Dynamic::new(
                    &src.project.root,
                    &src.project.dev_dir,
                    &src.project.libs,
                )),
                Err(why) => {
                    sink.log(Level::Info, "client", format!("route hot-swap off: {why}"));
                    None
                }
            }
        } else {
            None
        };
        let lanes = [lane("replay-client.log"), lane("replay-server.log")];
        Dev {
            project: src.project,
            port: src.port,
            sink,
            rx,
            tx,
            lanes,
            dynamic,
            dropped_dynamic: false,
            retry_exports: false,
            needs_prewarm: false,
            needs_remember: false,
            prewarm_job: None,
            warmed: false,
            build_kill: Arc::new(KillGroup::default()),
            warm_kill: Arc::new(KillGroup::default()),
            server_kill: Arc::new(KillGroup::default()),
            stop: Arc::new(AtomicBool::new(false)),
            server: None,
            loading: None,
            tailwind: None,
            tailwind_running: false,
            tailwind_pending: false,
            r#gen: 0,
            server_exe: None,
            server_rebuilt: false,
            server_baseline: None,
            snapshot_cache: Default::default(),
            rev: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            pending: ChangeSet::default(),
            assets_signature: 0,
            saves_seen: Arc::new(AtomicU64::new(0)),
            cycle_saves: 0,
            carry: ChangeSet::default(),
            build_id: 0,
            last_progress: std::cell::Cell::new(None),
            held: std::cell::RefCell::new(None),
            saves: HashMap::new(),
            last_error: None,
            bindgen: None,
            literal_baseline: None,
            literal_patch: false,
            early_patched: None,
            module_swap: false,
            _watcher: None,
        }
    }

    fn log(&self, level: Level, source: &'static str, msg: impl AsRef<str>) {
        self.sink.log(level, source, msg);
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn superseded(&self) -> bool {
        self.saves_seen.load(Ordering::SeqCst) != self.cycle_saves
    }

    fn sweep_truncated_artifacts(&self) {
        let mut removed = 0usize;
        for dir in [CLIENT_TARGET_DIR, SERVER_TARGET_DIR] {
            removed += remove_truncated_rlibs(&self.project.root.join(dir));
        }
        if removed > 0 {
            self.log(
                Level::Warn,
                "dev",
                format!("removed {removed} truncated build artifacts left by an interrupted build"),
            );
        }
    }

    fn run(&mut self) {
        let _dev = yawn_rsx::project::DevMark::new(&self.project.root);
        memory::tune();
        // Shutdown: abort a running build and wake the loop
        {
            let (stop, kill, warm_kill, tx) = (
                self.stop.clone(),
                self.build_kill.clone(),
                self.warm_kill.clone(),
                self.tx.clone(),
            );
            self.sink.shutdown().on_shutdown(move || {
                stop.store(true, Ordering::SeqCst);
                kill.kill();
                warm_kill.kill();
                let _ = tx.send(Cmd::Stop);
            });
        }
        self.log(
            Level::Info,
            "dev",
            format!("project {} at {}", self.project.display_name(), self.project.root.display()),
        );
        match config::resolve_port(
            self.port,
            std::env::var("PORT").ok().as_deref(),
            self.project.config.server.port,
        ) {
            Ok(p) => {
                self.log(
                    Level::Info,
                    "dev",
                    format!("port {} (from {})", p.port, p.source.describe()),
                );
                let host = self
                    .project
                    .config
                    .server
                    .host
                    .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
                self.loading = loading::Loading::start(host, p.port);
            }
            Err(e) => {
                self.log(Level::Error, "dev", e.to_string());
                return;
            }
        }
        {
            let tx = self.tx.clone();
            self.sink.reload().on_reload(move || {
                let _ = tx.send(Cmd::Reload);
            });
        }
        self.sink.info("server", "starting");
        if let Err(e) = self.start_watcher() {
            self.log(Level::Error, "watch", format!("cannot watch files: {e}"));
            return;
        }
        self.sweep_truncated_artifacts();
        self.cycle(ChangeSet::initial());

        while !self.stopping() {
            let Ok(first) = self.rx.recv() else { break };
            self.handle(first);
            while let Ok(m) = self.rx.try_recv() {
                self.handle(m);
            }
            if self.stopping() {
                break;
            }
            if !self.pending.is_empty() {
                let cs = std::mem::take(&mut self.pending);
                self.cycle(cs);
            }
        }
        self.stop_server();
        self.log(Level::Info, "dev", "session ended");
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Stop => {}
            Cmd::Reload => self.pending.merge(ChangeSet::manual()),
            Cmd::Fs(paths, at) => {
                if paths.iter().any(|p| self.is_manifest(p)) {
                    self.refresh_project();
                }
                if paths.iter().any(|p| p.starts_with(&self.project.assets)) {
                    let signature = yawn_rsx::assets::signature(&self.project.root);
                    if signature != self.assets_signature {
                        self.assets_signature = signature;
                        self.pending.assets_set(at);
                    }
                }
                for p in paths {
                    if p.starts_with(&self.project.public) {
                        self.pending.public_file(&self.project.root, &p, at);
                        continue;
                    }
                    self.pending.add(
                        &self.project.root,
                        &self.project.assets,
                        &self.project.data,
                        &self.project.watched_crates(),
                        &p,
                        at,
                    );
                }
            }
            Cmd::TailwindDone { rev, tw, built } => {
                self.tailwind_running = false;
                if self.tailwind.is_none() {
                    self.tailwind = Some(tw);
                }
                match built {
                    Ok(b) => {
                        self.log(
                            Level::Info,
                            "tailwind",
                            format!("css built in {}", fmt_duration(b.duration)),
                        );
                        if b.changed {
                            self.send_control(&format!("css {rev} {}", config::TAILWIND_URL));
                        }
                    }
                    Err(e) => {
                        self.log(Level::Error, "tailwind", &e);
                    }
                }
                if self.tailwind_pending && !self.stopping() {
                    self.tailwind_pending = false;
                    self.spawn_tailwind_bg(self.rev);
                }
            }
            Cmd::Server { r#gen, line, err } if r#gen == self.r#gen => self.server_line(&line, err),
            Cmd::ServerExit { r#gen, status } if r#gen == self.r#gen => {
                self.server = None;
                self.server_kill.clear();
                self.log(Level::Error, "server", format!("server exited ({status})"));
                self.sink.info("server", "stopped");
            }
            Cmd::Server { .. } | Cmd::ServerExit { .. } => {}
        }
    }

    fn is_manifest(&self, path: &Path) -> bool {
        let name = path.file_name();
        (name.is_some_and(|n| n == "Cargo.toml")
            && (path.parent() == Some(self.project.root.as_path())
                || self
                    .project
                    .watched_crates()
                    .iter()
                    .any(|c| path.parent() == Some(c.as_path()))))
            || (name.is_some_and(|n| n == "Yawn.toml")
                && path.parent() == Some(self.project.root.as_path()))
    }

    fn refresh_project(&mut self) {
        match Project::open(self.project.root.clone()) {
            Ok(project) => {
                if project.watched_crates() == self.project.watched_crates()
                    && project.data == self.project.data
                    && project.assets == self.project.assets
                    && project.public == self.project.public
                {
                    return;
                }
                self.project = project;
                self._watcher = None;
                if let Err(e) = self.start_watcher() {
                    self.log(Level::Error, "watch", format!("cannot watch files: {e}"));
                }
            }
            Err(e) => self.log(Level::Error, "dev", e.to_string()),
        }
    }

    fn start_watcher(&mut self) -> notify::Result<()> {
        let (raw_tx, raw_rx) = mpsc::channel::<Vec<PathBuf>>();
        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                if let Ok(ev) = res
                    && matches!(
                        ev.kind,
                        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                    )
                {
                    let gone = ev
                        .paths
                        .iter()
                        .any(|p| p.extension().is_some_and(|e| e == "rsx") && !p.exists());
                    if gone {
                        let tx = raw_tx.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(250));
                            let _ = tx.send(ev.paths);
                        });
                    } else {
                        let _ = raw_tx.send(ev.paths);
                    }
                }
            })?;
        let root = &self.project.root;
        watcher.watch(root, RecursiveMode::NonRecursive)?;
        for dir in [root.join("src"), self.project.assets.clone(), self.project.public.clone()]
            .into_iter()
            .chain(self.project.data.iter().cloned())
        {
            if dir.is_dir() {
                watcher.watch(&dir, RecursiveMode::Recursive)?;
            }
        }
        for lib in &self.project.watched_crates() {
            if lib.join("src").is_dir() {
                watcher.watch(&lib.join("src"), RecursiveMode::Recursive)?;
            }
        }
        let tx = self.tx.clone();
        let (saves, root, assets) =
            (self.saves_seen.clone(), self.project.root.clone(), self.project.assets.clone());
        let data = self.project.data.clone();
        let libs = self.project.watched_crates();
        std::thread::Builder::new().name("yawn-debounce".into()).spawn(move || {
            while let Ok(first) = raw_rx.recv() {
                let started = Instant::now();
                let mut batch = first;
                while started.elapsed() < MAX_BURST {
                    match raw_rx.recv_timeout(DEBOUNCE) {
                        Ok(more) => batch.extend(more),
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
                let builds = batch.iter().any(|p| {
                    matches!(
                        changes::classify(&root, &assets, &data, &libs, p),
                        Some(
                            changes::Change::Both
                                | changes::Change::Client
                                | changes::Change::Server
                        )
                    )
                });
                if builds {
                    saves.fetch_add(1, Ordering::SeqCst);
                }
                if tx.send(Cmd::Fs(batch, started)).is_err() {
                    return;
                }
            }
        })?;
        self._watcher = Some(watcher);
        Ok(())
    }

    fn spawn_tailwind_bg(&mut self, rev: u64) -> bool {
        let Some(tw) = self.tailwind.take() else {
            return false;
        };
        self.tailwind_running = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let built = tw.build();
            let _ = tx.send(Cmd::TailwindDone { rev, tw, built });
        });
        true
    }

    fn join_prewarm(&mut self) {
        if let Some(handle) = self.prewarm_job.take()
            && let Ok(d) = handle.join()
        {
            self.dynamic = Some(d);
        }
    }

    fn cycle(&mut self, mut cs: ChangeSet) {
        if !cs.initial {
            self.warm_kill.kill();
        }
        self.join_prewarm();
        self.literal_patch = false;
        self.early_patched = None;
        self.module_swap = false;
        self.cycle_saves = self.saves_seen.load(Ordering::SeqCst);
        if !self.carry.is_empty() {
            cs.merge(std::mem::take(&mut self.carry));
        }
        if self.server_exe.is_none() && cs.client {
            cs.server = true;
        }
        self.rev += 1;
        let rev = self.rev;
        let t0 = cs.since.unwrap_or_else(Instant::now);
        if !cs.initial {
            self.saves.insert(rev, t0);
            if self.saves.len() > 32 {
                let oldest = *self.saves.keys().min().unwrap();
                self.saves.remove(&oldest);
            }
        }
        if cs.manual {
            self.log(Level::Info, "watch", "reload asked for");
        }
        if !cs.initial && !cs.files.is_empty() {
            let files: Vec<String> = cs.files.iter().map(|p| p.display().to_string()).collect();
            let shown = files.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
            let more = if files.len() > 4 {
                format!(" and {} more", files.len() - 4)
            } else {
                String::new()
            };
            self.log(Level::Info, "watch", format!("changed {shown}{more}"));
        }

        if cs.sass || cs.initial || cs.restart {
            self.compile_sass(&mut cs);
        }
        if cs.restart {
            // Yawn.toml changed
            match config::ProjectConfig::load(&self.project.root) {
                Ok(c) => self.project.config = c.unwrap_or_default(),
                Err(e) => self.log(Level::Error, "dev", e.to_string()),
            }
            self.tailwind = None;
            self.tailwind_pending = false;
        }
        let mut ok = true;
        let mut errors = Vec::new();
        let mut tailwind_changed = false;
        let tailwind_due =
            self.project.config.tailwind.enabled && (cs.needs_tailwind() || cs.restart);
        if tailwind_due && self.tailwind_running {
            self.tailwind_pending = true;
        }
        let tailwind_due = tailwind_due && !self.tailwind_running;
        if tailwind_due && cs.needs_build() && self.tailwind.is_none() {
            let log = |m: &str| {
                self.sink.log(Level::Info, "tailwind", m);
            };
            if let Ok(prepared) = tailwind::Tailwind::prepare(
                &self.project.root,
                &self.project.dist,
                &self.project.config.tailwind,
                &log,
            ) {
                self.tailwind = Some(prepared.watching());
            }
        }
        let overlap =
            tailwind_due && cs.needs_build() && self.tailwind.is_some() && !self.superseded();
        let bg_tailwind =
            overlap && !cs.initial && !cs.server && !cs.restart && self.server.is_some();
        if tailwind_due && !overlap {
            match self.run_tailwind() {
                Ok(changed) => tailwind_changed = changed,
                Err(e) => {
                    self.log(Level::Error, "tailwind", &e);
                    errors.push(format!("tailwind: {e}"));
                    ok = false;
                }
            }
            if self.stopping() {
                return;
            }
        }
        if self.superseded() && cs.needs_build() {
            return self.carry_over(cs);
        }
        if bg_tailwind {
            self.spawn_tailwind_bg(rev);
            ok = self.build(&cs, &mut errors);
            if self.stopping() {
                return;
            }
            if self.superseded() {
                return self.carry_over(cs);
            }
        } else if overlap {
            let tw = self.tailwind.take().expect("checked above");
            self.progress(0, 0, "tailwind", true);
            let (built, build_ok) = std::thread::scope(|scope| {
                let job = scope.spawn(|| tw.build());
                let build_ok = self.build(&cs, &mut errors);
                (job.join().unwrap_or_else(|_| Err("tailwind thread panicked".into())), build_ok)
            });
            self.tailwind = Some(tw);
            ok = build_ok;
            match built {
                Ok(b) => {
                    self.log(
                        Level::Info,
                        "tailwind",
                        format!("css built in {}", fmt_duration(b.duration)),
                    );
                    tailwind_changed = b.changed;
                }
                Err(e) => {
                    self.log(Level::Error, "tailwind", &e);
                    errors.push(format!("tailwind: {e}"));
                    ok = false;
                }
            }
            if self.stopping() {
                return;
            }
            if self.superseded() {
                return self.carry_over(cs);
            }
        } else if ok && cs.needs_build() {
            ok = self.build(&cs, &mut errors);
            if self.stopping() {
                return;
            }
            if self.superseded() {
                return self.carry_over(cs);
            }
        }

        if !ok {
            let text = errors.join("\n");
            self.last_error = Some(text.clone());
            if let Some(l) = &self.loading {
                l.set(|s| s.error = Some(text.clone()));
            }
            self.send_control(&format!("error {rev} {}", yawn::protocol::escape_line(&text)));
            return;
        }
        self.last_error = None;

        let server_changed = cs.server || cs.restart || self.server_rebuilt;
        if server_changed {
            self.stop_server();
        }
        if self.server.is_none() && !self.start_server() {
            return;
        }
        if self.needs_prewarm || self.needs_remember {
            let do_prewarm = std::mem::take(&mut self.needs_prewarm);
            let do_remember = std::mem::take(&mut self.needs_remember);
            if let Some(mut d) = self.dynamic.take() {
                self.prewarm_job = Some(std::thread::spawn(move || {
                    if do_remember {
                        d.remember();
                    }
                    if do_prewarm {
                        d.prewarm_native();
                    }
                    d
                }));
            }
        }
        if !server_changed {
            if self.literal_patch && !cs.asset && cs.data.is_empty() {
                for href in &cs.css {
                    self.send_control(&format!("css {rev} {href}"));
                }
                if self.project.dist.join("pkg/rsx.css").is_file() {
                    self.send_control(&format!("css {rev} /pkg/rsx.css"));
                }
                if tailwind_changed {
                    self.send_control(&format!("css {rev} {}", config::TAILWIND_URL));
                }
                if self.early_patched != Some(rev) {
                    self.send_control(&format!("patch {rev}"));
                }
            } else if cs.needs_reload() {
                for path in &cs.data {
                    self.send_control(&format!(
                        "data {rev} {}",
                        yawn::protocol::escape_line(&path.to_string_lossy())
                    ));
                }
                if self.module_swap && !cs.asset && cs.data.is_empty() {
                    for href in &cs.css {
                        self.send_control(&format!("css {rev} {href}"));
                    }
                    if self.project.dist.join("pkg/rsx.css").is_file() {
                        self.send_control(&format!("css {rev} /pkg/rsx.css"));
                    }
                    if tailwind_changed {
                        self.send_control(&format!("css {rev} {}", config::TAILWIND_URL));
                    }
                    self.send_control(&format!("module {rev}"));
                } else {
                    self.send_control(&format!("reload {rev}"));
                }
            } else {
                for href in &cs.css {
                    self.send_control(&format!("css {rev} {href}"));
                }
                if tailwind_changed {
                    self.send_control(&format!("css {rev} {}", config::TAILWIND_URL));
                }
            }
        }
    }

    fn compile_sass(&mut self, cs: &mut ChangeSet) {
        let t = Instant::now();
        let out = self.project.dist.join("assets");
        let outcome = crate::sass::compile(&self.project.assets, &out, false);
        for f in &outcome.failures {
            self.log(Level::Error, "sass", format!("{}: {}", f.file, f.message));
        }
        if !outcome.changed.is_empty() {
            self.log(
                Level::Info,
                "sass",
                format!(
                    "{} stylesheet(s) built in {}",
                    outcome.changed.len(),
                    fmt_duration(t.elapsed())
                ),
            );
        }
        cs.css.extend(outcome.changed);
    }

    fn carry_over(&mut self, cs: ChangeSet) {
        self.log(Level::Debug, "dev", "newer save while building, starting over");
        self.send_control(&format!("progress {} 0 0 ", self.rev));
        self.carry = cs;
    }

    fn run_tailwind(&mut self) -> Result<bool, String> {
        self.progress(0, 0, "tailwind", true);
        if self.tailwind.is_none() {
            let log = |m: &str| {
                self.sink.log(Level::Info, "tailwind", m);
            };
            let prepared = tailwind::Tailwind::prepare(
                &self.project.root,
                &self.project.dist,
                &self.project.config.tailwind,
                &log,
            )?;
            self.tailwind = Some(prepared.watching());
        }
        let built = self.tailwind.as_ref().expect("just set").build()?;
        self.log(Level::Info, "tailwind", format!("css built in {}", fmt_duration(built.duration)));
        self.send_control(&format!("progress {} 0 0 ", self.rev));
        Ok(built.changed)
    }

    fn build(&mut self, cs: &ChangeSet, errors: &mut Vec<String>) -> bool {
        let promoted;
        let cs = if self.promotable(cs) {
            promoted = ChangeSet { client: true, server: false, ..cs.clone() };
            &promoted
        } else {
            cs
        };
        self.build_id += 1;
        let id = self.build_id;
        let target = match (cs.client, cs.server) {
            (true, true) => "client + server",
            (true, false) => "client",
            _ => "server",
        };
        let started = Instant::now();
        let target_owned = target.to_string();
        self.sink.build(|at| BuildEvent::Started { at, id, target: target_owned });
        self.progress(0, 0, "starting", true);

        let mut counts = (0u32, 0u32); // errors, warnings
        let mut ok = true;
        let mut timings = Vec::new();

        let mut rsx_ok = true;
        let mut fast_plain_used = false;
        if cs.client {
            let rsx_t = Instant::now();
            let fast_written =
                if !cs.initial && !cs.restart && !cs.server && !cs.manual && !cs.assets {
                    let files: Vec<PathBuf> = cs.files.iter().cloned().collect();
                    rsx::refresh_plain(&self.project.root, &files)
                } else {
                    None
                };
            if let Some(written) = fast_written {
                fast_plain_used = true;
                if written > 0 {
                    self.log(Level::Debug, "rsx", format!("refreshed {written} mirrored file(s)"));
                }
                timings.push(format!("rsx {}", fmt_duration(rsx_t.elapsed())));
            } else {
                let early = !cs.initial
                    && !cs.restart
                    && !cs.server
                    && !cs.manual
                    && !cs.asset
                    && cs.data.is_empty()
                    && !cs.files.is_empty()
                    && cs.files.iter().all(|p| p.extension().is_some_and(|e| e == "rsx"));
                rsx_ok = self.compile_rsx(errors, &mut counts, early);
                if rsx_ok {
                    timings.push(format!("rsx {}", fmt_duration(rsx_t.elapsed())));
                } else {
                    ok = false;
                }
            }
        }
        let mut pending_snapshot = None;
        let mut snapshot = None;
        if cs.client && rsx_ok {
            if cs.initial {
                let root = self.project.root.clone();
                let libs = self.project.libs.clone();
                let mut cache = std::mem::take(&mut self.snapshot_cache);
                pending_snapshot = Some(std::thread::spawn(move || {
                    let t = Instant::now();
                    let read = literals::Snapshot::read(&root, &libs, &mut cache);
                    (read, cache, t.elapsed())
                }));
            } else {
                snapshot = literals::Snapshot::read(
                    &self.project.root,
                    &self.project.libs,
                    &mut self.snapshot_cache,
                );
            }
        }
        let patch = if !cs.initial
            && !cs.server
            && !cs.restart
            && !cs.files.is_empty()
            && cs.files.iter().all(|p| p.extension().is_some_and(|e| e == "rsx"))
        {
            self.literal_baseline
                .as_ref()
                .zip(snapshot.as_ref())
                .and_then(|(base, next)| base.replacements(next))
        } else {
            None
        };
        let patched = patch
            .as_ref()
            .is_some_and(|values| literals::write(&self.project.dev_dir, values).is_ok());
        self.literal_patch = patched;
        if patched {
            timings.push("literals updated, cargo skipped".into());
        }
        let mut need_server = cs.server;
        if cs.client && rsx_ok && !cs.server && !cs.initial {
            match self
                .server_baseline
                .as_ref()
                .zip(snapshot.as_ref())
                .and_then(|(base, next)| base.server_replacements(next))
            {
                Some(values) => {
                    if let Err(error) = literals::write_server(&self.project.dev_dir, &values) {
                        errors.push(format!("cannot write the server's literals: {error}"));
                        ok = false;
                    }
                }
                None => need_server = true,
            }
        }
        self.server_rebuilt = need_server && !cs.server;
        if (cs.restart || (!cs.initial && cs.server && cs.client))
            && let Some(d) = self.dynamic.as_mut()
        {
            d.reset_exports();
        }
        let mut sided = false;
        let mut early: Option<CargoDone> = None;
        let mut prebuilt: Option<
            Vec<(Vec<cargo::Parsed>, Result<std::path::PathBuf, dynamic::SideError>)>,
        > = None;
        if cs.client
            && rsx_ok
            && !patched
            && !cs.initial
            && !cs.server
            && !cs.restart
            && let Some(mut d) = self.dynamic.take()
        {
            match d.plan() {
                dynamic::Plan::Nothing => {
                    d.commit_plan();
                    self.log(Level::Debug, "client", "hot swap: no generated code changed");
                }
                dynamic::Plan::Full(why) => {
                    d.rollback_plan();
                    self.log(Level::Debug, "client", format!("full build: {why}"));
                    d.reset_exports();
                }
                dynamic::Plan::Leaves(mut leaves)
                    if self.lanes[0].as_ref().is_some_and(|l| {
                        l.lock().unwrap_or_else(|e| e.into_inner()).manifests_changed()
                    }) || (need_server
                        && !cs.server
                        && self.lanes[1].as_ref().is_some_and(|l| {
                            l.lock().unwrap_or_else(|e| e.into_inner()).manifests_changed()
                        })) =>
                {
                    let _ = &mut leaves;
                    d.rollback_plan();
                    self.log(Level::Debug, "client", "full build: manifests changed");
                    d.reset_exports();
                }
                dynamic::Plan::Leaves(mut leaves) => {
                    let t = Instant::now();
                    self.progress(0, 0, "side module", true);
                    let kill = self.build_kill.clone();
                    kill.clear();
                    let signed: Vec<String> = leaves
                        .iter()
                        .filter(|l| l.sig)
                        .map(|l| overlay::crate_name(&l.package))
                        .collect();
                    if !signed.is_empty() {
                        d.overlay.add(signed.clone());
                        d.native_overlay.add(signed);
                    }
                    let own = d.scope();
                    let names: Vec<String> =
                        leaves.iter().map(|l| overlay::crate_name(&l.package)).collect();
                    let overlay_wasm = d.overlay.active();
                    let overlay_native = d.native_overlay.active();
                    let lane_map = |lane: usize| {
                        self.lanes[lane].as_ref().map(|l| {
                            let mut l = l.lock().unwrap_or_else(|e| e.into_inner());
                            overlay::collect(&own, &names, &mut |n| l.recorded(n))
                        })
                    };
                    let mut missing: std::collections::BTreeSet<String> =
                        std::collections::BTreeSet::new();
                    let mut take = |found: Option<Result<_, Vec<String>>>| match found {
                        Some(Ok(map)) => Some(map),
                        Some(Err(m)) => {
                            missing.extend(m);
                            None
                        }
                        None => None,
                    };
                    let wasm_map = if overlay_wasm { take(lane_map(0)) } else { None };
                    let native_map = if overlay_native { take(lane_map(1)) } else { None };
                    if let Some(map) = wasm_map.as_ref().or(native_map.as_ref()) {
                        let order = overlay::sorted(&own, map, &names);
                        leaves.sort_by_key(|l| {
                            order.iter().position(|n| *n == overlay::crate_name(&l.package))
                        });
                    }
                    let nov = d.native_overlay.clone();
                    let batch: std::sync::Mutex<Option<(String, Vec<(std::path::PathBuf, bool)>)>> =
                        std::sync::Mutex::new(None);
                    let recs: Vec<Option<replay::Recorded>> = leaves
                        .iter()
                        .map(|leaf| {
                            let krate = leaf.package.replace('-', "_");
                            self.lanes[0].as_ref().and_then(|l| {
                                l.lock().unwrap_or_else(|e| e.into_inner()).recorded(&krate)
                            })
                        })
                        .collect();
                    if !overlay_wasm {
                        for (leaf, rec) in leaves.iter().zip(&recs) {
                            if !leaf.server_only && rec.is_none() {
                                missing.insert(overlay::crate_name(&leaf.package));
                            }
                        }
                    }
                    let missing_list: Vec<String> = missing.iter().cloned().collect();
                    let missing_note = if missing_list.is_empty() {
                        "the lane of the app has no recorded commands".to_string()
                    } else {
                        format!("no recorded rustc command for {}", missing_list.join(", "))
                    };
                    if !missing.is_empty() {
                        for leaf in d.crates() {
                            if missing.contains(&overlay::crate_name(&leaf.package)) {
                                let root = match &leaf.lib {
                                    Some(lib) => lib.join("src").join("lib.rs"),
                                    None => self
                                        .project
                                        .root
                                        .join(yawn_rsx::split::CRATES_DIR)
                                        .join(&leaf.dir)
                                        .join("lib.rs"),
                                };
                                if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&root) {
                                    let _ = f.set_modified(std::time::SystemTime::now());
                                }
                            }
                        }
                    }
                    let wasm_ready = leaves.iter().all(|l| l.server_only)
                        || if overlay_wasm {
                            wasm_map.is_some()
                        } else {
                            leaves.iter().zip(&recs).all(|(l, r)| l.server_only || r.is_some())
                        };
                    let dist = self.project.dist.clone();
                    let blocked = leaves.iter().any(|l| d.native_blocked(&l.dir));
                    let body_only = leaves.iter().all(|l| !l.sig);
                    let side = |d: &mut dynamic::Dynamic| {
                        if leaves.iter().all(|l| l.server_only) {
                            return vec![(Vec::new(), Ok(()))];
                        }
                        if overlay_wasm {
                            if (body_only || leaves.len() == 1) && recs.iter().all(Option::is_some)
                            {
                                let mut out = Vec::new();
                                let mut all_patched = true;
                                for (leaf, rec) in leaves.iter().zip(&recs) {
                                    let mut seen = Vec::new();
                                    let r = if leaf.server_only {
                                        Ok(())
                                    } else {
                                        d.build_side_patch_overlaid(
                                            leaf,
                                            rec.as_ref().expect("checked above"),
                                            &dist,
                                            &kill,
                                            &mut |p| seen.push(p.clone()),
                                        )
                                    };
                                    if r.is_err() {
                                        all_patched = false;
                                        break;
                                    }
                                    out.push((seen, r));
                                }
                                if all_patched {
                                    return out;
                                }
                            }
                            let mut seen = Vec::new();
                            let r = match &wasm_map {
                                Some(map) => {
                                    d.build_side_overlay(&leaves, map, &dist, &kill, &mut |p| {
                                        seen.push(p.clone())
                                    })
                                }
                                None => Err(dynamic::SideError::Fallback(missing_note.clone())),
                            };
                            return vec![(seen, r)];
                        }
                        let mut out = Vec::new();
                        for (leaf, rec) in leaves.iter().zip(&recs) {
                            let mut seen = Vec::new();
                            let r = match rec {
                                _ if leaf.server_only => Ok(()),
                                Some(rec) => d.build_side(leaf, rec, &dist, &kill, &mut |p| {
                                    seen.push(p.clone())
                                }),
                                None => Err(dynamic::SideError::Fallback(format!(
                                    "no recorded rustc command for {}",
                                    overlay::crate_name(&leaf.package)
                                ))),
                            };
                            let stop = r.is_err();
                            out.push((seen, r));
                            if stop {
                                break;
                            }
                        }
                        out
                    };
                    let results = if need_server && !cs.server && blocked {
                        self.log(
                            Level::Debug,
                            "server",
                            "full build: the crate has mutable statics",
                        );
                        let (results, done) = std::thread::scope(|scope| {
                            let job = scope.spawn(|| side(&mut d));
                            let done = self.run_cargo(false, true, errors, &mut counts);
                            (job.join().unwrap_or_default(), done)
                        });
                        early = Some(done);
                        results
                    } else if need_server && !cs.server && !leaves.is_empty() && wasm_ready {
                        let root = self.project.root.clone();
                        let env = self.lanes[1]
                            .as_ref()
                            .map(|l| l.lock().unwrap_or_else(|e| e.into_inner()).env())
                            .unwrap_or_default();
                        let dev_dir = self.project.dev_dir.clone();
                        let recs: Vec<Option<replay::Recorded>> = leaves
                            .iter()
                            .map(|leaf| {
                                let krate = leaf.package.replace('-', "_");
                                self.lanes[1].as_ref().and_then(|l| {
                                    l.lock().unwrap_or_else(|e| e.into_inner()).recorded(&krate)
                                })
                            })
                            .collect();
                        let jobs: Vec<(dynamic::Leaf, Vec<String>)> = leaves
                            .iter()
                            .map(|leaf| {
                                let args = self.cargo_args(
                                    &[
                                        "build",
                                        "-p",
                                        leaf.package.as_str(),
                                        "--lib",
                                        "--config",
                                        "profile.dev.opt-level=0",
                                    ],
                                    Some(SERVER_TARGET_DIR),
                                );
                                (leaf.clone(), args)
                            })
                            .collect();
                        let (results, built) = std::thread::scope(|scope| {
                            let job = scope.spawn(|| {
                                let mut out = Vec::new();
                                if overlay_native {
                                    if (body_only || leaves.len() == 1)
                                        && recs.iter().all(Option::is_some)
                                    {
                                        let mut patched = Vec::new();
                                        let mut all_patched = true;
                                        for (leaf, rec) in leaves.iter().zip(&recs) {
                                            let mut seen = Vec::new();
                                            let r = patch::native_patch_with_overlay(
                                                &root,
                                                &dev_dir,
                                                leaf,
                                                rec.as_ref().expect("checked above"),
                                                &nov,
                                                &kill,
                                                &mut |p| seen.push(p.clone()),
                                            );
                                            if r.is_err() {
                                                all_patched = false;
                                                break;
                                            }
                                            patched.push((seen, r));
                                        }
                                        if all_patched {
                                            return patched;
                                        }
                                    }
                                    let mut seen = Vec::new();
                                    let r = match &native_map {
                                        Some(map) => dynamic::Dynamic::native_overlay_chain(
                                            &dev_dir,
                                            &nov,
                                            &own,
                                            map,
                                            &leaves,
                                            &kill,
                                            &mut |p| seen.push(p.clone()),
                                        ),
                                        None => Err(dynamic::SideError::Fallback(format!(
                                            "server: {missing_note}"
                                        ))),
                                    };
                                    match r {
                                        Ok(list) => {
                                            let parts: Vec<(std::path::PathBuf, bool)> = list
                                                .iter()
                                                .map(|(_, rlib, full)| (rlib.clone(), !full))
                                                .collect();
                                            let key = list
                                                .iter()
                                                .filter(|(_, _, full)| *full)
                                                .filter_map(|(name, _, _)| {
                                                    leaves.iter().find(|l| {
                                                        overlay::crate_name(&l.package) == *name
                                                    })
                                                })
                                                .map(|l| l.dir.clone())
                                                .collect::<Vec<_>>()
                                                .join("+");
                                            *batch.lock().unwrap_or_else(|e| e.into_inner()) =
                                                Some((key, parts));
                                            out.push((seen, Ok(std::path::PathBuf::new())));
                                        }
                                        Err(e) => out.push((seen, Err(e))),
                                    }
                                    return out;
                                }
                                for ((leaf, args), rec) in jobs.iter().zip(&recs) {
                                    let args: Vec<&str> = args.iter().map(String::as_str).collect();
                                    let mut seen = Vec::new();
                                    let r = match rec {
                                        Some(rec) => {
                                            match patch::native_patch(
                                                &root,
                                                &dev_dir,
                                                leaf,
                                                rec,
                                                &kill,
                                                &mut |p| seen.push(p.clone()),
                                            ) {
                                                Ok(rlib) => Ok(rlib),
                                                Err(why) => {
                                                    if std::env::var_os("YAWN_PROFILE").is_some()
                                                        && let dynamic::SideError::Fallback(w) =
                                                            &why
                                                    {
                                                        huss_core::profile::push(format!(
                                                            "SIDE-PROF patch skipped: {w}"
                                                        ));
                                                    }
                                                    dynamic::Dynamic::native_rustc(
                                                        &dev_dir,
                                                        "native-tmp",
                                                        leaf,
                                                        rec,
                                                        &kill,
                                                        &mut |p| seen.push(p.clone()),
                                                    )
                                                }
                                            }
                                        }
                                        None => dynamic::Dynamic::native_cargo(
                                            &root,
                                            leaf,
                                            &args,
                                            &env,
                                            &kill,
                                            &mut |p| seen.push(p.clone()),
                                        ),
                                    };
                                    let stop = r.is_err();
                                    out.push((seen, r));
                                    if stop {
                                        break;
                                    }
                                }
                                out
                            });
                            let results = side(&mut d);
                            (results, job.join().unwrap_or_default())
                        });
                        prebuilt = Some(built);
                        results
                    } else {
                        side(&mut d)
                    };
                    let mut all = true;
                    for (seen, r) in results {
                        match r {
                            Ok(()) => {
                                for p in &seen {
                                    self.report(p, errors, &mut counts, "client");
                                }
                            }
                            Err(dynamic::SideError::Failed) => {
                                for p in &seen {
                                    self.report(p, errors, &mut counts, "client");
                                }
                                self.report_plain(&seen, errors, &mut counts, "client");
                                ok = false;
                                sided = true;
                                all = false;
                            }
                            Err(dynamic::SideError::Fallback(why)) => {
                                self.log(Level::Debug, "client", format!("full build: {why}"));
                                d.reset_exports();
                                all = false;
                            }
                        }
                    }
                    if all {
                        sided = true;
                        timings.push(format!("side module {}", fmt_duration(t.elapsed())));
                        if need_server && !cs.server && !blocked {
                            let t = Instant::now();
                            let mut done = true;
                            let mut batch_done = false;
                            for leaf in &leaves {
                                if batch_done {
                                    break;
                                }
                                let ready = prebuilt
                                    .as_mut()
                                    .filter(|p| !p.is_empty())
                                    .map(|p| p.remove(0));
                                let (seen, r) = match ready {
                                    Some((seen, Ok(rlib))) => {
                                        let taken =
                                            batch.lock().unwrap_or_else(|e| e.into_inner()).take();
                                        let r = match taken {
                                            Some((key, parts)) => {
                                                batch_done = true;
                                                d.link_native_parts(
                                                    &key,
                                                    &parts,
                                                    &self.project.dev_dir,
                                                )
                                            }
                                            None => {
                                                let krate = overlay::crate_name(&leaf.package);
                                                let support_dir = self
                                                    .project
                                                    .dev_dir
                                                    .join("native-patch-ov")
                                                    .join(&leaf.dir);
                                                let ov_rlib = overlay_native
                                                    .then(|| nov.rlib(&krate))
                                                    .flatten();
                                                let r = if let Some(ov) = ov_rlib.as_deref()
                                                    && let Some(dir) =
                                                        overlay::prepare_native_support_dir(
                                                            &rlib,
                                                            ov,
                                                            &support_dir,
                                                        ) {
                                                    d.link_native_parts(
                                                        &leaf.dir,
                                                        &[(rlib.clone(), false), (dir, true)],
                                                        &self.project.dev_dir,
                                                    )
                                                } else {
                                                    d.link_native(
                                                        leaf,
                                                        &rlib,
                                                        &self.project.dev_dir,
                                                    )
                                                };
                                                if overlay_native
                                                    && matches!(
                                                        r,
                                                        Err(dynamic::SideError::Fallback(_))
                                                    )
                                                    && let Some(map) = &native_map
                                                {
                                                    let mut retry_seen = Vec::new();
                                                    match dynamic::Dynamic::native_overlay_chain(
                                                        &self.project.dev_dir,
                                                        &nov,
                                                        &own,
                                                        map,
                                                        &leaves,
                                                        &kill,
                                                        &mut |p| retry_seen.push(p.clone()),
                                                    ) {
                                                        Ok(list) => {
                                                            let parts: Vec<(
                                                                std::path::PathBuf,
                                                                bool,
                                                            )> = list
                                                                .iter()
                                                                .map(|(_, r, full)| {
                                                                    (r.clone(), !full)
                                                                })
                                                                .collect();
                                                            let key = list
                                                                .iter()
                                                                .filter(|(_, _, full)| *full)
                                                                .filter_map(|(name, _, _)| {
                                                                    leaves.iter().find(|l| {
                                                                        overlay::crate_name(
                                                                            &l.package,
                                                                        ) == *name
                                                                    })
                                                                })
                                                                .map(|l| l.dir.clone())
                                                                .collect::<Vec<_>>()
                                                                .join("+");
                                                            batch_done = true;
                                                            d.link_native_parts(
                                                                &key,
                                                                &parts,
                                                                &self.project.dev_dir,
                                                            )
                                                        }
                                                        Err(e) => Err(e),
                                                    }
                                                } else {
                                                    r
                                                }
                                            }
                                        };
                                        (seen, r)
                                    }
                                    Some((seen, Err(e))) => (seen, Err(e)),
                                    None => {
                                        let args = self.cargo_args(
                                            &[
                                                "build",
                                                "-p",
                                                leaf.package.as_str(),
                                                "--lib",
                                                "--config",
                                                "profile.dev.opt-level=0",
                                            ],
                                            Some(SERVER_TARGET_DIR),
                                        );
                                        let args: Vec<&str> =
                                            args.iter().map(String::as_str).collect();
                                        let env = self.lanes[1]
                                            .as_ref()
                                            .map(|l| {
                                                l.lock().unwrap_or_else(|e| e.into_inner()).env()
                                            })
                                            .unwrap_or_default();
                                        let mut seen = Vec::new();
                                        let r = d.build_native(
                                            leaf,
                                            &args,
                                            &env,
                                            &self.project.dev_dir,
                                            &kill,
                                            &mut |p| seen.push(p.clone()),
                                        );
                                        (seen, r)
                                    }
                                };
                                match r {
                                    Ok(()) => {
                                        for p in &seen {
                                            self.report(p, errors, &mut counts, "server");
                                        }
                                    }
                                    Err(dynamic::SideError::Failed) => {
                                        for p in &seen {
                                            self.report(p, errors, &mut counts, "server");
                                        }
                                        self.report_plain(&seen, errors, &mut counts, "server");
                                        ok = false;
                                        done = false;
                                        need_server = false;
                                        break;
                                    }
                                    Err(dynamic::SideError::Fallback(why)) => {
                                        self.log(
                                            Level::Debug,
                                            "server",
                                            format!("full build: {why}"),
                                        );
                                        done = false;
                                        break;
                                    }
                                }
                            }
                            if done {
                                need_server = false;
                                self.server_rebuilt = false;
                                timings
                                    .push(format!("server module {}", fmt_duration(t.elapsed())));
                                if let Some(next) = snapshot.clone() {
                                    let _ = literals::write_server(
                                        &self.project.dev_dir,
                                        &Default::default(),
                                    );
                                    self.server_baseline = Some(next);
                                }
                            }
                        }
                        if let Some(next) = snapshot.clone() {
                            let _ = literals::write(&self.project.dev_dir, &Default::default());
                            self.literal_baseline = Some(next);
                        }
                    }
                    if all && ok && !self.superseded() {
                        d.commit_plan();
                    } else {
                        d.rollback_plan();
                    }
                }
            }
            self.dynamic = Some(d);
        }
        self.module_swap = sided;
        if ok && sided && fast_plain_used && !need_server {
            yawn_rsx::project::refresh_project_stamp(&self.project.root);
        }
        let client = cs.client && rsx_ok && !patched && !sided;
        let server = need_server && !self.stopping();
        if client || server {
            self.progress(0, 0, "cargo", true);
            let mark = errors.len();
            let counts_before = counts;
            let heals = client && self.project.root.join(yawn_rsx::manifest::MANIFEST).is_file();
            if heals {
                *self.held.borrow_mut() = Some(Vec::new());
            }
            let mut done = match early.take() {
                Some(done) if !client => done,
                _ => self.run_cargo(client, server, errors, &mut counts),
            };
            if !done.ok
                && !self.superseded()
                && errors.len() > mark
                && errors[mark..].iter().any(|e| {
                    e.contains("error writing dependencies")
                        || (e.contains("couldn't find file") && e.contains("crates/"))
                })
            {
                errors.truncate(mark);
                counts = counts_before;
                done = self.run_cargo(client, server, errors, &mut counts);
            }
            let mut healed = 0;
            let mut unmarked = false;
            while !done.ok
                && client
                && healed < 4
                && !self.superseded()
                && errors.len() > mark
                && (crate::heal::attempt(&self.project.root)
                    || errors[mark..]
                        .iter()
                        .any(|e| crate::heal::unmark(&self.project.root, e, &mut unmarked))
                    || errors[mark..]
                        .iter()
                        .any(|e| crate::heal::unmark_client(&self.project.root, e, &mut unmarked)))
            {
                healed += 1;
                self.log(
                    Level::Info,
                    "taint",
                    "found server-only code in the browser build; marking it and building again",
                );
                let _ = rsx::compile_whole(&self.project.root);
                errors.truncate(mark);
                counts = counts_before;
                if let Some(held) = self.held.borrow_mut().as_mut() {
                    held.clear();
                }
                done = self.run_cargo(client, server, errors, &mut counts);
            }
            if let Some(held) = self.held.borrow_mut().take()
                && !done.ok
            {
                for ev in held {
                    self.sink.send(Event::Log(ev));
                }
            }
            if self.retry_exports {
                self.retry_exports = false;
                errors.truncate(mark);
                counts = counts_before;
                done = self.run_cargo(client, server, errors, &mut counts);
            }
            if self.dropped_dynamic {
                self.dropped_dynamic = false;
                errors.truncate(mark);
                let again = self.run_cargo(true, false, errors, &mut counts);
                done.ok = again.ok;
                done.client = again.client;
            }
            ok &= done.ok;
            if let Some((client_ok, cargo_t, bindgen_t)) = done.client {
                timings.push(format!("client cargo {}", fmt_duration(cargo_t)));
                if let Some(t) = bindgen_t {
                    timings.push(format!("wasm-bindgen {}", fmt_duration(t)));
                }
                let chip = if client_ok {
                    format!("✓ {}", fmt_duration(cargo_t + bindgen_t.unwrap_or_default()))
                } else {
                    "✗ failed".to_string()
                };
                self.sink.info("client", chip);
            }
            if let Some(t) = done.server {
                timings.push(format!("server cargo {}", fmt_duration(t)));
            }
        }
        if let Some(handle) = pending_snapshot.take()
            && let Ok((read, cache, took)) = handle.join()
        {
            self.snapshot_cache = cache;
            snapshot = read;
            timings.push(format!("literals {} (background)", fmt_duration(took)));
        }
        if crate::build::scan_objects() {
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                self.sink.log(
                    Level::Warn,
                    "server",
                    "browser-only code in the server build is checked by `yawn build` only on this system",
                );
            }
        }
        if ok
            && !crate::build::scan_objects()
            && self.project.root.join(yawn_rsx::manifest::MANIFEST).is_file()
        {
            let exe =
                self.project.root.join(SERVER_TARGET_DIR).join("debug").join(&self.project.package);
            let mut newest: std::collections::BTreeMap<String, (u64, PathBuf)> = Default::default();
            if let Ok(dir) = std::fs::read_dir(self.project.dev_dir.join("native")) {
                for entry in dir.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let Some(stem) = name.strip_suffix(".so") else { continue };
                    let Some((key, version)) = stem.rsplit_once('.') else { continue };
                    let Ok(version) = version.parse::<u64>() else { continue };
                    if newest.get(key).is_none_or(|(v, _)| *v < version) {
                        newest.insert(key.to_string(), (version, entry.path()));
                    }
                }
            }
            let libs: Vec<PathBuf> = newest.into_values().map(|(_, p)| p).collect();
            let scan_started = Instant::now();
            let found = crate::build::server_trap(&exe, &libs);
            self.sink.log(
                Level::Debug,
                "server",
                format!(
                    "native scan of {} file(s) took {}",
                    libs.len() + 1,
                    fmt_duration(scan_started.elapsed())
                ),
            );
            if let Some(hit) = found {
                self.sink.log(
                    Level::Error,
                    "server",
                    format!("browser-only code is reachable from the server build\n{hit}"),
                );
                errors.push(format!("browser-only code is reachable from the server build\n{hit}"));
                ok = false;
            }
        }
        if ok && server {
            if let Some(d) = self.dynamic.as_mut() {
                d.reset_native(&self.project.dev_dir);
            }
            if let Err(error) = literals::write_server(&self.project.dev_dir, &Default::default()) {
                errors.push(format!("cannot reset the server's literals: {error}"));
                ok = false;
            } else if snapshot.is_some() {
                self.server_baseline = snapshot.clone();
            }
        }
        if ok && client {
            if let Err(error) = literals::write(&self.project.dev_dir, &Default::default()) {
                errors.push(format!("cannot reset dev literals: {error}"));
                ok = false;
            } else {
                self.literal_baseline = snapshot;
            }
        }
        let duration = started.elapsed();
        if self.superseded() {
            return false;
        }
        self.sink.build(|at| BuildEvent::Finished {
            at,
            id,
            target: target.to_string(),
            ok,
            duration,
            warnings: counts.1,
            errors: counts.0,
        });
        // the browser's progress bar is over
        self.send_control(&format!("progress {} 0 0 ", self.rev));
        if ok
            && !self.warmed
            && self.dynamic.is_some()
            && std::env::var_os("YAWN_NO_WARM").is_none()
        {
            self.warmed = true;
            let leaves = self.dynamic.as_ref().map(|d| d.crates()).unwrap_or_default();
            let mut jobs: Vec<(dynamic::Leaf, replay::Recorded, bool)> = Vec::new();
            for leaf in leaves {
                let krate = leaf.package.replace('-', "_");
                for (lane, native) in [(0, false), (1, true)] {
                    let rec = self.lanes[lane]
                        .as_ref()
                        .and_then(|l| l.lock().unwrap_or_else(|e| e.into_inner()).recorded(&krate));
                    if let Some(rec) = rec {
                        jobs.push((leaf.clone(), rec, native));
                    }
                }
            }
            self.warm_kill.clear();
            dynamic::warm(self.project.dev_dir.clone(), jobs, self.warm_kill.clone());
        }
        for line in huss_core::profile::take().iter().filter(|l| !l.contains(" native-rustc ")) {
            self.log(Level::Info, "profile", line.trim_start_matches("SIDE-PROF "));
        }
        let (before, after) = memory::release();
        if std::env::var_os("YAWN_PROFILE").is_some() && before > 0 {
            self.log(
                Level::Info,
                "profile",
                format!("memory {} MB -> {} MB", before / 1024, after / 1024),
            );
        }
        if ok {
            self.log(
                Level::Info,
                "build",
                format!("{target} built in {} ({})", fmt_duration(duration), timings.join(", ")),
            );
        }
        ok
    }

    /// Whether a change of server files that had no mirror yet (a new file) can go through the
    /// module swap after all: once the sources are compiled, each of them has one
    fn promotable(&mut self, cs: &ChangeSet) -> bool {
        if !cs.server
            || cs.initial
            || cs.restart
            || cs.files.is_empty()
            || self.dynamic.is_none()
            || self.server_exe.is_none()
        {
            return false;
        }
        let handler = |f: &PathBuf| {
            f.extension().is_some_and(|e| e == "rs")
                && (f.starts_with("src/api")
                    || f.starts_with("src/server")
                    || f == Path::new("src/server.rs"))
        };
        if !cs.files.iter().all(handler) {
            return false;
        }
        let (mut errors, mut counts) = (Vec::new(), (0u32, 0u32));
        if !self.compile_rsx(&mut errors, &mut counts, false) {
            return false;
        }
        let mirrors =
            self.project.root.join(yawn_rsx::project::OUT_DIR).join(yawn_rsx::mirror::DIR);
        cs.files
            .iter()
            .all(|f| f.strip_prefix("src").is_ok_and(|under| mirrors.join(under).is_file()))
    }

    fn compile_rsx(
        &mut self,
        errors: &mut Vec<String>,
        counts: &mut (u32, u32),
        early: bool,
    ) -> bool {
        yawn_rsx::project::DevMark::refresh(&self.project.root);
        let rsx_result = if early
            && self.server.is_some()
            && let (Some(base), Some(server_base)) =
                (self.literal_baseline.as_ref(), self.server_baseline.as_ref())
        {
            let (root, libs, dev_dir) =
                (&self.project.root, &self.project.libs, &self.project.dev_dir);
            let (cache, server, rev) = (&mut self.snapshot_cache, &self.server, self.rev);
            let mut sent = false;
            let mut after_files = || {
                let Some(next) = literals::Snapshot::read(root, libs, cache) else { return };
                let Some(values) = base.replacements(&next) else { return };
                let Some(server_values) = server_base.server_replacements(&next) else { return };
                if literals::write_server(dev_dir, &server_values).is_err()
                    || literals::write(dev_dir, &values).is_err()
                {
                    return;
                }
                if let Some(sp) = server
                    && let Some(stdin) = sp.stdin.borrow_mut().as_mut()
                    && writeln!(stdin, "patch {rev}").and_then(|_| stdin.flush()).is_ok()
                {
                    sent = true;
                }
            };
            let result = rsx::compile_with_checkpoint(root, &mut after_files);
            if sent {
                self.early_patched = Some(rev);
            }
            result
        } else {
            rsx::compile(&self.project.root)
        };
        match rsx_result {
            Ok(report) => {
                if report.written > 0 {
                    self.log(
                        Level::Debug,
                        "rsx",
                        format!(
                            "compiled {} file(s), {} written",
                            report.sources.len(),
                            report.written
                        ),
                    );
                    for l in rsx::style_warnings(&self.project.root) {
                        let ev = LogEvent::new(self.sink.elapsed(), Level::Warn, "rsx", &l.message)
                            .at_location(Location::new(&l.file, l.line, l.col));
                        self.sink.send(Event::Log(ev));
                        counts.1 += 1;
                    }
                }
                true
            }
            Err(diags) => {
                for d in &diags {
                    let l = rsx::locate(d);
                    let ev = LogEvent::new(self.sink.elapsed(), Level::Error, "rsx", &l.message)
                        .at_location(Location::new(&l.file, l.line, l.col));
                    self.sink.send(Event::Log(ev));
                    counts.0 += 1;
                    if errors.len() < 6 {
                        errors.push(l.rendered);
                    }
                }
                false
            }
        }
    }

    fn cargo_args(&self, args: &[&str], target_dir: Option<&str>) -> Vec<String> {
        let mut v: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        if self.project.root.join(yawn_rsx::manifest::MANIFEST).is_file() {
            v.extend(["--manifest-path".into(), yawn_rsx::manifest::MANIFEST.into()]);
            v.extend(["--target-dir".into(), target_dir.unwrap_or("target").into()]);
        } else if let Some(dir) = target_dir {
            v.extend(["--target-dir".into(), dir.into()]);
        }
        v
    }

    /// A failed rustc replay that left no error diagnostic: its plain stderr is all there is
    fn report_plain(
        &self,
        seen: &[Parsed],
        errors: &mut Vec<String>,
        counts: &mut (u32, u32),
        label: &'static str,
    ) {
        if seen.iter().any(|p| matches!(p, Parsed::Diagnostic(d) if d.level == Level::Error)) {
            return;
        }
        for p in seen {
            if let Parsed::Other(line) = p {
                self.log(Level::Error, label, line);
                counts.0 += 1;
                if errors.len() < 6 {
                    errors.push(line.clone());
                }
            }
        }
    }

    fn report(
        &self,
        p: &Parsed,
        errors: &mut Vec<String>,
        counts: &mut (u32, u32),
        label: &'static str,
    ) {
        match p {
            Parsed::Diagnostic(d) => {
                let mut ev = LogEvent::new(self.sink.elapsed(), d.level, label, &d.message);
                // Show `.rsx` errors at their location.
                let location = d.location.as_ref().map(|l| {
                    match rsx::remap(&self.project.root, &l.file, l.line, l.col) {
                        Some((file, line, col)) => Location::new(file, line, col),
                        None => l.clone(),
                    }
                });
                if let Some(l) = &location {
                    ev = ev.at_location(l.clone());
                }
                if let Some(c) = &d.code {
                    ev = ev.with_code(c);
                }
                if d.level == Level::Error {
                    counts.0 += 1;
                    if errors.len() < 6 {
                        let loc = location.as_ref().map(|l| format!("{l} ")).unwrap_or_default();
                        let code = d.code.as_ref().map(|c| format!("[{c}] ")).unwrap_or_default();
                        errors.push(format!("{loc}{code}{}", d.message));
                    }
                } else {
                    counts.1 += 1;
                }
                if d.level == Level::Error
                    && let Some(held) = self.held.borrow_mut().as_mut()
                {
                    held.push(ev);
                } else {
                    self.sink.send(Event::Log(ev));
                }
            }
            Parsed::Compiling(name) => {
                self.log(Level::Debug, "cargo", format!("compiling {name}"));
            }
            Parsed::Progress { done, total, running } => {
                let names = running.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
                let more = running.len().saturating_sub(4);
                let label = if more > 0 {
                    format!("{label}: {names} +{more}")
                } else {
                    format!("{label}: {names}")
                };
                self.progress(*done, *total, label.trim_end_matches(": "), false);
            }
            Parsed::Other(line) if line.contains("Blocking") => {
                self.log(Level::Debug, "cargo", line);
            }
            Parsed::Other(_) | Parsed::Artifact(_) => {}
        }
    }

    fn run_cargo(
        &mut self,
        client: bool,
        server: bool,
        errors: &mut Vec<String>,
        counts: &mut (u32, u32),
    ) -> CargoDone {
        let root = self.project.root.clone();
        let package = self.project.package.clone();
        // `cargo rustc` so `Cargo.toml` needs no `crate-type = ["cdylib"]`
        let mut client_args = self.cargo_args(
            &["rustc", "--lib", "--target", WASM_TARGET, "--crate-type", "cdylib"],
            Some(CLIENT_TARGET_DIR),
        );
        // UB/debug assertions bloat dev wasm with megabytes of duplicated precondition strings
        // and checks (and side modules already compile with `debug-assertions=off`).
        if !has_dev_debug_assertions(&root) {
            client_args.extend(["--config".into(), "profile.dev.debug-assertions=false".into()]);
        }
        // The app's crates follow the project's `[profile.dev]`: a size-tuned profile makes the
        // module wasm-bindgen reads much smaller, and a plain one stays unoptimized
        // The dev server binary is never shipped, so skip the project's size-tuned `[profile.dev]`
        let mut server_args = self.cargo_args(
            &["rustc", "--bin", &package, "--config", "profile.dev.opt-level=0"],
            Some(SERVER_TARGET_DIR),
        );
        let link_trap = std::fs::read_to_string(root.join(yawn_rsx::manifest::MANIFEST))
            .is_ok_and(|m| m.contains("yawn-link-trap"));
        if link_trap {
            server_args.extend(["--features".into(), "yawn-link-trap".into()]);
        }
        if client && server && cargo_is_nightly() {
            client_args.extend(["-Z".into(), "fine-grain-locking".into()]);
            server_args.extend(["-Z".into(), "fine-grain-locking".into()]);
        }
        if let Some(d) = &self.dynamic
            && let Some(arg) = d.server_link_arg()
        {
            server_args.extend(["--".into(), arg]);
        }
        if link_trap && cfg!(target_os = "linux") && !crate::build::scan_objects() {
            if !server_args.iter().any(|a| a == "--") {
                server_args.push("--".into());
            }
            server_args.push("-Clink-arg=-Wl,--emit-relocs".into());
        }
        // The name section is over half the module and wasm-bindgen would drop it anyway
        let split = self.split_wasm();
        if split {
            client_args.extend(["--".into(), "-Clink-arg=--emit-relocs".into()]);
        } else if std::env::var_os("YAWN_WASM_NAMES").is_none() {
            client_args.extend(["--".into(), "-Clink-arg=--strip-all".into()]);
        }
        if let Some(d) = &self.dynamic {
            if !client_args.iter().any(|a| a == "--") {
                client_args.push("--".into());
            }
            client_args.push(d.link_arg());
        }
        let pic_env: Vec<(String, String)> = Vec::new();
        let server_env: Vec<(String, String)> = Vec::new();
        let kill = self.build_kill.clone();
        kill.clear();
        let (tx, rx) = mpsc::channel::<CargoMsg>();
        let mut done = CargoDone { ok: true, client: None, server: None };
        let mut progress: HashMap<&'static str, (u32, u32)> = HashMap::new();
        std::thread::scope(|scope| {
            let spawn = |label: &'static str,
                         args: Vec<String>,
                         lane: Option<Arc<Mutex<replay::Lane>>>,
                         extra: Vec<(String, String)>| {
                let (tx, root, kill, package) =
                    (tx.clone(), root.clone(), kill.clone(), package.clone());
                scope.spawn(move || {
                    let args: Vec<&str> = args.iter().map(String::as_str).collect();
                    let (mut wasm, mut exe) = (None, None);
                    let stale_rlibs: std::cell::RefCell<std::collections::BTreeSet<PathBuf>> =
                        std::cell::RefCell::new(std::collections::BTreeSet::new());
                    let mut handle = |p: &Parsed| {
                        if let Parsed::Diagnostic(d) = p
                            && d.level == Level::Error
                            && d.message.contains("undefined symbol: anon.")
                            && d.message.contains(".llvm.")
                        {
                            for part in d.message.split_whitespace() {
                                if let Some(rlib) = part.split('(').next()
                                    && rlib.ends_with(".rlib")
                                {
                                    stale_rlibs.borrow_mut().insert(PathBuf::from(rlib));
                                }
                            }
                        }
                        if let Parsed::Artifact(a) = p {
                            if label == "client" {
                                if let Some(f) = a
                                    .files
                                    .iter()
                                    .find(|f| f.extension().is_some_and(|e| e == "wasm"))
                                {
                                    wasm = Some((f.clone(), a.fresh));
                                }
                            } else if a.name == package {
                                exe = a.executable.clone().map(|p| (p, a.fresh)).or(exe.take());
                            }
                            if let Some(l) = &lane
                                && let Ok(mut l) = l.try_lock()
                            {
                                l.note(a);
                            }
                        }
                        let _ = tx.send(CargoMsg::Event(label, p.clone()));
                    };
                    let replayed = lane.as_ref().and_then(|l| {
                        l.lock().unwrap_or_else(|e| e.into_inner()).try_run(&kill, &mut handle)
                    });
                    let run = match replayed {
                        Some(run) => Ok(run),
                        None => {
                            let mut env = lane
                                .as_ref()
                                .map(|l| {
                                    let mut l = l.lock().unwrap_or_else(|e| e.into_inner());
                                    l.begin();
                                    l.env()
                                })
                                .unwrap_or_default();
                            env.extend(extra);
                            let mut run = cargo::run_with(&args, &root, &kill, &env, &mut handle);
                            let to_clean = std::mem::take(&mut *stale_rlibs.borrow_mut());
                            if matches!(&run, Ok(r) if !r.ok) && !to_clean.is_empty() {
                                // Recover from rustc's wasm32 stale-incremental-CGU bug
                                // (`undefined symbol: anon.*.llvm.*`): wipe only the offending
                                // crate's incremental cache and build output, then retry once.
                                for rlib in to_clean {
                                    let fname = rlib
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or_default();
                                    let krate = fname
                                        .strip_prefix("lib")
                                        .and_then(|s| s.rsplit_once('-').map(|(k, _)| k))
                                        .unwrap_or_default();
                                    // Walk up to `<profile>` (e.g. `.../debug`)
                                    let mut cur = rlib.parent();
                                    while let Some(dir) = cur {
                                        if dir.join("incremental").is_dir() {
                                            if !krate.is_empty()
                                                && let Ok(rd) =
                                                    std::fs::read_dir(dir.join("incremental"))
                                            {
                                                let pref = format!("{krate}-");
                                                for e in rd.flatten() {
                                                    if e.file_name()
                                                        .to_string_lossy()
                                                        .starts_with(&pref)
                                                    {
                                                        let _ = std::fs::remove_dir_all(e.path());
                                                    }
                                                }
                                            }
                                            break;
                                        }
                                        cur = dir.parent();
                                    }
                                    // Remove `<build>/<pkg>/<hash>` (or the rlib itself)
                                    if let Some(out_dir) = rlib.parent()
                                        && out_dir.file_name().is_some_and(|n| n == "out")
                                        && let Some(hash_dir) = out_dir.parent()
                                    {
                                        let _ = std::fs::remove_dir_all(hash_dir);
                                    } else {
                                        let _ = std::fs::remove_file(&rlib);
                                    }
                                }
                                if let Some(l) = &lane {
                                    l.lock().unwrap_or_else(|e| e.into_inner()).begin();
                                }
                                run = cargo::run_with(&args, &root, &kill, &env, &mut handle);
                            }
                            if let (Some(l), Ok(r)) = (&lane, &run)
                                && r.ok
                            {
                                l.lock().unwrap_or_else(|e| e.into_inner()).complete();
                            }
                            run
                        }
                    };
                    let _ = tx.send(CargoMsg::Done(label, Box::new(Finished { run, wasm, exe })));
                });
            };
            if client {
                spawn("client", client_args, self.lanes[0].clone(), pic_env);
            }
            if server {
                spawn("server", server_args, self.lanes[1].clone(), server_env);
            }
            drop(tx);
            let mut cut = false;
            let mut pending_bindgen: Option<(
                Duration,
                PathBuf,
                PathBuf,
                std::thread::ScopedJoinHandle<'_, (Result<(), String>, Duration)>,
            )> = None;
            loop {
                // a newer save makes this build pointless: stop cargo, the next cycle starts at once
                if !cut && self.superseded() {
                    cut = true;
                    kill.kill();
                }
                let msg = match rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(m) => m,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                match msg {
                    // two builds report their own `[n/m]`; the browser gets the sum
                    CargoMsg::Event(label, Parsed::Progress { done: d, total, running }) => {
                        progress.insert(label, (d, total));
                        let build = self.build_id;
                        self.sink.build(|at| BuildEvent::Lane {
                            at,
                            id: build,
                            lane: label.to_string(),
                            done: d,
                            total,
                        });
                        let (d, total) =
                            progress.values().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
                        let names = running.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
                        let more = running.len().saturating_sub(4);
                        let text = if more > 0 {
                            format!("{label}: {names} +{more}")
                        } else {
                            format!("{label}: {names}")
                        };
                        self.progress(d, total, text.trim_end_matches(": "), false);
                    }
                    CargoMsg::Event(label, p) => self.report(&p, errors, counts, label),
                    CargoMsg::Done(label, result) => {
                        let Finished { run, wasm, exe } = *result;
                        if label == "client" {
                            match self.prepare_client(run, wasm, errors, counts) {
                                ClientStage::Done(ok, cargo_t, bg_t) => {
                                    done.ok &= ok;
                                    done.client = Some((ok, cargo_t, bg_t));
                                }
                                ClientStage::NeedsBindgen {
                                    run_dur,
                                    wasm_path,
                                    out,
                                    tool,
                                    demangle,
                                    remove_names,
                                    keep_linker_exports,
                                } => {
                                    self.progress(0, 0, "client: wasm-bindgen", true);
                                    let w = wasm_path.clone();
                                    let o = out.clone();
                                    let handle = scope.spawn(move || {
                                        let t = Instant::now();
                                        let opts = wasm_bindgen::Options {
                                            out_name: CLIENT_BUNDLE,
                                            demangle,
                                            remove_names,
                                            keep_linker_exports,
                                        };
                                        let r = wasm_bindgen::run(&tool, &w, &o, &opts);
                                        (r, t.elapsed())
                                    });
                                    pending_bindgen = Some((run_dur, wasm_path, out, handle));
                                }
                            }
                        } else {
                            let r = self.finish_server(run, exe, errors, counts);
                            done.ok &= r.0;
                            done.server = Some(r.1);
                        }
                    }
                }
            }
            if let Some((run_dur, wasm_path, out, handle)) = pending_bindgen {
                let (result, bg_dur) = handle.join().unwrap_or_else(|_| {
                    (Err("wasm-bindgen thread panicked".into()), Duration::ZERO)
                });
                let r = self.finalize_client_bindgen(
                    run_dur, bg_dur, result, &wasm_path, &out, errors, counts,
                );
                done.ok &= r.0;
                done.client = Some(r);
            }
        });
        yawn_rsx::manifest::sync_lock_back(&root);
        if done.ok {
            for lane in self.lanes.iter().flatten() {
                let mut lane = lane.lock().unwrap_or_else(|e| e.into_inner());
                if lane.kept() {
                    lane.keep();
                }
            }
        }
        done
    }

    fn prepare_client(
        &mut self,
        run: std::io::Result<cargo::CargoRun>,
        wasm: Option<(PathBuf, bool)>,
        errors: &mut Vec<String>,
        counts: &mut (u32, u32),
    ) -> ClientStage {
        let run = match run {
            Ok(r) => r,
            Err(e) => {
                errors.push(e.to_string());
                self.log(Level::Error, "client", e.to_string());
                return ClientStage::Done(false, Duration::ZERO, None);
            }
        };
        if self.stopping() || self.superseded() {
            return ClientStage::Done(false, run.duration, None);
        }
        if !run.ok && run.errors == 0 && self.dynamic.is_some() {
            if let Some(d) = self.dynamic.as_mut()
                && d.exports_reused
            {
                d.reset_exports();
                self.retry_exports = true;
                self.log(
                    Level::Debug,
                    "client",
                    "cached export list failed to link; resetting exports and retrying",
                );
                return ClientStage::Done(false, run.duration, None);
            }
            let why = run.other.iter().rev().find(|l| !l.starts_with("warning")).cloned();
            self.log(
                Level::Info,
                "client",
                format!(
                    "route hot-swap off: the position-independent build failed ({})",
                    why.unwrap_or_default()
                ),
            );
            self.dynamic = None;
            self.dropped_dynamic = true;
            return ClientStage::Done(false, run.duration, None);
        }
        if !run.ok {
            if run.errors == 0 {
                for l in run.other.iter().filter(|l| !l.starts_with("warning")).take(6) {
                    errors.push(l.clone());
                    self.log(Level::Error, "client", l);
                    counts.0 += 1;
                }
                if run.other.iter().any(|l| {
                    l.contains("wasm32-unknown-unknown") && l.contains("not installed")
                        || l.contains("can't find crate for `core`")
                }) {
                    self.log(
                        Level::Info,
                        "client",
                        format!("hint: rustup target add {WASM_TARGET}"),
                    );
                }
            }
            return ClientStage::Done(false, run.duration, None);
        }
        let Some((wasm_path, wasm_fresh)) = wasm else {
            let msg = "cargo built no wasm module: the project needs a library (src/lib.rs, or src/main.rsx)";
            errors.push(msg.into());
            self.log(Level::Error, "client", msg);
            counts.0 += 1;
            return ClientStage::Done(false, run.duration, None);
        };

        let out = self.project.dist.join("pkg");
        let bundle_current =
            bundle_is_current(&wasm_path, &out.join(format!("{CLIENT_BUNDLE}_bg.wasm")));
        let mut relinked = false;
        if let Some(mut d) = self.dynamic.take() {
            if wasm_fresh && d.exports_reused && bundle_current {
                self.log(Level::Debug, "client", "exports unchanged (cached), skipping scan");
            } else {
                let kill = self.build_kill.clone();
                let result = match self.lanes[0].as_ref() {
                    Some(lane) => {
                        let mut lane = lane.lock().unwrap_or_else(|e| e.into_inner());
                        let root = lane.recorded_root();
                        d.refresh_exports(
                            &mut |krate| lane.recorded(krate).map(|r| r.out_dir),
                            root,
                            &wasm_path,
                            &kill,
                        )
                    }
                    None => Ok(false),
                };
                match result {
                    Ok(r) => relinked = r,
                    Err(e) => self.log(Level::Debug, "client", format!("exports: {e}")),
                }
                for note in std::mem::take(&mut d.notes) {
                    self.log(Level::Warn, "client", note);
                }
            }
            self.dynamic = Some(d);
        }
        // `fresh` isn't enough: another cargo may have built the wasm just before this run
        if !relinked && bundle_current {
            self.log(Level::Debug, "client", "wasm unchanged, skipping wasm-bindgen");
            if let Some(mut d) = self.dynamic.take() {
                if !out.join("dyn").join("manifest.json").is_file() {
                    let _ = d.reset(&self.project.dist);
                }
                dynamic::patch_glue(&out);
                self.needs_remember = true;
                self.dynamic = Some(d);
            }
            return ClientStage::Done(true, run.duration, None);
        }
        if self.bindgen.is_none() {
            let log = |m: &str| {
                self.sink.log(Level::Info, "wasm-bindgen", m);
            };
            match wasm_bindgen::tool(&self.project.root, &log) {
                Ok(tool) => self.bindgen = Some(tool),
                Err(msg) => {
                    errors.push(msg.clone());
                    self.log(Level::Error, "wasm-bindgen", msg);
                    counts.0 += 1;
                    return ClientStage::Done(false, run.duration, None);
                }
            }
        }
        if let Err(e) = std::fs::create_dir_all(&out) {
            let msg = format!("cannot create {}: {e}", out.display());
            errors.push(msg.clone());
            self.log(Level::Error, "wasm-bindgen", msg);
            counts.0 += 1;
            return ClientStage::Done(false, run.duration, None);
        }
        ClientStage::NeedsBindgen {
            run_dur: run.duration,
            wasm_path,
            out,
            tool: self.bindgen.as_ref().expect("just set").clone(),
            demangle: !self.split_wasm(),
            // YAWN_WASM_NAMES=1 keeps the name section
            remove_names: !self.split_wasm() && std::env::var_os("YAWN_WASM_NAMES").is_none(),
            keep_linker_exports: self.dynamic.is_some(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_client_bindgen(
        &mut self,
        run_dur: Duration,
        bg_dur: Duration,
        result: Result<(), String>,
        wasm_path: &Path,
        out: &Path,
        errors: &mut Vec<String>,
        counts: &mut (u32, u32),
    ) -> (bool, Duration, Option<Duration>) {
        match result {
            Ok(()) => {
                if let Some(mut d) = self.dynamic.take() {
                    if !dynamic::patch_glue(out) {
                        self.log(
                            Level::Info,
                            "client",
                            "route hot-swap off: the wasm-bindgen glue has an unknown shape",
                        );
                    } else {
                        if let Err(e) = d.reset(&self.project.dist) {
                            self.log(Level::Warn, "client", format!("dynamic modules: {e}"));
                        }
                        self.needs_remember = true;
                        self.dynamic = Some(d);
                    }
                }
                if self.split_wasm() {
                    let log = |m: &str| {
                        self.sink.log(Level::Info, "split", m);
                    };
                    crate::split::apply(out, wasm_path, &log, true);
                }
                (true, run_dur, Some(bg_dur))
            }
            Err(msg) => {
                errors.push(msg.clone());
                self.log(Level::Error, "wasm-bindgen", msg);
                counts.0 += 1;
                (false, run_dur, Some(bg_dur))
            }
        }
    }

    /// Whether the client module is cut into a main module and route modules, as `yawn build` does
    fn split_wasm(&self) -> bool {
        std::env::var_os("YAWN_DEV_SPLIT").is_some_and(|v| v != "0")
    }

    fn finish_server(
        &mut self,
        run: std::io::Result<cargo::CargoRun>,
        exe: Option<(PathBuf, bool)>,
        errors: &mut Vec<String>,
        counts: &mut (u32, u32),
    ) -> (bool, Duration) {
        let package = self.project.package.clone();
        let run = match run {
            Ok(r) => r,
            Err(e) => {
                errors.push(e.to_string());
                self.log(Level::Error, "server", e.to_string());
                return (false, Duration::ZERO);
            }
        };
        if self.superseded() {
            return (false, run.duration);
        }
        if !run.ok || self.stopping() {
            if !run.ok && run.errors == 0 {
                if let Some(d) = self.dynamic.as_mut()
                    && d.exports_reused
                {
                    d.reset_exports();
                    self.retry_exports = true;
                    self.log(
                        Level::Debug,
                        "server",
                        "cached export list failed to link; resetting exports and retrying",
                    );
                    return (false, run.duration);
                }
                for l in run.other.iter().filter(|l| !l.starts_with("warning")).take(6) {
                    errors.push(l.clone());
                    self.log(Level::Error, "server", l);
                    counts.0 += 1;
                }
            }
            return (false, run.duration);
        }
        match exe {
            Some((e, exe_fresh)) => {
                if let Some(mut d) = self.dynamic.take() {
                    if exe_fresh && d.exports_reused {
                        d.set_app_exe(&e);
                        self.log(
                            Level::Debug,
                            "server",
                            "exports unchanged (cached), skipping scan",
                        );
                        self.needs_prewarm = true;
                    } else if let Some(lane) = self.lanes[1].as_ref() {
                        let mut lane = lane.lock().unwrap_or_else(|x| x.into_inner());
                        let bin = e
                            .file_stem()
                            .and_then(|n| n.to_str())
                            .and_then(|n| lane.recorded_bin(&n.replace('-', "_")));
                        let kill = self.build_kill.clone();
                        let r = d.refresh_server_exports(
                            &mut |krate| lane.recorded(krate).map(|r| r.out_dir),
                            bin,
                            &e,
                            &kill,
                        );
                        match r {
                            Ok(relinked) => self.log(
                                Level::Debug,
                                "server",
                                format!("exports: relinked={relinked}"),
                            ),
                            Err(err) => self.log(Level::Debug, "server", format!("exports: {err}")),
                        }
                        self.needs_prewarm = true;
                    }
                    self.dynamic = Some(d);
                }
                self.server_exe = Some(e);
                (true, run.duration)
            }
            None => {
                let msg = format!(
                    "cargo built no binary named `{package}` (the server is src/main.rs, or generated from src/main.rsx)"
                );
                errors.push(msg.clone());
                self.log(Level::Error, "server", msg);
                counts.0 += 1;
                (false, run.duration)
            }
        }
    }

    fn start_server(&mut self) -> bool {
        let Some(exe) = self.server_exe.clone() else {
            self.log(Level::Error, "server", "no server binary built yet");
            self.sink.info("server", "not built");
            return false;
        };
        // the app's server takes over the port; the progress page reloads itself onto it
        if let Some(l) = self.loading.take() {
            l.stop();
        }
        self.r#gen += 1;
        let r#gen = self.r#gen;
        let mut cmd = Command::new(&exe);
        cmd.current_dir(&self.project.root)
            .env("YAWN_DEV", "1")
            .env("YAWN_DIST", &self.project.dist)
            .env("YAWN_DEV_DIR", &self.project.dev_dir)
            .env("YAWN_REV", self.rev.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(p) = self.port {
            cmd.env("YAWN_PORT", p.to_string());
        }
        if std::env::var_os("RUST_BACKTRACE").is_none() {
            cmd.env("RUST_BACKTRACE", "1");
        }
        cargo::own_group(&mut cmd);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.log(Level::Error, "server", format!("cannot start {}: {e}", exe.display()));
                self.sink.info("server", "failed to start");
                return false;
            }
        };
        self.server_kill.set(child.id());
        self.sink.info("server", "starting");
        let stdin = child.stdin.take();
        let (out, err) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
        for (stream, is_err) in
            [(Box::new(out) as Box<dyn std::io::Read + Send>, false), (Box::new(err), true)]
        {
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    if tx.send(Cmd::Server { r#gen, line, err: is_err }).is_err() {
                        break;
                    }
                }
            });
        }
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let (done2, tx) = (done.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let status = child.wait().map(|s| s.to_string()).unwrap_or_else(|e| e.to_string());
            *done2.0.lock().unwrap() = true;
            done2.1.notify_all();
            let _ = tx.send(Cmd::ServerExit { r#gen, status });
        });
        self.server = Some(ServerProc { stdin: std::cell::RefCell::new(stdin), done });
        true
    }

    fn stop_server(&mut self) {
        let Some(sp) = self.server.take() else { return };
        self.r#gen += 1; // its exit message is no longer interesting
        drop(sp.stdin.borrow_mut().take());
        let wait = |d: Duration| {
            let g = sp.done.0.lock().unwrap();
            *sp.done.1.wait_timeout_while(g, d, |done| !*done).unwrap().0
        };
        if !wait(Duration::from_millis(1500)) {
            self.server_kill.kill();
            wait(Duration::from_secs(1));
        }
        self.server_kill.clear();
    }

    fn send_control(&self, line: &str) {
        if let Some(sp) = &self.server
            && let Some(stdin) = sp.stdin.borrow_mut().as_mut()
        {
            let _ = writeln!(stdin, "{line}").and_then(|_| stdin.flush());
        }
    }

    fn progress(&self, done: u32, total: u32, label: &str, force: bool) {
        let id = self.build_id;
        if let Some(l) = &self.loading {
            l.set(|s| {
                s.done = done;
                s.total = total;
                s.label = label.to_string();
                s.error = None;
            });
        }
        self.sink.build(|at| BuildEvent::Progress {
            at,
            id,
            done,
            total,
            label: label.to_string(),
        });
        let now = Instant::now();
        let due = self
            .last_progress
            .get()
            .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(80));
        if due || force {
            self.last_progress.set(Some(now));
            self.send_control(&format!(
                "progress {} {done} {total} {}",
                self.rev,
                yawn::protocol::escape_line(label)
            ));
        }
    }

    fn server_line(&mut self, line: &str, err: bool) {
        if let Some(rest) = line.strip_prefix("@yawn ") {
            let (kind, arg) = rest.split_once(' ').unwrap_or((rest, ""));
            match kind {
                "ready" => {
                    self.sink.info("server", arg);
                    self.log(Level::Info, "server", format!("listening on {arg}"));
                    if let Some(e) = self.last_error.clone() {
                        let rev = self.rev;
                        self.send_control(&format!(
                            "error {rev} {}",
                            yawn::protocol::escape_line(&e)
                        ));
                    }
                }
                "loaded" => {
                    let mut it = arg.split_whitespace();
                    let rev: Option<u64> = it.next().and_then(|r| r.parse().ok());
                    let kind = it.next().unwrap_or("reload");
                    let detail = it.collect::<Vec<_>>().join(" ");
                    if kind == "css" && self.literal_patch {
                        return;
                    }
                    if let Some(t) = rev.and_then(|r| self.saves.remove(&r)) {
                        let ms = t.elapsed();
                        let what = match kind {
                            "css" => "styles updated",
                            "patch" => "view updated",
                            "client" => "client replaced",
                            "module" => "modules swapped",
                            _ => "page reloaded",
                        };
                        self.log(
                            Level::Info,
                            "browser",
                            if detail.is_empty() {
                                format!("{what} {} after save", fmt_duration(ms))
                            } else {
                                format!("{what} {} after save ({detail})", fmt_duration(ms))
                            },
                        );
                        self.sink.info("refresh", fmt_duration(ms));
                    }
                }
                "req" => {
                    let mut it = arg.splitn(4, ' ');
                    let status: u16 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    let level = if status >= 500 {
                        Level::Error
                    } else if status >= 400 {
                        Level::Warn
                    } else {
                        Level::Debug
                    };
                    let (ms, method, path) =
                        (it.next().unwrap_or(""), it.next().unwrap_or(""), it.next().unwrap_or(""));
                    self.log(level, "server", format!("{method} {path} {status} {ms}"));
                }
                _ => self.log(Level::Debug, "server", line),
            }
            return;
        }
        let level = if line.contains("panicked")
            || line.starts_with("error")
            || line.starts_with("Error")
        {
            Level::Error
        } else if err {
            Level::Warn
        } else {
            Level::Info
        };
        self.log(level, "server", line);
    }
}

fn cargo_is_nightly() -> bool {
    static NIGHTLY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NIGHTLY.get_or_init(|| {
        std::process::Command::new("cargo")
            .arg("--version")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .is_some_and(|v| v.contains("nightly"))
    })
}

fn remove_truncated_rlibs(target: &Path) -> usize {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let path = e.path();
            let Ok(ty) = e.file_type() else { continue };
            if ty.is_dir() {
                walk(&path, out);
            } else if ty.is_file()
                && path.extension().is_some_and(|x| x == "rlib")
                && e.metadata().is_ok_and(|m| m.len() == 0)
            {
                out.push(path);
            }
        }
    }
    let mut found = Vec::new();
    walk(target, &mut found);
    for f in &found {
        let _ = std::fs::remove_file(f);
        let Some(stem) = f.file_stem().and_then(|s| s.to_str()) else { continue };
        let Some(hash) = stem.rsplit('-').next() else { continue };
        let mut profile = f.parent();
        while let Some(p) = profile {
            let fp = p.join(".fingerprint");
            if fp.is_dir() {
                if let Ok(entries) = std::fs::read_dir(&fp) {
                    for e in entries.flatten() {
                        if e.file_name().to_string_lossy().ends_with(&format!("-{hash}")) {
                            let _ = std::fs::remove_dir_all(e.path());
                        }
                    }
                }
                break;
            }
            profile = p.parent();
        }
    }
    found.len()
}
