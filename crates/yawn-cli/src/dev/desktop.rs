//! `yawn dev --target desktop`: the application in a window of its own. A save builds the program again
//! and opens it in place of the old one; a stylesheet goes into the open window.

use super::cargo::{self, KillGroup, Parsed};
use super::changes::ChangeSet;
use super::project::Project;
use super::{diagnostic_event, rsx, tailwind, watch};
use crate::event::{BuildEvent, Event, Level, Location, LogEvent, fmt_duration};
use crate::pipeline::{EventSink, EventSource};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use yawn_rsx::manifest;

const TARGET_DIR: &str = "target/yawn/cargo/desktop";

pub struct DesktopSource {
    pub project: Project,
}

/// What the window is called
pub(crate) fn title(project: &Project) -> &str {
    project.config.app.title.as_deref().unwrap_or(project.display_name())
}

/// Addresses of the stylesheets, in the order the web page links them
pub(crate) fn styles(project: &Project) -> Vec<String> {
    let mut styles = Vec::new();
    if project.config.tailwind.enabled {
        styles.push(yawn::config::TAILWIND_URL.to_string());
    }
    match &project.config.app.stylesheets {
        Some(own) => styles.extend(own.iter().filter(|s| s.starts_with('/')).cloned()),
        None => styles.push("/assets/style.css".to_string()),
    }
    styles.push("/pkg/rsx.css".to_string());
    styles
}

/// What of `Yawn.toml` a window has no use for
pub(crate) fn unsupported(project: &Project) -> Vec<String> {
    let app = &project.config.app;
    let scripts = app.scripts.iter().map(|script| {
        format!("Yawn.toml: the script {script} is left out, a desktop window has no JavaScript")
    });
    let sheets = app.stylesheets.iter().flatten().filter(|s| !s.starts_with('/')).map(|sheet| {
        format!("Yawn.toml: the stylesheet {sheet} is left out, a desktop window loads the files of the project only")
    });
    scripts.chain(sheets).collect()
}

impl EventSource for DesktopSource {
    fn run(self: Box<Self>, sink: EventSink) {
        let (tx, rx) = mpsc::channel();
        Desktop {
            project: self.project,
            sink,
            tx,
            rx,
            build: Arc::default(),
            window: None,
            opened: 0,
            exe: None,
            tailwind: None,
            build_id: 0,
        }
        .run();
    }
}

enum Cmd {
    Fs(Vec<PathBuf>, Instant),
    Line(String, bool),
    Closed(u64, std::process::ExitStatus),
    /// `r` in the TUI
    Reload,
    Stop,
}

struct Window {
    pid: u32,
    stdin: ChildStdin,
    exited: Receiver<()>,
}

struct Desktop {
    project: Project,
    sink: EventSink,
    tx: Sender<Cmd>,
    rx: Receiver<Cmd>,
    build: Arc<KillGroup>,
    window: Option<Window>,
    /// How many windows were opened, so that the end of an earlier one is told from this one's
    opened: u64,
    exe: Option<PathBuf>,
    tailwind: Option<tailwind::Tailwind>,
    build_id: u32,
}

impl Desktop {
    fn log(&self, level: Level, source: &'static str, message: impl AsRef<str>) {
        self.sink.log(level, source, message);
    }

    fn run(mut self) {
        let _dev = yawn_rsx::project::DevMark::new(&self.project.root);
        let (kill, tx) = (self.build.clone(), self.tx.clone());
        self.sink.shutdown().on_shutdown(move || {
            kill.kill();
            let _ = tx.send(Cmd::Stop);
        });
        let tx = self.tx.clone();
        self.sink.reload().on_reload(move || {
            let _ = tx.send(Cmd::Reload);
        });
        self.log(
            Level::Info,
            "dev",
            format!("project {} at {}", self.project.display_name(), self.project.root.display()),
        );
        self.sink.info("window", "waiting for the build");
        let tx = self.tx.clone();
        let _watcher = watch(&self.project, move |files, at| tx.send(Cmd::Fs(files, at)).is_ok())
            .inspect_err(|e| self.log(Level::Error, "watch", format!("cannot watch files: {e}")));
        self.cycle(&ChangeSet::initial());
        while let Ok(cmd) = self.rx.recv() {
            match cmd {
                Cmd::Fs(files, at) => {
                    let mut changes = ChangeSet::default();
                    self.collect(&mut changes, &files, at);
                    if !changes.files.is_empty() {
                        self.cycle(&changes);
                    }
                }
                Cmd::Line(line, error) => {
                    self.log(if error { Level::Warn } else { Level::Info }, "app", line);
                }
                Cmd::Closed(window, status) if window == self.opened => {
                    self.window = None;
                    if status.success() {
                        self.sink.info("window", "closed");
                        self.log(
                            Level::Info,
                            "window",
                            "closed; it opens again with `r` or the next save",
                        );
                    } else {
                        self.sink.info("window", "crashed");
                        self.log(
                            Level::Error,
                            "window",
                            format!("the application ended with {status}"),
                        );
                    }
                }
                Cmd::Closed(..) => {}
                Cmd::Reload => self.open(),
                Cmd::Stop => break,
            }
        }
        self.close();
    }

