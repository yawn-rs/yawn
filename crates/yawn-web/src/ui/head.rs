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
    let owned: Tag = (tag, attrs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect());
    if let Some(slot) = slot(&owned) {
        let replaced: Vec<Tag> = LIVE.with(|l| {
            l.borrow()
                .iter()
                .filter(|t| **t != owned && self::slot(t) == Some(slot.clone()))
                .cloned()
                .collect()
        });
        for old in replaced {
            with_backend(|b| b.remove_head_tag(old.0, &borrowed(&old)));
        }
    }
    with_backend(|b| b.head_tag(tag, attrs));
    LIVE.with(|l| l.borrow_mut().push(owned.clone()));
    super::on_cleanup(move || drop_tag(owned));
}

/// What a page has one of: a tag of the same slot set later, by a page inside a layout, stands in
/// for the earlier one. `None` for tags a page may repeat, such as `og:image`
fn slot(tag: &Tag) -> Option<(&'static str, String)> {
    let value = |name: &str| tag.1.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    match tag.0 {
        "link" => value("rel").filter(|r| r == "canonical").map(|r| ("rel", r)),
        "meta" => {
            let (key, name) = value("name")
                .map(|n| ("name", n))
                .or_else(|| value("property").map(|p| ("property", p)))?;
            let single = name.starts_with("twitter:")
                || matches!(
                    name.as_str(),
                    "description"
                        | "robots"
                        | "keywords"
                        | "viewport"
                        | "theme-color"
                        | "og:title"
                        | "og:description"
                        | "og:url"
                        | "og:type"
                        | "og:site_name"
                );
            single.then_some((key, name))
        }
        _ => None,
    }
}

fn borrowed(tag: &Tag) -> Vec<(&str, &str)> {
    tag.1.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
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
    let attrs = borrowed(&gone);
    with_backend(|b| match (gone.0, &language) {
        ("html", Some((_, a))) => b.head_tag("html", &[("lang", &a[0].1)]),
        ("html", None) => b.head_tag("html", &[("lang", "en")]),
        (tag, _) => b.remove_head_tag(tag, &attrs),
    });
    // the one it stood in for shows again
    if let Some(slot) = slot(&gone) {
        let earlier = LIVE.with(|l| {
            l.borrow().iter().rev().find(|t| self::slot(t) == Some(slot.clone())).cloned()
        });
        if let Some(earlier) = earlier {
            with_backend(|b| b.head_tag(earlier.0, &borrowed(&earlier)));
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{Component, Event, NodeId, View, mock, rt, signal};
    use std::cell::Cell;
    use std::rc::Rc;

    struct Described(Rc<Cell<Option<NodeId>>>);
    impl Component for Described {
        fn render(self) -> View {
            meta("description", "layout");
            let open = signal(true);
            let button = rt::element("button");
            rt::listen(button, "click", move |_: Event| open.set(false));
            self.0.set(Some(button));
            let page = rt::show(
                move || open.get(),
                || {
                    meta("description", "page");
                    View::from(rt::text("x"))
                },
                || View::from(rt::text("closed")),
            );
            rt::add(button, page);
            button.into()
        }
    }

    #[test]
    fn a_page_stands_in_for_the_description_of_its_layout() {
        let button = Rc::new(Cell::new(None));
        let app = mock::mount(Described(button.clone()));
        let head = app.head_html();
        assert_eq!(head.matches("name=\"description\"").count(), 1, "{head}");
        assert!(head.contains("content=\"page\""), "{head}");
        app.dispatch(button.get().unwrap(), "click", Event::default());
        let head = app.head_html();
        assert_eq!(head.matches("name=\"description\"").count(), 1, "{head}");
        assert!(head.contains("content=\"layout\""), "{head}");
    }
}
