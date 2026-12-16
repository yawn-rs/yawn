use std::path::PathBuf;
use std::time::Duration;
use yawn::config::{ImagesSection, ProjectConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Webp,
    Avif,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Format::Webp => "webp",
            Format::Avif => "avif",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Format::Webp => "image/webp",
            Format::Avif => "image/avif",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub remote: Vec<String>,
    pub widths: Vec<u32>,
    pub formats: Vec<Format>,
    pub qualities: Vec<u8>,
    pub min_ttl: Duration,
    pub cache_size: u64,
    pub cache_dir: PathBuf,
    pub assets: PathBuf,
}

impl Config {
    pub fn new(project: &ProjectConfig, root: PathBuf, assets: PathBuf) -> Result<Config, String> {
        let s: &ImagesSection = &project.images;
        let mut widths = s.widths.clone().unwrap_or_else(|| crate::layout::WIDTHS.to_vec());
        widths.sort_unstable();
        widths.dedup();
        if widths.is_empty() || widths.contains(&0) || widths.iter().any(|w| *w > 16384) {
            return Err("[images] widths: give widths between 1 and 16384".into());
        }
        let mut formats = Vec::new();
        for f in s.formats.clone().unwrap_or_else(|| vec!["webp".into()]) {
            formats.push(match f.as_str() {
                "webp" => Format::Webp,
                "avif" if cfg!(feature = "avif") => Format::Avif,
                "avif" => {
                    return Err(
                        "[images] formats: \"avif\" needs the `avif` feature of yawn-image".into(),
                    );
                }
                other => return Err(format!("[images] formats: unknown format {other:?}")),
            });
        }
        let mut qualities = match &s.quality {
            None => vec![crate::layout::QUALITY],
            Some(q) => q.list(),
        };
        if qualities.is_empty() || qualities.iter().any(|q| !(1..=100).contains(q)) {
            return Err("[images] quality: give qualities between 1 and 100".into());
        }
        qualities.dedup();
        Ok(Config {
            remote: s.remote.clone(),
            widths,
            formats,
            qualities,
            min_ttl: match &s.min_ttl {
                Some(t) => duration(t)?,
                None => Duration::from_secs(4 * 3600),
            },
            cache_size: match &s.cache_size {
                Some(t) => size(t)?,
                None => 1 << 30,
            },
            cache_dir: root.join(".yawn/images"),
            assets,
        })
    }

    pub fn allows(&self, url: &str) -> bool {
        self.remote.iter().any(|p| glob(p, url))
    }

    pub fn quality(&self) -> u8 {
        self.qualities[0]
    }

    pub fn settings(&self) -> crate::layout::Settings {
        crate::layout::Settings { widths: self.widths.clone(), quality: self.quality() }
    }
}

/// `*` stands for anything but `/`, `**` for anything
pub fn glob(pattern: &str, text: &str) -> bool {
    fn go(p: &[u8], t: &[u8]) -> bool {
        match p.split_first() {
            None => t.is_empty(),
            Some((b'*', rest)) => {
                let (any, rest) = match rest.split_first() {
                    Some((b'*', r)) => (true, r),
                    _ => (false, rest),
                };
                (0..=t.len()).any(|i| (any || !t[..i].contains(&b'/')) && go(rest, &t[i..]))
            }
            Some((c, rest)) => t.first() == Some(c) && go(rest, &t[1..]),
        }
    }
    go(pattern.as_bytes(), text.as_bytes())
}

fn number_and_unit(text: &str) -> Result<(u64, String), String> {
    let text = text.trim();
    let at = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let n: u64 = text[..at].parse().map_err(|_| format!("cannot read {text:?}"))?;
    Ok((n, text[at..].trim().to_ascii_lowercase()))
}

/// `"30s"`, `"15m"`, `"4h"`, `"7d"`
pub fn duration(text: &str) -> Result<Duration, String> {
    let (n, unit) = number_and_unit(text)?;
    let secs = match unit.as_str() {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return Err(format!("[images] min_ttl: {text:?} is not like \"4h\"")),
    };
    Ok(Duration::from_secs(n * secs))
}

/// `"500MB"`, `"1GiB"`
pub fn size(text: &str) -> Result<u64, String> {
    let (n, unit) = number_and_unit(text)?;
    let unit: u64 = match unit.as_str() {
        "b" | "" => 1,
        "kb" => 1000,
        "mb" => 1000 * 1000,
        "gb" => 1000 * 1000 * 1000,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        _ => return Err(format!("[images] cache_size: {text:?} is not like \"1GiB\"")),
    };
    Ok(n * unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob(
            "https://cms.example/wp-content/**",
            "https://cms.example/wp-content/a/b.png"
        ));
        assert!(!glob(
            "https://cms.example/wp-content/**",
            "https://evil.example/wp-content/a.png"
        ));
        assert!(glob("https://*.example.com/img/*.png", "https://cdn.example.com/img/a.png"));
        assert!(!glob("https://*.example.com/img/*.png", "https://cdn.example.com/img/x/a.png"));
        assert!(!glob("https://cms.example/a", "https://cms.example/a?x=1"));
    }

    #[test]
    fn durations_and_sizes() {
        assert_eq!(duration("4h").unwrap(), Duration::from_secs(14400));
        assert_eq!(duration("90 s").unwrap(), Duration::from_secs(90));
        assert!(duration("4").is_err());
        assert_eq!(size("1GiB").unwrap(), 1 << 30);
        assert_eq!(size("500MB").unwrap(), 500_000_000);
        assert!(size("lots").is_err());
    }

    #[test]
    fn the_section_is_checked() {
        let parse = |t: &str| {
            let project = ProjectConfig::parse(t).unwrap();
            Config::new(&project, PathBuf::from("/p"), PathBuf::from("/p/assets"))
        };
        let c = parse("").unwrap();
        assert_eq!(
            (c.widths.len(), c.formats.as_slice(), c.qualities.as_slice()),
            (5, &[Format::Webp][..], &[75][..])
        );
        let c = parse("[images]\nwidths=[640,320]\nquality=[60,80]\nmin_ttl=\"1h\"").unwrap();
        assert_eq!(
            (c.widths, c.qualities, c.min_ttl),
            (vec![320, 640], vec![60, 80], Duration::from_secs(3600))
        );
        assert!(parse("[images]\nformats=[\"gif\"]").is_err());
        assert!(parse("[images]\nquality=0").is_err());
        assert!(parse("[images]\nwidths=[]").is_err());
        assert_eq!(parse("[images]\nformats=[\"avif\"]").is_ok(), cfg!(feature = "avif"));
    }
}
