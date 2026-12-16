use std::collections::BTreeSet;
use std::path::Path;

const CODES: &[&str] = &[
    "E0599", "E0277", "E0308", "E0609", "E0610", "E0614", "E0615", "E0616", "E0282", "E0283",
    "E0369", "E0432", "E0433", "E0412", "E0425", "E0423", "E0574", "E0107", "E0061", "E0560",
    "E0026", "E0027", "E0004", "E0023", "E0603", "E0624",
];

pub fn failing(json: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for line in json.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if v.get("reason").and_then(|r| r.as_str()) != Some("compiler-message") {
            continue;
        }
        let Some(m) = v.get("message") else { continue };
        if m.get("level").and_then(|l| l.as_str()) != Some("error") {
            continue;
        }
        let code = m.get("code").and_then(|c| c.get("code")).and_then(|c| c.as_str()).unwrap_or("");
        if !CODES.contains(&code) {
            continue;
        }
        let Some(spans) = m.get("spans").and_then(|s| s.as_array()) else { continue };
        for s in spans {
            if s.get("is_primary").and_then(|p| p.as_bool()) != Some(true) {
                continue;
            }
            let mut at = s;
            while let Some(next) = at.get("expansion").and_then(|e| e.get("span")) {
                at = next;
            }
            if let (Some(f), Some(l)) = (
                at.get("file_name").and_then(|f| f.as_str()),
                at.get("line_start").and_then(|l| l.as_u64()),
            ) {
                out.push((f.to_string(), l as usize));
            }
        }
    }
    out
}

pub fn plain(name: &str) -> String {
    name.replace("__yawn_body_", "")
}

pub const CACHE: &str = ".yawn/taint-cache.json";

pub fn load(root: &Path) -> BTreeSet<String> {
    load_key(root, "force")
}

pub fn load_client(root: &Path) -> BTreeSet<String> {
    load_key(root, "client_force")
}

fn load_key(root: &Path, key: &str) -> BTreeSet<String> {
    std::fs::read_to_string(root.join(CACHE))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| {
            v.get(key)?.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(plain)).collect())
        })
        .unwrap_or_default()
}

pub fn save(
    root: &Path,
    force: &BTreeSet<String>,
    client_force: &BTreeSet<String>,
) -> std::io::Result<()> {
    let v = serde_json::json!({ "force": force, "client_force": client_force });
    std::fs::create_dir_all(root.join(".yawn"))?;
    std::fs::write(root.join(CACHE), serde_json::to_string_pretty(&v).unwrap_or_default())
}
