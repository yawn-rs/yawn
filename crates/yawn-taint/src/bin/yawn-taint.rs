use std::collections::BTreeSet;
use std::process::ExitCode;
use yawn_taint::rewrite::{Taint, transform};
use yawn_taint::scan::scan;

fn set(v: Option<String>) -> BTreeSet<String> {
    v.map(|s| s.split(',').filter(|x| !x.is_empty()).map(str::to_string).collect())
        .unwrap_or_default()
}

fn modules(v: Option<String>, default: &str) -> Vec<Vec<String>> {
    let text = v.unwrap_or_else(|| default.to_string());
    text.split(',')
        .filter(|m| !m.is_empty())
        .map(|m| m.split("::").map(str::to_string).collect())
        .collect()
}

fn syn_ok(text: &str) -> Option<()> {
    yawn_taint::rewrite::parses(text).then_some(())
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(cmd) = args.next() else {
        eprintln!(
            "usage: yawn-taint transform <file> [--crates a,b] [--externs c,d] [--names x,y] [--force f,g] | scan <wasm>"
        );
        return ExitCode::from(2);
    };
    let rest: Vec<String> = args.collect();
    match cmd.as_str() {
        "transform" => {
            let file = rest.first().cloned().unwrap_or_default();
            let flag = |name: &str| {
                rest.iter().position(|a| a == name).and_then(|i| rest.get(i + 1).cloned())
            };
            let externs = set(flag("--externs"));
            let client = Taint {
                crates: set(flag("--client-crates")),
                externs: externs.clone(),
                force: set(flag("--client-force")),
                modules: modules(flag("--client-modules"), ""),
                client_side: true,
                ..Default::default()
            };
            let has_client = !client.crates.is_empty() || !client.modules.is_empty();
            let taint = Taint {
                crates: set(flag("--crates")),
                externs,
                names: set(flag("--names")),
                force: set(flag("--force")),
                modules: modules(flag("--modules"), "crate::server"),
                client: has_client.then(|| Box::new(client)),
                client_side: false,
            };
            let text = std::fs::read_to_string(&file).expect("read");
            match transform(&text, &taint) {
                Some(out) => {
                    print!("{}", out.text);
                    ExitCode::SUCCESS
                }
                None => {
                    eprintln!("{file}: does not parse");
                    ExitCode::from(3)
                }
            }
        }
        "stress" => {
            let dir = rest.first().cloned().unwrap_or_default();
            let crates = set(rest
                .iter()
                .position(|a| a == "--crates")
                .and_then(|i| rest.get(i + 1).cloned()));
            let mut files = Vec::new();
            fn walk(d: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
                let Ok(rd) = std::fs::read_dir(d) else { return };
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        walk(&p, out);
                    } else if p.extension().is_some_and(|x| x == "rs") {
                        out.push(p);
                    }
                }
            }
            walk(std::path::Path::new(&dir), &mut files);
            let taint = Taint {
                crates: crates.clone(),
                externs: crates,
                modules: modules(None, "crate::server"),
                ..Default::default()
            };
            let (mut n, mut changed, mut unparsable, mut bad_parse, mut bad_lines, mut panics) =
                (0, 0, 0, 0, 0, 0);
            let mut stubbed = 0usize;
            for f in files {
                let Ok(text) = std::fs::read_to_string(&f) else { continue };
                if syn_ok(&text).is_none() {
                    unparsable += 1;
                    continue;
                }
                n += 1;
                let t = taint.clone();
                let text2 = text.clone();
                let r = std::panic::catch_unwind(move || transform(&text2, &t));
                match r {
                    Err(_) => {
                        panics += 1;
                        println!("PANIC {}", f.display());
                    }
                    Ok(None) => {}
                    Ok(Some(out)) => {
                        if out.text != text {
                            changed += 1;
                            stubbed += out.stubs.len();
                            if syn_ok(&out.text).is_none() {
                                bad_parse += 1;
                                println!(
                                    "UNPARSABLE-OUTPUT {} {}",
                                    f.display(),
                                    yawn_taint::rewrite::parse_error(&out.text).unwrap_or_default()
                                );
                            } else if out.text.lines().count() != text.lines().count() {
                                bad_lines += 1;
                                println!(
                                    "LINES {} {} -> {}",
                                    f.display(),
                                    text.lines().count(),
                                    out.text.lines().count()
                                );
                            }
                        }
                    }
                }
            }
            println!(
                "files={n} changed={changed} stubbed_items={stubbed} panics={panics} bad_parse={bad_parse} bad_lines={bad_lines} (unparsable inputs skipped: {unparsable})"
            );
            ExitCode::SUCCESS
        }
        "scan-objects" => {
            let graphs: Vec<_> = rest
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let bytes = std::fs::read(p).expect("read");
                    yawn_taint::scan_native::read_object(i as u64, &bytes)
                        .unwrap_or_else(|e| panic!("{p}: {e}"))
                })
                .collect();
            match yawn_taint::scan_native::scan_graphs(&graphs.iter().collect::<Vec<_>>()) {
                Ok(report) if report.traps.is_empty() => ExitCode::SUCCESS,
                Ok(report) => {
                    for hit in &report.traps {
                        println!("browser-only code reachable from main:");
                        for step in &hit.trace {
                            println!("  -> {step}");
                        }
                    }
                    ExitCode::from(1)
                }
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::from(2)
                }
            }
        }
        "scan-native" => {
            let path = rest.first().cloned().unwrap_or_default();
            let all: Vec<Vec<u8>> = rest.iter().map(|p| std::fs::read(p).expect("read")).collect();
            let views: Vec<&[u8]> = all.iter().map(Vec::as_slice).collect();
            match yawn_taint::scan_native::scan_all(&views) {
                Ok(report) if report.traps.is_empty() => ExitCode::SUCCESS,
                Ok(report) => {
                    for hit in &report.traps {
                        println!("browser-only code reachable from main:");
                        for step in &hit.trace {
                            println!("  -> {step}");
                        }
                    }
                    ExitCode::from(1)
                }
                Err(e) => {
                    eprintln!("{path}: {e}");
                    ExitCode::from(2)
                }
            }
        }
        "heal" => {
            let file = rest.first().cloned().unwrap_or_default();
            let json = std::fs::read_to_string(rest.get(1).cloned().unwrap_or_default())
                .unwrap_or_default();
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            let mut keys = BTreeSet::new();
            for (f, line) in yawn_taint::heal::failing(&json) {
                if (f.ends_with("src/lib.rs") || f == file)
                    && let Some(k) = yawn_taint::rewrite::enclosing_fn(&text, line)
                {
                    keys.insert(k);
                }
            }
            println!("{}", keys.into_iter().collect::<Vec<_>>().join(","));
            ExitCode::SUCCESS
        }
        "scan" => {
            let bytes = std::fs::read(rest.first().cloned().unwrap_or_default()).expect("read");
            match scan(&bytes) {
                Ok(r) if r.traps.is_empty() => ExitCode::SUCCESS,
                Ok(r) => {
                    for h in r.traps {
                        println!("server-only code reachable: {}", h.function);
                        println!("  {}", h.trace.join("\n  -> "));
                    }
                    ExitCode::from(1)
                }
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::from(4)
                }
            }
        }
        _ => ExitCode::from(2),
    }
}
