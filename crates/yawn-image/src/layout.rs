use crate::source::Source;

pub const ENDPOINT: &str = "/_yawn/image";
pub const BOOT: &str = "yawn-image";
pub const WIDTHS: [u32; 5] = [320, 640, 960, 1280, 1920];
pub const QUALITY: u8 = 75;

/// What the page and the endpoint agree on: the widths an image may be asked for and the quality
/// it is made in by default
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub widths: Vec<u32>,
    pub quality: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { widths: WIDTHS.to_vec(), quality: QUALITY }
    }
}

impl Settings {
    /// The form the server leaves in the page for the client: `320,640,960;75`
    #[cfg(not(target_arch = "wasm32"))]
    pub fn encode(&self) -> String {
        let widths: Vec<String> = self.widths.iter().map(u32::to_string).collect();
        format!("{};{}", widths.join(","), self.quality)
    }

    #[cfg(any(target_arch = "wasm32", test))]
    pub fn decode(text: &str) -> Option<Settings> {
        let (widths, quality) = text.split_once(';')?;
        let mut widths: Vec<u32> = widths.split(',').filter_map(|w| w.parse().ok()).collect();
        widths.sort_unstable();
        widths.dedup();
        if widths.is_empty() {
            return None;
        }
        Some(Settings { widths, quality: quality.parse().ok()? })
    }
}

pub struct Props<'a> {
    pub src: &'a Source,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub sizes: &'a str,
    pub fill: bool,
    pub priority: bool,
    pub blur: bool,
    pub quality: Option<u8>,
    pub tag: &'a str,
    pub class: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built {
    pub src: String,
    pub srcset: Option<String>,
    pub sizes: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub loading: &'static str,
    pub fetchpriority: Option<&'static str>,
    pub class: Option<String>,
    pub style: Option<String>,
}

fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 8);
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The URL of `source` made `width` wide
pub fn url(source: &str, width: u32, quality: Option<u8>, tag: &str) -> String {
    let mut out = format!("{ENDPOINT}?url={}&w={width}", encode(source));
    if let Some(q) = quality {
        out.push_str(&format!("&q={q}"));
    }
    if !tag.is_empty() {
        out.push_str(&format!("&tag={}", encode(tag)));
    }
    out
}

fn closest(widths: &[u32], wanted: u32) -> u32 {
    widths.iter().copied().find(|w| *w >= wanted).or(widths.last().copied()).unwrap_or(wanted)
}

fn processable(src: &str) -> bool {
    src.starts_with("/assets/") || src.starts_with("https://") || src.starts_with("http://")
}

fn background(data: &str) -> String {
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 1 1' preserveAspectRatio='none'>\
<filter id='b' color-interpolation-filters='sRGB'><feGaussianBlur stdDeviation='0.06'/>\
<feColorMatrix values='1 0 0 0 0 0 1 0 0 0 0 0 1 0 0 0 0 0 100 -1' result='s'/>\
<feFlood x='0' y='0' width='100%' height='100%'/><feComposite operator='out' in='s'/>\
<feComposite in2='SourceGraphic'/><feGaussianBlur stdDeviation='0.06'/></filter>\
<image width='1' height='1' preserveAspectRatio='none' style='filter:url(%23b)' href='{data}'/></svg>"
    );
    format!(
        "background-size:cover;background-position:center;background-repeat:no-repeat;background-image:url(\"data:image/svg+xml;charset=utf-8,{}\")",
        svg.replace('<', "%3C").replace('>', "%3E").replace('#', "%23").replace('"', "'")
    )
}

/// What the `<img>` gets: `blur` is the data URI of the small copy that shows until the image has
/// loaded
pub fn compose(p: &Props, settings: &Settings, blur: Option<&str>) -> Built {
    let src = p.src.url();
    let mut style = Vec::new();
    if p.fill {
        style.push("position:absolute;inset:0;width:100%;height:100%;object-fit:cover".to_string());
    }
    if let Some(data) = blur {
        style.push(background(data));
    }
    let (src, srcset) = if processable(src) {
        let widths = &settings.widths;
        let q = p.quality.filter(|q| *q != settings.quality);
        let one = |w: u32| url(src, w, q, p.tag);
        match p.width {
            Some(width) if !p.fill && p.sizes.is_empty() => {
                let (x1, x2) = (closest(widths, width), closest(widths, width.saturating_mul(2)));
                let srcset =
                    if x1 == x2 { None } else { Some(format!("{} 1x, {} 2x", one(x1), one(x2))) };
                (one(x2), srcset)
            }
            _ => {
                let set: Vec<String> = widths.iter().map(|w| format!("{} {w}w", one(*w))).collect();
                (one(widths.last().copied().unwrap_or(WIDTHS[4])), Some(set.join(", ")))
            }
        }
    } else {
        (src.to_string(), None)
    };
    Built {
        src,
        srcset,
        sizes: (!p.sizes.is_empty())
            .then(|| p.sizes.to_string())
            .or_else(|| p.fill.then(|| "100vw".to_string())),
        width: if p.fill { None } else { p.width },
        height: if p.fill { None } else { p.height },
        loading: if p.priority { "eager" } else { "lazy" },
        fetchpriority: p.priority.then_some("high"),
        class: (!p.class.is_empty()).then(|| p.class.to_string()),
        style: (!style.is_empty()).then(|| style.join(";")),
    }
}

