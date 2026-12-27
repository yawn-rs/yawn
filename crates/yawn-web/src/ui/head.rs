use super::rt::with_backend;
use std::cell::RefCell;

type Tag = (&'static str, Vec<(String, String)>);

thread_local! {
    /// The tags that belong to what is on screen, once for each component that asked
    static LIVE: RefCell<Vec<Tag>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn reset() {
    LIVE.with(|l| {
        if let Ok(mut l) = l.try_borrow_mut() {
            l.clear();
        }
    });
}

/// A tag that says something about the page: it leaves the head with the component that asked for it
fn page_tag(tag: &'static str, attrs: &[(&str, &str)]) {
    with_backend(|b| b.head_tag(tag, attrs));
    let owned: Tag = (tag, attrs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect());
    LIVE.with(|l| l.borrow_mut().push(owned.clone()));
    super::on_cleanup(move || drop_tag(owned));
}

fn drop_tag(gone: Tag) {
    // `Some` when nothing else asks for the same tag
    let last = LIVE.with(|l| {
        let mut l = l.borrow_mut();
        if let Some(i) = l.iter().rposition(|t| *t == gone) {
            l.remove(i);
        }
        (!l.contains(&gone)).then(|| l.iter().rev().find(|t| t.0 == "html").cloned())
    });
    let Some(language) = last else { return };
    let attrs: Vec<(&str, &str)> = gone.1.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    with_backend(|b| match (gone.0, &language) {
        ("html", Some((_, a))) => b.head_tag("html", &[("lang", &a[0].1)]),
        ("html", None) => b.head_tag("html", &[("lang", "en")]),
        (tag, _) => b.remove_head_tag(tag, &attrs),
    });
}

/// The language of the page, `<html lang="...">` (`en` when no component on screen sets one)
pub fn lang(code: &str) {
    page_tag("html", &[("lang", code)]);
}

/// `<meta name="description" content="...">`
pub fn meta(name: &str, content: &str) {
    page_tag("meta", &[("name", name), ("content", content)]);
}

/// `<meta property="og:title" content="...">` (Open Graph)
pub fn property(property: &str, content: &str) {
    page_tag("meta", &[("property", property), ("content", content)]);
}

/// `<link rel="..." href="...">`, once for each distinct pair
pub fn link(rel: &str, href: impl std::fmt::Display) {
    link_with(rel, href, &[]);
}

/// [`link`] with further attributes, once for each distinct set of them
///
/// ```ignore
/// head::link_with("alternate", "/rss.xml", &[("type", "application/rss+xml"), ("title", "Blog")]);
/// ```
pub fn link_with(rel: &str, href: impl std::fmt::Display, attrs: &[(&str, &str)]) {
    let href = href.to_string();
    let href = crate::assets::for_attr(&href);
    let mut all = vec![("rel", rel), ("href", href.as_ref())];
    all.extend_from_slice(attrs);
    // what the page is stays with the page; what the browser downloads stays loaded
    if matches!(rel, "canonical" | "alternate" | "prev" | "next" | "shortlink" | "amphtml") {
        page_tag("link", &all);
    } else {
        with_backend(|b| b.head_tag("link", &all));
    }
}

/// `<link rel="stylesheet" href="...">`, added once however many components ask for it: a component
/// that needs a stylesheet or web fonts only on the pages where it is drawn requests them here
pub fn stylesheet(href: impl std::fmt::Display) {
    link("stylesheet", href);
}

/// Asks the browser to fetch a font file now, before the stylesheet that uses it has been read and
/// a glyph needs it
pub fn preload_font(href: impl std::fmt::Display) {
    let href = href.to_string();
    let url = crate::assets::for_attr(&href);
    with_backend(|b| {
        b.head_tag(
            "link",
            &[
                ("rel", "preload"),
                ("as", "font"),
                ("type", "font/woff2"),
                ("crossorigin", ""),
                ("href", &url),
            ],
        )
    });
}

/// Puts `text` in the page itself for the client to read with `yawn::web::boot(name)`, when it was
/// already computed on the server and there is no URL to download it from
pub fn boot_text(name: &str, text: &str) {
    with_backend(|b| {
        b.head_tag(
            "meta",
            &[("name", "yawn-boot-text"), ("data-yawn-boot-text", name), ("content", text)],
        )
    });
}

/// Asks the browser to download `url` before the client starts and keeps the text under `name`; the
/// client reads it with `yawn::web::boot(name)`
pub fn boot(name: &str, url: &str) {
    let url = crate::assets::for_attr(url);
    with_backend(|b| {
        b.head_tag(
            "link",
            &[
                ("rel", "preload"),
                ("as", "fetch"),
                ("crossorigin", ""),
                ("href", &url),
                ("data-yawn-boot", name),
            ],
        )
    });
}
