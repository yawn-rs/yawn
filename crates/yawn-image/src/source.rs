use yawn::assets::Asset;

/// Where an image comes from: a file of `assets/` or a URL
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Source(String);

impl Source {
    pub fn url(&self) -> &str {
        &self.0
    }
}

impl From<Asset> for Source {
    fn from(a: Asset) -> Self {
        Source(a.url())
    }
}

impl From<String> for Source {
    fn from(s: String) -> Self {
        Source(s)
    }
}

impl From<&String> for Source {
    fn from(s: &String) -> Self {
        Source(s.clone())
    }
}

impl From<&str> for Source {
    fn from(s: &str) -> Self {
        Source(s.to_string())
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
