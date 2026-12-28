use blitz_shell::BlitzShellProxy;
use blitz_traits::net::{Bytes, NetHandler, NetProvider, NetWaker, Request};
use percent_encoding::percent_decode_str;
use std::path::{Path, PathBuf};
use tokio::runtime::Handle;

/// The files of the application, at the addresses the web server gives them
#[derive(Clone)]
pub(crate) enum Files {
    Embedded {
        files: &'static [(&'static str, &'static [u8])],
        styles: &'static [&'static str],
    },
    /// Where the project keeps them, under `yawn dev`
    Project {
        dist: PathBuf,
        assets: PathBuf,
        public: PathBuf,
        styles: Vec<String>,
    },
}

impl Files {
    /// The folders `yawn dev` names
    pub fn from_env() -> Option<Files> {
        let var = |name: &str| std::env::var_os(format!("YAWN_DESKTOP_{name}")).map(PathBuf::from);
        let styles = std::env::var("YAWN_DESKTOP_STYLES").ok()?;
        Some(Files::Project {
            dist: var("DIST")?,
            assets: var("ASSETS")?,
            public: var("PUBLIC")?,
            styles: styles.lines().map(str::to_string).collect(),
        })
    }

    pub fn read(&self, url_path: &str) -> std::io::Result<Bytes> {
        let path = percent_decode_str(url_path.trim_start_matches('/')).decode_utf8_lossy();
        let (dist, assets, public) = match self {
            Files::Embedded { files, .. } => {
                return files
                    .iter()
                    .find(|(url, _)| url.trim_start_matches('/') == path)
                    .map(|(_, bytes)| Bytes::from_static(bytes))
                    .ok_or_else(|| std::io::ErrorKind::NotFound.into());
            }
            Files::Project { dist, assets, public, .. } => (dist, assets, public),
        };
        let path = Path::new(&*path);
        if !path.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let found = if let Ok(asset) = path.strip_prefix("assets") {
            // compiled Sass is in the output folder, the rest where the project keeps it
            std::fs::read(dist.join(path)).or_else(|_| std::fs::read(assets.join(asset)))
        } else if path.starts_with("pkg") {
            std::fs::read(dist.join(path))
        } else {
            std::fs::read(public.join(path))
        };
        found.map(Bytes::from)
    }

    /// All stylesheets as one, in the order the page links them
    pub fn css(&self) -> String {
        let mut out = String::new();
        let mut add = |url: &str| {
            if let Ok(bytes) = self.read(url) {
                let base = url.rfind('/').map_or("/", |i| &url[..=i]);
                out.push_str(&absolute_urls(&String::from_utf8_lossy(&bytes), base));
                out.push('\n');
            }
        };
        match self {
            Files::Embedded { styles, .. } => styles.iter().for_each(|s| add(s)),
            Files::Project { styles, .. } => styles.iter().for_each(|s| add(s)),
        }
        out
    }
}

/// The addresses in `url(...)` are relative to their stylesheet, which the page no longer knows once
/// the stylesheets are one
fn absolute_urls(css: &str, base: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(at) = rest.find("url(") {
        let (before, after) = rest.split_at(at + 4);
        out.push_str(before);
        let trimmed = after.trim_start();
        let quote = trimmed.starts_with(['"', '\'']) as usize;
        let address = &trimmed[quote..];
        let scheme = address.find([':', '/', ')']).is_some_and(|i| address[i..].starts_with(':'));
        out.push_str(&trimmed[..quote]);
        if !scheme && !address.starts_with(['/', '#']) {
            out.push_str(base);
        }
        rest = address;
    }
    out.push_str(rest);
    out
}

/// Gives the page what it asks for by address: pictures and fonts
pub(crate) struct Loader {
    pub files: Files,
    pub proxy: BlitzShellProxy,
    pub runtime: Handle,
}

impl NetProvider for Loader {
    fn fetch(&self, doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        let (files, proxy) = (self.files.clone(), self.proxy.clone());
        self.runtime.spawn_blocking(move || {
            let url = request.url;
            let found = match (url.scheme(), &files) {
                ("yawn", files) => files.read(url.path()).map_err(|e| e.to_string()),
                ("data", _) => data_url::DataUrl::process(url.as_str())
                    .map_err(|e| format!("{e:?}"))
                    .and_then(|d| {
                        d.decode_to_vec()
                            .map(|(bytes, _)| Bytes::from(bytes))
                            .map_err(|e| format!("{e:?}"))
                    }),
                _ => Err("a desktop window loads the files of the project only".to_string()),
            };
            match found {
                Ok(bytes) => handler.bytes(url.to_string(), bytes),
                Err(e) => {
                    let shown = if url.scheme() == "yawn" { url.path() } else { url.as_str() };
                    eprintln!(
                        "yawn: cannot load {}: {e}",
                        shown.chars().take(120).collect::<String>()
                    );
                    handler.error(url.to_string(), e);
                }
            }
            proxy.wake(doc_id);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_embedded_file_is_found_by_its_encoded_address() {
        let files = Files::Embedded {
            files: &[("/assets/a b.css", b"a{src:url(x.png)}")],
            styles: &["/assets/a b.css", "/pkg/missing.css"],
        };
        assert!(files.read("/assets/a%20b.css").is_ok());
        assert!(files.read("/assets/../a.css").is_err());
        assert_eq!(files.css(), "a{src:url(/assets/x.png)}\n");
    }

    #[test]
    fn relative_addresses_get_the_folder_of_their_stylesheet() {
        let css = "a{src:url(x.png)} b{src:url( \"../f.woff\")} c{src:url(/y.png) url(data:a) url('https://h/z') url(#g)}";
        assert_eq!(
            absolute_urls(css, "/assets/"),
            "a{src:url(/assets/x.png)} b{src:url(\"/assets/../f.woff\")} c{src:url(/y.png) url(data:a) url('https://h/z') url(#g)}"
        );
    }
}