    fn collect(&self, changes: &mut ChangeSet, files: &[PathBuf], at: Instant) {
        let libs = self.project.watched_crates();
        for file in files {
            let known = changes.add(
                &self.project.root,
                &self.project.assets,
                &self.project.data,
                &libs,
                file,
                at,
            );
            if known {
                changes.files.insert(file.clone());
            }
        }
    }

    fn cycle(&mut self, changes: &ChangeSet) {
        let code = changes.client || changes.server;
        if changes.restart {
            match Project::open(self.project.root.clone()) {
                Ok(project) => self.project = project,
                Err(e) => return self.log(Level::Error, "dev", e.to_string()),
            }
        }
        if changes.initial {
            for warning in unsupported(&self.project) {
                self.log(Level::Warn, "desktop", warning);
            }
        }
        let sass =
            crate::sass::compile(&self.project.assets, &self.project.dist.join("assets"), false);
        for f in &sass.failures {
            self.log(Level::Error, "sass", format!("{}: {}", f.file, f.message));
        }
        let mut rebuilt = false;
        if code || changes.assets || changes.restart {
            match self.build() {
                Some(new) => rebuilt = new,
                None => return,
            }
        }
        if let Err(e) = self.tailwind() {
            self.log(Level::Error, "tailwind", e);
        }
        if rebuilt || changes.restart || self.window.is_none() {
            self.open();
        } else if let Some(w) = &mut self.window {
            let _ = writeln!(w.stdin, "css").and_then(|()| w.stdin.flush());
        }
    }

    fn tailwind(&mut self) -> Result<(), String> {
        let config = &self.project.config.tailwind;
        if !config.enabled {
            return Ok(());
        }
        if self.tailwind.is_none() {
            let log = |m: &str| {
                self.sink.log(Level::Info, "tailwind", m);
            };
            let ready =
                tailwind::Tailwind::prepare(&self.project.root, &self.project.dist, config, &log)?;
            self.tailwind = Some(ready.watching());
        }
        self.tailwind.as_ref().expect("just set").build().map(|_| ())
    }

    /// `Some(whether there is a new program)`, `None` when it does not build
    fn build(&mut self) -> Option<bool> {
        self.build_id += 1;
        let (id, started, target) = (self.build_id, Instant::now(), "desktop".to_string());
        self.sink.build(|at| BuildEvent::Started { at, id, target: target.clone() });
        let (mut errors, mut warnings) = (0, 0);
        let new = self.compile(id, &mut errors, &mut warnings);
        self.sink.build(|at| BuildEvent::Finished {
            at,
            id,
            target,
            ok: new.is_some(),
            duration: started.elapsed(),
            warnings,
            errors,
        });
        new
    }

