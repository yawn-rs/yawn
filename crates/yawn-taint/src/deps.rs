use crate::rewrite::Taint;
use std::collections::BTreeSet;

const SERVER_ONLY: &[&str] = &[
    "sqlx",
    "sqlx-core",
    "sqlx-postgres",
    "sqlx-mysql",
    "sqlx-sqlite",
    "axum",
    "axum-core",
    "axum-extra",
    "tower",
    "tower-http",
    "tower-service",
    "hyper",
    "hyper-util",
    "hyper-rustls",
    "redis",
    "tokio-postgres",
    "postgres",
    "diesel",
    "mongodb",
    "rusqlite",
    "deadpool",
    "deadpool-postgres",
    "deadpool-redis",
    "bb8",
    "bb8-postgres",
    "lettre",
    "openssl",
    "native-tls",
    "serenity",
    "poise",
    "tokio-tungstenite",
    "actix-web",
    "rocket",
    "warp",
    "mio",
    "socket2",
    "tokio-stream",
    "dotenvy",
    "byteorm",
];

const CLIENT_ONLY: &[&str] = &[
    "web-sys",
    "js-sys",
    "wasm-bindgen",
    "wasm-bindgen-futures",
    "gloo",
    "gloo-net",
    "gloo-timers",
    "gloo-utils",
    "gloo-storage",
    "gloo-events",
    "gloo-file",
    "gloo-history",
    "gloo-render",
    "console_error_panic_hook",
    "wasm-logger",
];

pub fn ident(name: &str) -> String {
    name.replace('-', "_")
}

#[derive(Debug, Default, Clone)]
pub struct Settings {
    pub enabled: bool,
    pub crates: BTreeSet<String>,
    pub ignore: BTreeSet<String>,
    pub client_crates: BTreeSet<String>,
    pub server_modules: Vec<String>,
    pub client_modules: Vec<String>,
}

impl Settings {
    pub fn read(yawn_toml: &str) -> Settings {
        let mut s = Settings { enabled: true, ..Default::default() };
        let Ok(t) = yawn_toml.parse::<toml::Table>() else { return s };
        let Some(c) = t.get("taint").and_then(toml::Value::as_table) else { return s };
        if let Some(b) = c.get("enabled").and_then(toml::Value::as_bool) {
            s.enabled = b;
        }
        let list = |k: &str| -> BTreeSet<String> {
            c.get(k)
                .and_then(toml::Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        s.crates = list("crates");
        s.ignore = list("ignore");
        s.client_crates = list("client_crates");
        s.server_modules = list("server_modules").into_iter().collect();
        s.client_modules = list("client_modules").into_iter().collect();
        s
    }
}

#[derive(Debug, Default, Clone)]
pub struct Classified {
    pub tainted: BTreeSet<String>,
    pub packages: BTreeSet<String>,
    pub client_tainted: BTreeSet<String>,
    pub client_packages: BTreeSet<String>,
    pub externs: BTreeSet<String>,
}

fn dep_tables(t: &toml::Table) -> Vec<&toml::Table> {
    let mut out = Vec::new();
    for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(d) = t.get(key).and_then(toml::Value::as_table) {
            out.push(d);
        }
    }
    out
}

pub fn classify(cargo_toml: &str, settings: &Settings) -> Classified {
    let mut c = Classified::default();
    let Ok(t) = cargo_toml.parse::<toml::Table>() else { return c };
    let mut visit = |deps: &toml::Table, gated: bool, client_gated: bool| {
        for (key, v) in deps {
            let package = v
                .as_table()
                .and_then(|d| d.get("package"))
                .and_then(toml::Value::as_str)
                .unwrap_or(key)
                .to_string();
            c.externs.insert(ident(key));
            let known = SERVER_ONLY.contains(&package.as_str())
                || settings.crates.contains(&package)
                || settings.crates.contains(key);
            let ignored = settings.ignore.contains(&package) || settings.ignore.contains(key);
            let client_known = CLIENT_ONLY.contains(&package.as_str())
                || settings.client_crates.contains(&package)
                || settings.client_crates.contains(key);
            if (known || gated) && !ignored {
                c.tainted.insert(ident(key));
                c.packages.insert(key.clone());
            } else if (client_known || client_gated) && !ignored {
                c.client_tainted.insert(ident(key));
                c.client_packages.insert(key.clone());
            }
        }
    };
    for d in dep_tables(&t) {
        visit(d, false, false);
    }
    if let Some(targets) = t.get("target").and_then(toml::Value::as_table) {
        for (cfg, v) in targets {
            let Some(tt) = v.as_table() else { continue };
            let gated = cfg.contains("not(target_arch = \"wasm32\")")
                || cfg.contains("not(target_family = \"wasm\")");
            let client_gated = !gated
                && (cfg.replace(' ', "") == "cfg(target_arch=\"wasm32\")"
                    || cfg.replace(' ', "") == "cfg(target_family=\"wasm\")");
            for d in dep_tables(tt) {
                visit(d, gated, client_gated);
            }
        }
    }
    c
}

fn module_paths(configured: &[String], default: &[&str]) -> Vec<Vec<String>> {
    let list: Vec<String> = if configured.is_empty() {
        default.iter().map(|m| m.to_string()).collect()
    } else {
        configured.to_vec()
    };
    list.iter().map(|m| m.split("::").map(str::to_string).collect()).collect()
}

pub fn taint_for(cargo_toml: &str, yawn_toml: &str) -> Option<Taint> {
    let settings = Settings::read(yawn_toml);
    if !settings.enabled {
        return None;
    }
    let c = classify(cargo_toml, &settings);
    let client = Taint {
        crates: c.client_tainted.clone(),
        externs: c.externs.clone(),
        modules: module_paths(&settings.client_modules, &["yawn::dom", "yawn::web"]),
        client_side: true,
        ..Default::default()
    };
    Some(Taint {
        crates: c.tainted,
        externs: c.externs,
        modules: module_paths(&settings.server_modules, &["crate::server"]),
        client: Some(Box::new(client)),
        ..Default::default()
    })
}

pub fn move_to_server_target(table: &mut toml::Table, packages: &BTreeSet<String>) {
    move_to_target(table, packages, "cfg(not(target_arch = \"wasm32\"))");
}

pub fn move_to_client_target(table: &mut toml::Table, packages: &BTreeSet<String>) {
    move_to_target(table, packages, "cfg(target_arch = \"wasm32\")");
}

fn move_to_target(table: &mut toml::Table, packages: &BTreeSet<String>, cfg_key: &str) {
    let mut moved = toml::Table::new();
    if let Some(deps) = table.get_mut("dependencies").and_then(toml::Value::as_table_mut) {
        for name in packages {
            if let Some(v) = deps.remove(name) {
                moved.insert(name.clone(), v);
            }
        }
    }
    if moved.is_empty() {
        return;
    }
    let target = table
        .entry("target")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut();
    let Some(target) = target else { return };
    let cfg = target.entry(cfg_key).or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let Some(cfg) = cfg.as_table_mut() else { return };
    let deps = cfg.entry("dependencies").or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if let Some(deps) = deps.as_table_mut() {
        for (k, v) in moved {
            deps.insert(k, v);
        }
    }
}