/// The settings of the page: the server's own, in the browser what the server left in the page
pub fn settings() -> Settings {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let s = crate::endpoint::settings();
        yawn::ui::head::boot_text(BOOT, &s.encode());
        s
    }
    #[cfg(target_arch = "wasm32")]
    {
        yawn::web::boot(BOOT).and_then(|t| Settings::decode(&t)).unwrap_or_default()
    }
}

fn blur_name(source: &str) -> String {
    format!("{BOOT}-blur:{source}")
}

fn blur_of(source: &str) -> Option<String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let data = crate::endpoint::blur(source)?;
        yawn::ui::head::boot_text(&blur_name(source), &data);
        Some(data)
    }
    #[cfg(target_arch = "wasm32")]
    {
        yawn::web::boot(&blur_name(source))
    }
}

pub fn build(p: &Props) -> Built {
    let blur = if p.blur && processable(p.src.url()) { blur_of(p.src.url()) } else { None };
    compose(p, &settings(), blur.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props<'a>(src: &'a Source) -> Props<'a> {
        Props {
            src,
            width: None,
            height: None,
            sizes: "",
            fill: false,
            priority: false,
            blur: false,
            quality: None,
            tag: "",
            class: "",
        }
    }

    #[test]
    fn a_fixed_width_asks_for_one_and_two_times() {
        let src = Source::from("/assets/hero.jpg");
        let b = compose(
            &Props { width: Some(400), height: Some(200), ..props(&src) },
            &Settings::default(),
            None,
        );
        assert_eq!(b.src, "/_yawn/image?url=%2Fassets%2Fhero.jpg&w=960");
        assert_eq!(
            b.srcset.as_deref(),
            Some(
                "/_yawn/image?url=%2Fassets%2Fhero.jpg&w=640 1x, /_yawn/image?url=%2Fassets%2Fhero.jpg&w=960 2x"
            )
        );
        assert_eq!((b.width, b.height, b.loading), (Some(400), Some(200), "lazy"));
    }

    #[test]
    fn sizes_and_fill_ask_for_every_width() {
        let src = Source::from("https://cms.example/a.png");
        let b = compose(
            &Props { width: Some(400), sizes: "50vw", ..props(&src) },
            &Settings::default(),
            None,
        );
        assert_eq!(b.srcset.unwrap().matches("w, ").count(), 4);
        assert_eq!(b.sizes.as_deref(), Some("50vw"));
        let b = compose(&Props { fill: true, ..props(&src) }, &Settings::default(), None);
        assert_eq!(b.sizes.as_deref(), Some("100vw"));
        assert!(b.style.unwrap().contains("object-fit:cover"));
        assert_eq!(b.width, None);
        assert!(b.src.contains("url=https%3A%2F%2Fcms.example%2Fa.png&w=1920"));
    }

    #[test]
    fn other_sources_are_left_alone() {
        let src = Source::from("data:image/gif;base64,AAAA");
        let b = compose(&Props { width: Some(10), ..props(&src) }, &Settings::default(), None);
        assert_eq!((b.src.as_str(), b.srcset), ("data:image/gif;base64,AAAA", None));
    }

    #[test]
    fn priority_loads_at_once_and_tag_and_quality_reach_the_url() {
        let src = Source::from("/assets/a.png");
        let b = compose(
            &Props {
                priority: true,
                quality: Some(50),
                tag: "post-3",
                width: Some(100),
                ..props(&src)
            },
            &Settings::default(),
            None,
        );
        assert_eq!((b.loading, b.fetchpriority), ("eager", Some("high")));
        assert!(b.src.ends_with("&w=320&q=50&tag=post-3"), "{}", b.src);
        let b = compose(
            &Props { quality: Some(75), width: Some(100), ..props(&src) },
            &Settings::default(),
            None,
        );
        assert!(!b.src.contains("q="));
    }

    #[test]
    fn the_blur_is_a_background() {
        let src = Source::from("/assets/a.png");
        let b = compose(
            &Props { blur: true, ..props(&src) },
            &Settings::default(),
            Some("data:image/webp;base64,AAAA"),
        );
        let style = b.style.unwrap();
        assert!(
            style.contains("background-image:url(\"data:image/svg+xml;charset=utf-8,%3Csvg"),
            "{style}"
        );
        assert!(style.contains("data:image/webp;base64,AAAA"));
    }

    #[test]
    fn settings_travel_as_text() {
        let s = Settings { widths: vec![100, 200], quality: 60 };
        assert_eq!(Settings::decode(&s.encode()), Some(s));
        assert_eq!(Settings::decode("nonsense"), None);
    }
}