    fn compile(&mut self, id: u32, errors: &mut u32, warnings: &mut u32) -> Option<bool> {
        let root = self.project.root.clone();
        let located = |level, l: rsx::Located| {
            let ev = LogEvent::new(self.sink.elapsed(), level, "rsx", &l.message)
                .at_location(Location::new(&l.file, l.line, l.col));
            self.sink.send(Event::Log(ev));
        };
        yawn_rsx::project::DevMark::refresh(&root);
        match rsx::compile(&root) {
            Ok(report) if report.written > 0 || id == 1 => {
                for l in rsx::style_warnings(&root).into_iter().chain(rsx::desktop_warnings(&root))
                {
                    located(Level::Warn, l);
                    *warnings += 1;
                }
            }
            Ok(_) => {}
            Err(found) => {
                *errors += found.len() as u32;
                found.iter().for_each(|d| located(Level::Error, rsx::locate(d)));
                return None;
            }
        }
        let title = title(&self.project);
        let own = yawn_rsx::project::app_packages(&root);
        if let Err(e) = manifest::write_window(&root, title, &own, None) {
            self.log(Level::Error, "desktop", e);
            *errors += 1;
            return None;
        }
        let toml = format!("{}/Cargo.toml", manifest::WINDOW);
        let args = ["build", "--manifest-path", &toml, "--target-dir", TARGET_DIR];
        let program = manifest::window_package(&self.project.package);
        let mut built = None;
        self.build.clear();
        let run = cargo::run(&args, &root, &self.build, |p| match p {
            Parsed::Diagnostic(d) => {
                *(if d.level == Level::Error { &mut *errors } else { &mut *warnings }) += 1;
                let ev = diagnostic_event(&root, self.sink.elapsed(), "desktop", d);
                self.sink.send(Event::Log(ev));
            }
            Parsed::Progress { done, total, running } => {
                let label = running.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
                let (done, total) = (*done, *total);
                self.sink.build(|at| BuildEvent::Progress { at, id, done, total, label });
            }
            Parsed::Compiling(name) => self.log(Level::Debug, "cargo", format!("compiling {name}")),
            Parsed::Artifact(a) if a.name == program => {
                built = a.executable.clone().map(|exe| (exe, a.fresh));
            }
            _ => {}
        });
        self.build.clear();
        match run {
            Ok(run) if run.ok => {
                let (exe, fresh) = built?;
                self.exe = Some(exe);
                Some(!fresh)
            }
            Ok(run) => {
                if *errors == 0 && !self.sink.shutdown().is_triggered() {
                    run.other.iter().for_each(|l| self.log(Level::Error, "cargo", l));
                    *errors += 1;
                }
                None
            }
            Err(e) => {
                self.log(Level::Error, "cargo", e.to_string());
                *errors += 1;
                None
            }
        }
    }

    fn open(&mut self) {
        let Some(exe) = self.exe.clone() else {
            return self.log(Level::Warn, "window", "there is no program yet, the build failed");
        };
        self.close();
        let project = &self.project;
        let styles = styles(project);
        let mut cmd = Command::new(&exe);
        cmd.current_dir(&project.root)
            .env("YAWN_DESKTOP_DIST", &project.dist)
            .env("YAWN_DESKTOP_ASSETS", &project.assets)
            .env("YAWN_DESKTOP_PUBLIC", &project.public)
            .env("YAWN_DESKTOP_STYLES", styles.join("\n"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if std::env::var_os("RUST_BACKTRACE").is_none() {
            cmd.env("RUST_BACKTRACE", "1");
        }
        cargo::own_group(&mut cmd);
        let started = Instant::now();
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                return self.log(
                    Level::Error,
                    "window",
                    format!("cannot start {}: {e}", exe.display()),
                );
            }
        };
        let stdin = child.stdin.take().expect("piped");
        let (out, err) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
        for (stream, error) in
            [(Box::new(out) as Box<dyn std::io::Read + Send>, false), (Box::new(err), true)]
        {
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    if tx.send(Cmd::Line(line, error)).is_err() {
                        break;
                    }
                }
            });
        }
        self.opened += 1;
        let (pid, window, tx) = (child.id(), self.opened, self.tx.clone());
        let (ended, exited) = mpsc::channel();
        std::thread::spawn(move || {
            if let Ok(status) = child.wait() {
                let _ = ended.send(());
                let _ = tx.send(Cmd::Closed(window, status));
            }
        });
        self.window = Some(Window { pid, stdin, exited });
        self.sink.info("window", "open");
        self.log(Level::Info, "window", format!("started in {}", fmt_duration(started.elapsed())));
    }

    /// Closing its input ends the window; one that does not listen is killed
    fn close(&mut self) {
        let Some(Window { pid, stdin, exited }) = self.window.take() else { return };
        self.opened += 1; // its end is no longer news
        drop(stdin);
        if exited.recv_timeout(Duration::from_millis(1500)) == Err(mpsc::RecvTimeoutError::Timeout)
        {
            let group = KillGroup::default();
            group.set(pid);
            group.kill();
        }
    }
}
