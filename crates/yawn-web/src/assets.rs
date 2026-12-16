pub use yawn_assets::{
    Asset, HASH_LEN, MANIFEST_FILE, Manifest, content_hash, hashed_name, is_hashed,
};

#[cfg(not(target_arch = "wasm32"))]
mod store {
    use super::Manifest;
    use std::sync::OnceLock;

    static INSTALLED: OnceLock<Manifest> = OnceLock::new();

    pub fn install(m: Manifest) {
        let _ = INSTALLED.set(m);
    }

    pub fn resolve(value: &str) -> String {
        match INSTALLED.get() {
            Some(m) => m.resolve(value),
            None => value.to_string(),
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod store {
    use crate::dom;

    /// The manifest the server put in the page (`window.__yawnAssets`)
    pub fn resolve(value: &str) -> String {
        if !value.starts_with('/') || value.starts_with("//") {
            return value.to_string();
        }
        let end = value.find(['?', '#']).unwrap_or(value.len());
        let served = dom::window()
            .and_then(|w| dom::get_object(&w, "__yawnAssets"))
            .and_then(|all| dom::get_string(&all, &value[..end]));
        match served {
            Some(s) => format!("{s}{}", &value[end..]),
            None => value.to_string(),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use store::install;

/// The file `path` of the assets directory: `asset("icons/logo.webp")`. A missing file is an error of
/// `yawn rsx`, `yawn dev` and `yawn build`, and the language server completes the path
pub const fn asset(path: &'static str) -> Asset {
    Asset::new(path)
}

/// The URL to use for `url` (`/assets/logo.webp`): the hashed one in production, `url` itself in
/// development and for anything that isn't an asset
pub fn resolve(url: &str) -> String {
    store::resolve(url)
}

pub(crate) fn for_attr(value: &str) -> std::borrow::Cow<'_, str> {
    if value.starts_with("/assets/") {
        std::borrow::Cow::Owned(resolve(value))
    } else {
        std::borrow::Cow::Borrowed(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_manifest_paths_stay() {
        assert_eq!(resolve("/assets/x.png"), "/assets/x.png");
        assert_eq!(asset("x.png").url(), "/assets/x.png");
    }
}
