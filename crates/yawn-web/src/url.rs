use std::fmt;

/// An address inside the application or outside it: `/guilds/3?tab=members#top`. A `&str` or a
/// `String` converts to it, and the route files of `src/routes/` get a `url` function that builds
/// one from the parameters of the path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Url(String);

fn push_encoded(out: &mut String, value: &str, keep_slash: bool) {
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b'/' if keep_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
}

impl Url {
    pub fn new(url: impl Into<String>) -> Url {
        Url(url.into())
    }

    /// The path of a route pattern (`/articles/:slug`, `/docs/*rest`) with its parameters filled in
    /// from `values`, in the order they appear in the pattern. A value is escaped; the one of a
    /// `*rest` parameter keeps its slashes.
    pub fn pattern(pattern: &str, values: impl IntoIterator<Item = String>) -> Url {
        let mut values = values.into_iter();
        let mut out = String::new();
        for segment in pattern.split('/').filter(|s| !s.is_empty()) {
            out.push('/');
            match segment.chars().next() {
                Some(':') => push_encoded(&mut out, &values.next().unwrap_or_default(), false),
                Some('*') => push_encoded(&mut out, &values.next().unwrap_or_default(), true),
                _ => out.push_str(segment),
            }
        }
        if out.is_empty() {
            out.push('/');
        }
        Url(out)
    }

    /// Adds `name=value` to the query
    pub fn query(mut self, name: &str, value: impl fmt::Display) -> Url {
        let fragment = self.0.find('#').map(|at| self.0.split_off(at));
        self.0.push(if self.0.contains('?') { '&' } else { '?' });
        push_encoded(&mut self.0, name, false);
        self.0.push('=');
        push_encoded(&mut self.0, &value.to_string(), false);
        if let Some(f) = fragment {
            self.0.push_str(&f);
        }
        self
    }

    /// Sets the part after `#`
    pub fn fragment(mut self, fragment: &str) -> Url {
        if let Some(at) = self.0.find('#') {
            self.0.truncate(at);
        }
        self.0.push('#');
        push_encoded(&mut self.0, fragment, false);
        self
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for Url {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<&str> for Url {
    fn from(s: &str) -> Url {
        Url(s.to_string())
    }
}

impl From<String> for Url {
    fn from(s: String) -> Url {
        Url(s)
    }
}

impl From<&String> for Url {
    fn from(s: &String) -> Url {
        Url(s.clone())
    }
}

impl From<Url> for String {
    fn from(u: Url) -> String {
        u.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(p: &str, values: &[&str]) -> String {
        Url::pattern(p, values.iter().map(|v| v.to_string())).to_string()
    }

    #[test]
    fn a_pattern_is_filled_in_order_and_escaped() {
        assert_eq!(pattern("/articles/:slug", &["hello world"]), "/articles/hello%20world");
        assert_eq!(pattern("/u/:user/posts/:id", &["a/b", "7"]), "/u/a%2Fb/posts/7");
        assert_eq!(pattern("/docs/*rest", &["a/b c"]), "/docs/a/b%20c");
        assert_eq!(pattern("", &[]), "/");
        assert_eq!(pattern("/login", &[]), "/login");
    }

    #[test]
    fn query_and_fragment_keep_their_places() {
        let u = Url::new("/login").query("next", "/account?x=1").query("a", 2).fragment("top");
        assert_eq!(u.as_str(), "/login?next=%2Faccount%3Fx%3D1&a=2#top");
        assert_eq!(Url::new("/x#old").query("k", "v").as_str(), "/x?k=v#old");
        assert_eq!(Url::new("/x#old").fragment("new").as_str(), "/x#new");
    }

    #[test]
    fn strings_convert_both_ways() {
        let u: Url = "https://example.com/a".into();
        assert_eq!(String::from(u.clone()), "https://example.com/a");
        assert_eq!(Url::from(String::from("/a")), Url::from(&String::from("/a")));
        assert_eq!(u.as_ref() as &str, "https://example.com/a");
    }
}
