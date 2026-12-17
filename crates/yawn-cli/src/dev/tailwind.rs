use super::fetch;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use yawn::config::{TAILWIND_FILE, TailwindSection};

/// The Tailwind release `yawn dev` downloads
pub const VERSION: &str = "4.3.5";

const DEFAULT_INPUT: &str = "@import \"tailwindcss\" source(none);\n@source \"../src\";\n";

pub struct Tailwind {
    minify: bool,
    bin: PathBuf,
    input: PathBuf,
    output: PathBuf,
    root: PathBuf,
    watching: bool,
    watch: Mutex<Option<Arc<Watch>>>,
    seen: Mutex<Option<u64>>,
    spawned_once: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct WatchState {
    done: u64,
    consumed: u64,
    started: bool,
    last_done: Option<Instant>,
    errors: Vec<String>,
    exited: bool,
}

const IDLE: Duration = Duration::from_secs(90);

struct Watch {
    state: Arc<(Mutex<WatchState>, Condvar)>,
    child: Arc<Mutex<Child>>,
    last_used: Arc<Mutex<Instant>>,
    stopped: Arc<std::sync::atomic::AtomicBool>,
    _stdin: ChildStdin,
}

fn stop_child(child: &Mutex<Child>) {
    if let Ok(mut c) = child.lock() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        stop_child(&self.child);
    }
}

fn content_hash(path: &Path) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let bytes = std::fs::read(path).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    Some(h.finish())
}

impl Watch {
    fn spawn(bin: &Path, input: &Path, output: &Path, root: &Path) -> Option<Watch> {
        let mut child = Command::new(bin)
            .current_dir(root)
            .arg("-i")
            .arg(input)
            .arg("-o")
            .arg(output)
            .arg("--watch")
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        let state: Arc<(Mutex<WatchState>, Condvar)> = Default::default();
        let readers: Vec<Box<dyn std::io::Read + Send>> =
            vec![Box::new(child.stdout.take()?), Box::new(child.stderr.take()?)];
        let live = Arc::new(std::sync::atomic::AtomicUsize::new(readers.len()));
        for r in readers {
            let (state, live) = (state.clone(), live.clone());
            std::thread::spawn(move || {
                for line in std::io::BufReader::new(r).lines().map_while(Result::ok) {
                    let (lock, cv) = &*state;
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    let text = super::cargo::strip_ansi(&line);
                    let text = text.trim();
                    if text.starts_with("Done in") {
                        st.done += 1;
                        if !st.started {
                            st.started = true;
                            st.consumed = st.done;
                        }
                        st.last_done = Some(Instant::now());
                        st.errors.clear();
                    } else if !text.is_empty() && !text.starts_with('≈') && st.errors.len() < 40 {
                        st.errors.push(text.to_string());
                    }
                    cv.notify_all();
                }
                if live.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                    let (lock, cv) = &*state;
                    lock.lock().unwrap_or_else(|e| e.into_inner()).exited = true;
                    cv.notify_all();
                }
            });
        }
        let child = Arc::new(Mutex::new(child));
        let last_used = Arc::new(Mutex::new(Instant::now()));
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let (child, last_used, stopped, state) =
                (child.clone(), last_used.clone(), stopped.clone(), state.clone());
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(5));
                    if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    let idle = last_used.lock().map(|t| t.elapsed()).unwrap_or_default();
                    if idle >= IDLE {
                        stop_child(&child);
                        let (lock, cv) = &*state;
                        lock.lock().unwrap_or_else(|e| e.into_inner()).exited = true;
                        cv.notify_all();
                        return;
                    }
                }
            });
        }
        Some(Watch { state, child, last_used, stopped, _stdin: stdin })
    }

    fn started(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + timeout;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !st.started && !st.exited {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            st = cv.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        st.started
    }

    fn settle(&self, first_wait: Duration, quiet: Duration) -> Result<bool, String> {
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + first_wait;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.exited {
                return Err("tailwindcss exited".to_string());
            }
            let wait = if st.done > st.consumed {
                let since = st.last_done.map_or(quiet, |t| t.elapsed());
                if since >= quiet {
                    st.consumed = st.done;
                    return Ok(true);
                }
                quiet - since
            } else {
                if !st.errors.is_empty() {
                    let text = st.errors.join("\n");
                    st.errors.clear();
                    return Err(text);
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(false);
                }
                left
            };
            st = cv.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

/// What a successful run did
pub struct Built {
    pub duration: Duration,
    /// Whether the output differs from the previous one
    pub changed: bool,
}

/// Release asset for a platform, e.g. `tailwindcss-linux-x64`
pub fn asset_name(os: &str, arch: &str) -> Option<String> {
    let arch = match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return None,
    };
    match os {
        "linux" => Some(format!("tailwindcss-linux-{arch}")),
        "macos" => Some(format!("tailwindcss-macos-{arch}")),
        "windows" if arch == "x64" => Some("tailwindcss-windows-x64.exe".to_string()),
        _ => None,
    }
}

/// Hash listed for `asset` in a `sha256sums.txt` (`<hex>  ./<name>` per line)
pub fn checksum_for(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (hash, name) = l.split_once(char::is_whitespace)?;
        (name.trim().trim_start_matches("./").trim_start_matches('*') == asset)
            .then(|| hash.to_ascii_lowercase())
    })
}

