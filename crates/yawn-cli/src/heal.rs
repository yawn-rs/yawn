use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const WASM_TARGET: &str = "wasm32-unknown-unknown";

fn resolve(root: &Path, file: &str) -> Option<PathBuf> {
    [root.join(".yawn").join(file), root.join(file), PathBuf::from(file)]
        .into_iter()
        .find(|p| p.is_file())
}

fn package_name(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join("Cargo.toml")).ok()?;
    let package = text.split("[package]").nth(1)?;
    let line = package
        .lines()
        .take_while(|l| !l.trim_start().starts_with('['))
        .find(|l| l.trim_start().starts_with("name"))?;
    let (_, value) = line.split_once('=')?;
    Some(value.trim().trim_matches('"').to_string())
}

fn check(root: &Path, extra: &[&str], target_dir: &str) -> String {
    let manifest = root.join(yawn_rsx::manifest::MANIFEST);
    let mut args: Vec<String> = ["check", "--message-format=json", "--manifest-path"]
        .iter()
        .map(|a| a.to_string())
        .collect();
    args.push(yawn_rsx::manifest::MANIFEST.into());
    args.extend(["--target-dir".into(), target_dir.into()]);
    args.extend(extra.iter().map(|a| a.to_string()));
    if std::fs::read_to_string(&manifest).is_ok_and(|m| m.contains("yawn-link-trap")) {
        args.extend(["--features".into(), "yawn-link-trap".into()]);
    }
    let Ok(out) = Command::new("cargo")
        .args(&args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return String::new();
    };
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn locations(root: &Path, json: &str) -> BTreeSet<(std::path::PathBuf, usize)> {
    yawn_taint::heal::failing(json)
        .into_iter()
        .filter_map(|(file, line)| Some((resolve(root, &file)?, line)))
        .collect()
}

fn mark(
    root: &Path,
    found: &BTreeSet<(std::path::PathBuf, usize)>,
    skip: &BTreeSet<(std::path::PathBuf, usize)>,
    into: &mut BTreeSet<String>,
) {
    for (path, line) in found.difference(skip) {
        let inside = path.starts_with(root.join("src")) || path.starts_with(root.join(".yawn/rsx"));
        if !inside {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path) else { continue };
        if let Some(name) = yawn_taint::rewrite::enclosing_fn(&text, *line) {
            into.insert(yawn_taint::heal::plain(&name));
        }
    }
}

pub fn attempt(root: &Path) -> bool {
    if !root.join(yawn_rsx::manifest::MANIFEST).is_file() {
        return false;
    }
    let mut force = yawn_taint::heal::load(root);
    let mut client = yawn_taint::heal::load_client(root);
    let before = (force.len(), client.len());
    let wasm = locations(
        root,
        &check(root, &["--lib", "--target", WASM_TARGET], "target/yawn/cargo/heal"),
    );
    let native = package_name(root)
        .map(|name| {
            locations(root, &check(root, &["--bin", &name], "target/yawn/cargo/heal-native"))
        })
        .unwrap_or_default();
    let genuine: BTreeSet<_> = wasm.intersection(&native).cloned().collect();
    mark(root, &wasm, &genuine, &mut force);
    mark(root, &native, &genuine, &mut client);
    if (force.len(), client.len()) == before {
        return false;
    }
    yawn_taint::heal::save(root, &force, &client).is_ok()
}

fn trapped(report: &str) -> Vec<String> {
    let steps: Vec<&str> =
        report.lines().map(|l| l.trim().trim_start_matches("->").trim()).collect();
    steps.windows(2).filter(|w| w[1] == "yawn::taint::trap").map(|w| w[0].to_string()).collect()
}

fn names(symbol: &str, name: &str) -> bool {
    match name.rsplit_once("::") {
        Some((owner, f)) => symbol.ends_with(&format!("::{f}")) && symbol.contains(owner),
        None => symbol == name || symbol.ends_with(&format!("::{name}")),
    }
}

pub fn unmark_client(root: &Path, report: &str, done: &mut bool) -> bool {
    if *done {
        return false;
    }
    let hits = trapped(report);
    let client = yawn_taint::heal::load_client(root);
    let kept: BTreeSet<String> =
        client.iter().filter(|n| !hits.iter().any(|h| names(h, n))).cloned().collect();
    if kept.len() == client.len() {
        return false;
    }
    *done = true;
    let force = yawn_taint::heal::load(root);
    yawn_taint::heal::save(root, &force, &kept).is_ok()
}

pub fn unmark(root: &Path, report: &str, done: &mut bool) -> bool {
    if *done {
        return false;
    }
    let hits = trapped(report);
    let force = yawn_taint::heal::load(root);
    if !hits.iter().any(|h| force.iter().any(|n| names(h, n))) {
        return false;
    }
    *done = true;
    let client = yawn_taint::heal::load_client(root);
    yawn_taint::heal::save(root, &BTreeSet::new(), &client).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_body_names_are_the_plain_function() {
        assert_eq!(yawn_taint::heal::plain("__yawn_body_blocks"), "blocks");
        assert_eq!(yawn_taint::heal::plain("Owner::__yawn_body_f"), "Owner::f");
        assert_eq!(yawn_taint::heal::plain("render"), "render");
    }

    #[test]
    fn finds_trapped_functions() {
        let report = "server-only code is reachable from the browser build\n  __yawn_start_1\n    -> yawn_router::routes::route_entry::<yawn_app::routes::admin::settings::Settings>\n    -> yawn_app::settings::template_editor::reset_many\n    -> yawn::taint::trap\nmove that call into a `server fn`";
        let hits = trapped(report);
        assert_eq!(hits, vec!["yawn_app::settings::template_editor::reset_many".to_string()]);
        assert!(names(&hits[0], "reset_many"));
        assert!(!names(&hits[0], "many"));
        assert!(!names(&hits[0], "set_override"));
        assert!(names(
            "<yawn_app::settings::Settings as yawn::Component>::render",
            "Settings::render"
        ));
        assert!(!names(
            "<yawn_app::settings::Settings as yawn::Component>::render",
            "Tools::render"
        ));
    }
}
