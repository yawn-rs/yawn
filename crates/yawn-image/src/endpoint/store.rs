use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn hash(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Meta {
    pub mime: String,
    pub etag: String,
    pub created: u64,
    pub fresh: u64,
    pub last_used: u64,
    pub len: u64,
    pub source: String,
    pub fingerprint: String,
    pub tags: Vec<String>,
    pub outdated: bool,
}

impl Meta {
    pub fn is_fresh(&self) -> bool {
        !self.outdated && now().saturating_sub(self.created) < self.fresh
    }

    pub fn remaining(&self) -> u64 {
        if self.outdated {
            0
        } else {
            self.fresh.saturating_sub(now().saturating_sub(self.created))
        }
    }
}

#[derive(Default)]
struct Index {
    metas: HashMap<String, Meta>,
    bytes: u64,
}

/// The made images, kept in a directory: a `.bin` file with the image and a `.json` file next to it
/// with what is known of it. The least recently used go first when the directory outgrows `limit`.
pub struct Store {
    dir: PathBuf,
    limit: u64,
    index: Mutex<Index>,
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

impl Store {
    pub fn open(dir: PathBuf, limit: u64) -> Store {
        let _ = fs::create_dir_all(&dir);
        let mut index = Index::default();
        if let Ok(read) = fs::read_dir(&dir) {
            for e in read.flatten() {
                let path = e.path();
                match path.extension().and_then(|x| x.to_str()) {
                    Some("json") => {
                        let key = path
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let meta = fs::read_to_string(&path)
                            .ok()
                            .and_then(|t| serde_json::from_str::<Meta>(&t).ok());
                        match meta {
                            Some(m) if path.with_extension("bin").is_file() => {
                                index.bytes += m.len;
                                index.metas.insert(key, m);
                            }
                            _ => {
                                let _ = fs::remove_file(&path);
                            }
                        }
                    }
                    Some("bin") if !path.with_extension("json").is_file() => {
                        let _ = fs::remove_file(&path);
                    }
                    Some("tmp") => {
                        let _ = fs::remove_file(&path);
                    }
                    _ => {}
                }
            }
        }
        Store { dir, limit, index: Mutex::new(index) }
    }

    fn index(&self) -> std::sync::MutexGuard<'_, Index> {
        self.index.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn bin(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.bin"))
    }

    fn json(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    pub fn meta(&self, key: &str) -> Option<Meta> {
        self.index().metas.get(key).cloned()
    }

    pub async fn get(&self, key: &str) -> Option<(Meta, Vec<u8>)> {
        let meta = self.meta(key)?;
        match tokio::fs::read(self.bin(key)).await {
            Ok(bytes) => Some((meta, bytes)),
            Err(_) => {
                self.remove(key);
                None
            }
        }
    }

    pub fn peek(&self, key: &str) -> Option<Vec<u8>> {
        self.meta(key)?;
        fs::read(self.bin(key)).ok()
    }

    pub fn put(&self, key: &str, mut meta: Meta, bytes: &[u8]) {
        meta.len = bytes.len() as u64;
        if meta.len > self.limit {
            return;
        }
        let Ok(text) = serde_json::to_vec(&meta) else { return };
        if write_atomic(&self.bin(key), bytes).is_err()
            || write_atomic(&self.json(key), &text).is_err()
        {
            return;
        }
        let victims = {
            let mut index = self.index();
            if let Some(old) = index.metas.insert(key.to_string(), meta.clone()) {
                index.bytes -= old.len;
            }
            index.bytes += meta.len;
            let mut victims = Vec::new();
            while index.bytes > self.limit {
                let Some(k) = index
                    .metas
                    .iter()
                    .filter(|(k, _)| k.as_str() != key)
                    .min_by_key(|(_, m)| m.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(m) = index.metas.remove(&k) {
                    index.bytes -= m.len;
                }
                victims.push(k);
            }
            victims
        };
        for k in victims {
            let _ = fs::remove_file(self.bin(&k));
            let _ = fs::remove_file(self.json(&k));
        }
    }

    pub fn update(&self, key: &str, f: impl FnOnce(&mut Meta)) {
        let meta = {
            let mut index = self.index();
            let Some(m) = index.metas.get_mut(key) else { return };
            f(m);
            m.clone()
        };
        if let Ok(text) = serde_json::to_vec(&meta) {
            let _ = write_atomic(&self.json(key), &text);
        }
    }

    /// Notes a use; the file is rewritten only when the last note is old
    pub fn touch(&self, key: &str) {
        let stale = self.meta(key).is_some_and(|m| now().saturating_sub(m.last_used) > 60);
        if stale {
            self.update(key, |m| m.last_used = now());
        } else if let Some(m) = self.index().metas.get_mut(key) {
            m.last_used = now();
        }
    }

    pub fn remove(&self, key: &str) {
        {
            let mut index = self.index();
            if let Some(m) = index.metas.remove(key) {
                index.bytes -= m.len;
            }
        }
        let _ = fs::remove_file(self.bin(key));
        let _ = fs::remove_file(self.json(key));
    }

    /// The images made from sources with `tag` are dropped (`expired`) or are made again at the next
    /// request while the old ones are still sent
    pub fn on_tag(&self, tag: &str, expired: bool) {
        let keys: Vec<String> = self
            .index()
            .metas
            .iter()
            .filter(|(_, m)| m.tags.iter().any(|t| t == tag))
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys {
            if expired {
                self.remove(&k);
            } else {
                self.update(&k, |m| m.outdated = true);
            }
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.index().metas.len()
    }

    #[cfg(test)]
    pub fn bytes(&self) -> u64 {
        self.index().bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(tags: &[&str], last_used: u64) -> Meta {
        Meta {
            mime: "image/webp".into(),
            etag: "\"x\"".into(),
            created: now(),
            fresh: 3600,
            last_used,
            len: 0,
            source: "s".into(),
            fingerprint: "f".into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            outdated: false,
        }
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yawn-image-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn what_is_kept_survives_a_restart() {
        let dir = temp("restart");
        let s = Store::open(dir.clone(), 1000);
        s.put("a", meta(&["t"], 1), &[1; 100]);
        fs::write(dir.join("orphan.bin"), "x").unwrap();
        let again = Store::open(dir.clone(), 1000);
        assert_eq!((again.len(), again.bytes()), (1, 100));
        assert_eq!(again.peek("a"), Some(vec![1; 100]));
        assert!(!dir.join("orphan.bin").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_least_recently_used_go_first() {
        let dir = temp("lru");
        let s = Store::open(dir.clone(), 250);
        s.put("old", meta(&[], 1), &[0; 100]);
        s.put("mid", meta(&[], 5), &[0; 100]);
        s.touch("old");
        s.put("new", meta(&[], now()), &[0; 100]);
        assert!(s.meta("old").is_some() && s.meta("new").is_some());
        assert!(s.meta("mid").is_none());
        assert_eq!(s.bytes(), 200);
        assert!(!dir.join("mid.bin").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tags_reach_the_images() {
        let dir = temp("tags");
        let s = Store::open(dir.clone(), 1000);
        s.put("a", meta(&["post-1"], 1), &[0; 10]);
        s.put("b", meta(&["post-2"], 1), &[0; 10]);
        s.on_tag("post-1", false);
        assert!(!s.meta("a").unwrap().is_fresh() && s.meta("b").unwrap().is_fresh());
        assert!(s.peek("a").is_some());
        s.on_tag("post-2", true);
        assert!(s.meta("b").is_none() && s.peek("b").is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