fn download(log: &dyn Fn(&str)) -> Result<PathBuf, String> {
    let asset = asset_name(std::env::consts::OS, std::env::consts::ARCH).ok_or_else(|| {
        format!(
            "no Tailwind standalone build for {}/{}; set `[tailwind] binary` in Yawn.toml",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let dir = fetch::cache_dir("tailwind", VERSION)
        .ok_or("cannot find a cache directory (set HOME or XDG_CACHE_HOME)")?;
    let exe = dir.join(if cfg!(windows) { "tailwindcss.exe" } else { "tailwindcss" });
    if exe.is_file() {
        return Ok(exe);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let base = format!("https://github.com/tailwindlabs/tailwindcss/releases/download/v{VERSION}");
    log(&format!(
        "downloading tailwindcss v{VERSION} ({asset}) from github.com/tailwindlabs/tailwindcss, once"
    ));
    let curl =
        |url: &str, to: Option<&Path>| fetch::curl(url, to, "set `[tailwind] binary` in Yawn.toml");
    let sums = curl(&format!("{base}/sha256sums.txt"), None)?;
    let want = checksum_for(&sums, &asset)
        .ok_or_else(|| format!("sha256sums.txt of v{VERSION} does not list {asset}"))?;
    let part = dir.join(format!("{asset}.part"));
    curl(&format!("{base}/{asset}"), Some(&part))?;
    let got = fetch::sha256(&part)?;
    if got != want {
        let _ = std::fs::remove_file(&part);
        return Err(format!(
            "checksum mismatch for {asset}: expected {want}, got {got}; the download was discarded"
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    std::fs::rename(&part, &exe).map_err(|e| format!("cannot install {}: {e}", exe.display()))?;
    Ok(exe)
}

impl Tailwind {
    /// Resolves the executable and input for a project
    pub fn prepare(
        root: &Path,
        dist: &Path,
        cfg: &TailwindSection,
        log: &dyn Fn(&str),
    ) -> Result<Tailwind, String> {
        let bin = match &cfg.binary {
            Some(b) => {
                let p = root.join(b);
                if !p.is_file() {
                    return Err(format!(
                        "[tailwind] binary = \"{b}\": no such file ({})",
                        p.display()
                    ));
                }
                p
            }
            None => download(log)?,
        };
        let input = match &cfg.input {
            Some(i) => {
                let p = root.join(i);
                if !p.is_file() {
                    return Err(format!(
                        "[tailwind] input = \"{i}\": no such file ({})",
                        p.display()
                    ));
                }
                p
            }
            None => {
                let p = root.join(".yawn").join("tailwind.css");
                std::fs::create_dir_all(p.parent().expect("has parent"))
                    .map_err(|e| e.to_string())?;
                if std::fs::read_to_string(&p).ok().as_deref() != Some(DEFAULT_INPUT) {
                    std::fs::write(&p, DEFAULT_INPUT)
                        .map_err(|e| format!("cannot write {}: {e}", p.display()))?;
                }
                p
            }
        };
        Ok(Tailwind {
            minify: false,
            bin,
            input,
            output: dist.join(TAILWIND_FILE),
            root: root.to_path_buf(),
            watching: false,
            watch: Mutex::new(None),
            seen: Mutex::new(None),
            spawned_once: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Production output: minified
    pub fn minified(mut self) -> Self {
        self.minify = true;
        self
    }

    pub fn watching(mut self) -> Self {
        self.watching = true;
        self
    }

    fn build_watched(&self) -> Option<Result<Built, String>> {
        let t = Instant::now();
        let mut slot = self.watch.lock().unwrap_or_else(|e| e.into_inner());
        let revive = slot.is_none() && self.spawned_once.load(std::sync::atomic::Ordering::SeqCst);
        if slot.is_none() {
            std::fs::create_dir_all(self.output.parent()?).ok()?;
            *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = content_hash(&self.output);
            *slot = Some(Arc::new(Watch::spawn(&self.bin, &self.input, &self.output, &self.root)?));
            self.spawned_once.store(true, std::sync::atomic::Ordering::SeqCst);
            if revive {
                return None;
            }
        }
        let watch = slot.as_ref()?.clone();
        drop(slot);
        *watch.last_used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        if !watch.started(Duration::from_secs(120)) {
            *self.watch.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return None;
        }
        let (wait, quiet) = (Duration::from_millis(300), Duration::from_millis(40));
        match watch.settle(wait, quiet) {
            Err(e) if e == "tailwindcss exited" => {
                *self.watch.lock().unwrap_or_else(|e| e.into_inner()) = None;
                self.build_watched()
            }
            Err(e) => Some(Err(e)),
            Ok(_) => {
                let now = content_hash(&self.output);
                let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
                let changed = *seen != now;
                *seen = now;
                Some(Ok(Built { duration: t.elapsed(), changed }))
            }
        }
    }

    pub fn build(&self) -> Result<Built, String> {
        if self.watching
            && !self.minify
            && let Some(built) = self.build_watched()
        {
            return built;
        }
        let before = std::fs::read(&self.output).ok();
        std::fs::create_dir_all(self.output.parent().expect("has parent"))
            .map_err(|e| e.to_string())?;
        let t = Instant::now();
        let mut cmd = Command::new(&self.bin);
        cmd.current_dir(&self.root)
            .arg("-i")
            .arg(&self.input)
            .arg("-o")
            .arg(&self.output)
            .env("NO_COLOR", "1");
        if self.minify {
            cmd.arg("--minify");
        }
        let out = cmd
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run {}: {e}", self.bin.display()))?;
        if !out.status.success() {
            let text = super::cargo::strip_ansi(&String::from_utf8_lossy(&out.stderr));
            let text = text.trim();
            return Err(if text.is_empty() {
                format!("tailwindcss exited with {}", out.status)
            } else {
                text.to_string()
            });
        }
        Ok(Built { duration: t.elapsed(), changed: std::fs::read(&self.output).ok() != before })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_names() {
        assert_eq!(asset_name("linux", "x86_64").as_deref(), Some("tailwindcss-linux-x64"));
        assert_eq!(asset_name("macos", "aarch64").as_deref(), Some("tailwindcss-macos-arm64"));
        assert_eq!(asset_name("windows", "x86_64").as_deref(), Some("tailwindcss-windows-x64.exe"));
        assert_eq!(asset_name("linux", "riscv64"), None);
        assert_eq!(asset_name("freebsd", "x86_64"), None);
    }

    #[test]
    fn checksum_lines() {
        let sums = "AABB  ./tailwindcss-linux-x64\nccdd  ./tailwindcss-linux-x64-musl\n";
        assert_eq!(checksum_for(sums, "tailwindcss-linux-x64").as_deref(), Some("aabb"));
        assert_eq!(checksum_for(sums, "tailwindcss-linux-x64-musl").as_deref(), Some("ccdd"));
        assert_eq!(checksum_for(sums, "tailwindcss-macos-x64"), None);
    }

    #[test]
    fn missing_custom_binary_is_explained() {
        let cfg = TailwindSection { enabled: true, binary: Some("nope".into()), input: None };
        let err = Tailwind::prepare(
            Path::new("/nonexistent"),
            Path::new("/nonexistent/d"),
            &cfg,
            &|_| {},
        )
        .err()
        .unwrap();
        assert!(err.contains("[tailwind] binary"), "{err}");
    }

    #[test]
    #[ignore]
    fn real_tailwind_download_and_build() {
        let dir = std::env::temp_dir().join(format!("yawn-tw-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/app.rsx"),
            "component App() { <view><p class=\"flex p-4 md:text-xl text-red-500\">\"hi\"</p></view> }",
        )
        .unwrap();
        let cfg = TailwindSection { enabled: true, ..Default::default() };
        let t = Tailwind::prepare(&dir, &dir.join("dist"), &cfg, &|m| eprintln!("{m}")).unwrap();
        assert!(t.build().unwrap().changed);
        let css = std::fs::read_to_string(dir.join("dist").join(TAILWIND_FILE)).unwrap();
        for want in [".flex", ".p-4", ".text-red-500", "md\\:text-xl"] {
            assert!(css.contains(want), "missing {want} in {css}");
        }
        assert!(!t.build().unwrap().changed, "unchanged sources give identical output");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
