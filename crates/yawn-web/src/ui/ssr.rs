#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

use super::{Component, mock};
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

type Pending = Pin<Box<dyn Future<Output = Option<String>>>>;

#[derive(Default)]
struct Prefetch {
    done: HashMap<String, Option<String>>,
    open: Vec<(String, Pending)>,
}

/// What a component can know about the request it's rendered for
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    /// Path and query, e.g. `/guilds?x=1`
    pub url: String,
    /// The locale chosen for the request (`en`, `pl`, ...)
    pub locale: String,
    /// The `Cookie` header, empty if none
    pub cookies: String,
    pub headers: Vec<(String, String)>,
}

#[derive(Default)]
struct Reply {
    status: Option<u16>,
    location: Option<String>,
    headers: Vec<(String, String)>,
    base: String,
    routed: bool,
    lifted: Vec<(String, String)>,
}

thread_local! {
    static REPLY: RefCell<Reply> = RefCell::new(Reply::default());
    static CURRENT: RefCell<Option<Request>> = const { RefCell::new(None) };
    static PREFETCH: RefCell<Option<Prefetch>> = const { RefCell::new(None) };
}

pub(crate) fn fetched(name: &str, ask: impl FnOnce() -> Pending) -> Option<Option<String>> {
    let mut ask = Some(ask);
    let queued = PREFETCH.with(|p| {
        let mut p = p.borrow_mut();
        let p = p.as_mut()?;
        if let Some(found) = p.done.get(name) {
            return Some(Some(found.clone()));
        }
        if !p.open.iter().any(|(n, _)| n == name)
            && let Some(ask) = ask.take()
        {
            p.open.push((name.to_string(), ask()));
        }
        Some(None)
    });
    match queued {
        Some(answer) => answer,
        None => ask.map(|ask| poll_once(ask())),
    }
}

fn poll_once(mut future: Pending) -> Option<String> {
    let mut cx = Context::from_waker(std::task::Waker::noop());
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(text) => text,
        Poll::Pending => None,
    }
}

fn answer(open: Vec<(String, Pending)>) -> Vec<(String, Option<String>)> {
    let names: Vec<String> = open.iter().map(|(n, _)| n.clone()).collect();
    let futures: Vec<Pending> = open.into_iter().map(|(_, f)| f).collect();
    let count = futures.len();
    // filled as each answer comes, so that a slow one does not take the others with it
    let mut out: Vec<Option<String>> = vec![None; count];
    let all = async {
        let mut slots: Vec<Option<Pending>> = futures.into_iter().map(Some).collect();
        std::future::poll_fn(|cx| {
            let mut waiting = false;
            for (i, slot) in slots.iter_mut().enumerate() {
                if let Some(f) = slot {
                    match f.as_mut().poll(cx) {
                        Poll::Ready(text) => {
                            out[i] = text;
                            *slot = None;
                        }
                        Poll::Pending => waiting = true,
                    }
                }
            }
            if waiting { Poll::Pending } else { Poll::Ready(()) }
        })
        .await;
    };
    #[cfg(all(not(target_arch = "wasm32"), any(feature = "server", feature = "http")))]
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle.block_on(async {
            let _ = tokio::time::timeout(LOADER_WAIT, all).await;
        }),
        Err(_) => poll_once_all(all),
    }
    #[cfg(not(all(not(target_arch = "wasm32"), any(feature = "server", feature = "http"))))]
    poll_once_all(all);
    names.into_iter().zip(out).collect()
}

/// How long the page waits for what it reads
#[cfg(all(not(target_arch = "wasm32"), any(feature = "server", feature = "http")))]
const LOADER_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

fn poll_once_all(all: impl Future<Output = ()>) {
    let mut all = std::pin::pin!(all);
    let mut cx = Context::from_waker(std::task::Waker::noop());
    let _ = all.as_mut().poll(&mut cx);
}

/// What starts the name of a lifted value among the entries of a preload answer
#[doc(hidden)]
pub const LIFTED: &str = "\u{1}lift:";

/// A value lifted out of a component, which a navigation in the browser asks for ahead of time
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn lifted(key: &str, json: &str) {
    REPLY.with(|r| r.borrow_mut().lifted.push((key.to_string(), json.to_string())));
}

/// Says that the address being rendered is a page. A router calls it for a route it matched; an
/// address with a dot in its last segment is a 404 unless something did.
#[doc(hidden)]
pub fn routed() {
    #[cfg(not(target_arch = "wasm32"))]
    REPLY.with(|r| r.borrow_mut().routed = true);
}

/// The request being rendered, or `None` in the browser and in tests that didn't set one
pub fn request() -> Option<Request> {
    CURRENT.with(|c| c.borrow().clone())
}

/// Sets the status of the response the server sends for the page being rendered (200 until it is
/// called). After [`redirect`] only a 3xx code is taken, such as 303 or 307: a redirect stays one.
/// Does nothing in the browser.
pub fn status(code: u16) {
    #[cfg(not(target_arch = "wasm32"))]
    REPLY.with(|r| {
        let mut r = r.borrow_mut();
        if r.location.is_none() || (300..400).contains(&code) {
            r.status = Some(code);
        }
    });
    #[cfg(target_arch = "wasm32")]
    let _ = code;
}

/// Answers the request with a redirect (302) to `to` instead of the page. In the browser it loads
/// `to` as a new page, which the server answers the same way.
pub fn redirect(to: impl Into<crate::url::Url>) {
    redirect_with(302, to.into());
}

/// Like [`redirect`] with status 308, for an address that has moved for good
pub fn redirect_permanent(to: impl Into<crate::url::Url>) {
    redirect_with(308, to.into());
}

fn redirect_with(code: u16, to: crate::url::Url) {
    #[cfg(not(target_arch = "wasm32"))]
    REPLY.with(|r| {
        let mut r = r.borrow_mut();
        r.status = Some(code);
        r.location = Some(with_base(&r.base, to.as_str()));
    });
    #[cfg(target_arch = "wasm32")]
    {
        let _ = code;
        crate::dom::assign_url(to.as_str());
    }
}

/// Adds a header to the response the server sends for the page being rendered. Does nothing in the
/// browser.
pub fn header(name: &str, value: &str) {
    #[cfg(not(target_arch = "wasm32"))]
    REPLY.with(|r| r.borrow_mut().headers.push((name.to_string(), value.to_string())));
    #[cfg(target_arch = "wasm32")]
    let _ = (name, value);
}

/// The path prefix the pages are served under, which a redirect to a path of the application gets
#[doc(hidden)]
pub fn set_base(base: &str) {
    REPLY.with(|r| r.borrow_mut().base = base.to_string());
}

fn with_base(base: &str, url: &str) -> String {
    if base.is_empty() || !url.starts_with('/') || url.starts_with("//") {
        return url.to_string();
    }
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let (path, rest) = url.split_at(end);
    if path == base || path.strip_prefix(base).is_some_and(|r| r.starts_with('/')) {
        return url.to_string();
    }
    if path == "/" { format!("{base}{rest}") } else { format!("{base}{path}{rest}") }
}

/// A rendered page: the body markup and what the components put in the head
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    /// Markup for `<div id="app">`
    pub html: String,
    /// Set by `set_title`
    pub title: Option<String>,
    /// Set by `head::lang`
    pub lang: Option<String>,
    /// `<meta>` and `<link>` tags, one per line
    pub head: String,
    /// What `status` or `redirect` set; the page is answered with 200 when there is none
    pub status: Option<u16>,
    /// Where a `redirect` sends the browser
    pub location: Option<String>,
    /// What `header` added
    pub headers: Vec<(String, String)>,
    /// Data fetched by loaders and resources during server rendering, keyed by loader name
    pub prefetched: HashMap<String, String>,
    /// Whether a router matched the address to a page, which decides about one that looks like a
    /// file (see [`routed`])
    pub routed: bool,
    /// The values lifted out of the components of the page, by their keys
    pub lifted: Vec<(String, String)>,
}

struct Scope(Option<Request>, bool);

impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.with(|c| {
            if let Ok(mut cur) = c.try_borrow_mut() {
                *cur = self.0.take();
            }
        });
        if self.1 {
            PREFETCH.with(|p| {
                if let Ok(mut pre) = p.try_borrow_mut() {
                    *pre = None;
                }
            });
        }
    }
}

struct DocumentGuard;

impl Drop for DocumentGuard {
    fn drop(&mut self) {
        REPLY.with(|r| {
            if let Ok(mut reply) = r.try_borrow_mut() {
                *reply = Reply::default();
            }
        });
        super::rt::release_document();
    }
}

fn build<C: Component>(root: C) -> Page {
    let _doc = DocumentGuard;
    REPLY.with(|r| *r.borrow_mut() = Reply::default());
    let app = mock::mount(root);
    let title = Some(app.title()).filter(|t| !t.is_empty());
    let reply = REPLY.with(|r| std::mem::take(&mut *r.borrow_mut()));
    Page {
        html: app.html(),
        title,
        lang: app.lang(),
        head: app.head_html(),
        status: reply.status,
        location: reply.location,
        headers: reply.headers,
        prefetched: HashMap::new(),
        routed: reply.routed,
        lifted: reply.lifted,
    }
}

/// The markup of one component, for a server function that returns it
pub fn render_fragment<C: Component>(root: C) -> String {
    let _doc = DocumentGuard;
    let app = mock::mount(root);
    app.html()
}

pub fn render<C: Component>(request: Request, root: C) -> Page {
    let _scope = Scope(CURRENT.with(|c| c.borrow_mut().replace(request)), false);
    build(root)
}

/// Renders the component `make` builds for `request`
pub fn render_with<C: Component>(request: Request, make: impl Fn() -> C) -> Page {
    let _scope = Scope(CURRENT.with(|c| c.borrow_mut().replace(request)), true);
    PREFETCH.with(|p| *p.borrow_mut() = Some(Prefetch::default()));
    let mut page = build(make());
    for _ in 0..6 {
        let open = PREFETCH.with(|p| {
            p.borrow_mut().as_mut().map(|p| std::mem::take(&mut p.open)).unwrap_or_default()
        });
        if open.is_empty() {
            break;
        }
        let answers = answer(open);
        PREFETCH.with(|p| {
            if let Some(p) = p.borrow_mut().as_mut() {
                p.done.extend(answers);
            }
        });
        page = build(make());
    }
    page.prefetched = PREFETCH.with(|p| {
        p.borrow_mut()
            .as_mut()
            .map(|p| {
                std::mem::take(&mut p.done).into_iter().filter_map(|(k, v)| Some((k, v?))).collect()
            })
            .unwrap_or_default()
    });
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{View, head, rt, set_title};

    struct Hello;
    impl Component for Hello {
        fn render(self) -> View {
            let p = rt::element("p");
            let who = request().map(|r| r.url).unwrap_or_default();
            rt::add(p, rt::text(&format!("hi {who} & <you>")));
            set_title("Hello");
            head::meta("description", "a \"page\"");
            head::link("canonical", "/x");
            head::link_with("alternate", "/rss.xml", &[("type", "application/rss+xml")]);
            head::stylesheet("/a.css");
            head::stylesheet("/a.css");
            head::boot("ftl", "/t/pl.ftl");
            p.into()
        }
    }

    #[test]
    fn renders_html_title_and_head_for_the_request() {
        let page = render(
            Request {
                url: "/guilds".into(),
                locale: "en".into(),
                cookies: String::new(),
                headers: Vec::new(),
            },
            Hello,
        );
        assert_eq!(page.html, "<p>hi /guilds &amp; &lt;you&gt;</p>");
        assert_eq!(page.title.as_deref(), Some("Hello"));
        assert!(
            page.head.contains("<meta name=\"description\" content=\"a &quot;page&quot;\">"),
            "{}",
            page.head
        );
        assert!(page.head.contains("<link rel=\"canonical\" href=\"/x\">"));
        let feed = "<link rel=\"alternate\" href=\"/rss.xml\" type=\"application/rss+xml\">";
        assert!(page.head.contains(feed), "{}", page.head);
        assert_eq!(page.head.matches("href=\"/a.css\"").count(), 1, "{}", page.head);
        assert!(
            page.head.contains("data-yawn-boot=\"ftl\"")
                && page.head.contains("href=\"/t/pl.ftl\""),
            "{}",
            page.head
        );
        assert_eq!(request(), None, "the request is only visible during the render");
    }

    struct Replies;
    impl Component for Replies {
        fn render(self) -> View {
            match request().map(|r| r.url).unwrap_or_default().as_str() {
                "/gone" => status(410),
                "/go" => redirect("/target?a=1"),
                "/go-base" => {
                    set_base("/pl");
                    redirect("/target");
                }
                "/headers" => header("x-a", "1"),
                "/go-404" => {
                    redirect("/target");
                    status(404);
                }
                "/go-303" => {
                    redirect("/target");
                    status(303);
                }
                _ => {}
            }
            rt::text("x").into()
        }
    }

    #[test]
    fn the_page_carries_the_status_the_redirect_and_the_headers_of_its_own_render() {
        let page = |url: &str| render(Request { url: url.into(), ..Default::default() }, Replies);
        assert_eq!(page("/").status, None);
        assert_eq!(page("/gone").status, Some(410));
        let go = page("/go");
        assert_eq!((go.status, go.location.as_deref()), (Some(302), Some("/target?a=1")));
        let kept = page("/go-404");
        assert_eq!((kept.status, kept.location.as_deref()), (Some(302), Some("/target")));
        assert_eq!(page("/go-303").status, Some(303));
        let based = page("/go-base");
        assert_eq!(based.location.as_deref(), Some("/pl/target"));
        assert_eq!(page("/headers").headers, [("x-a".to_string(), "1".to_string())]);
        let plain = page("/");
        assert_eq!((plain.status, plain.location, plain.headers.len()), (None, None, 0));
    }

    #[test]
    fn a_redirect_gets_the_base_once_and_leaves_other_addresses_alone() {
        assert_eq!(with_base("/pl", "/a?x=1#t"), "/pl/a?x=1#t");
        assert_eq!(with_base("/pl", "/pl/a"), "/pl/a");
        assert_eq!(with_base("/pl", "/"), "/pl");
        assert_eq!(with_base("/pl", "https://example.com/a"), "https://example.com/a");
        assert_eq!(with_base("/pl", "//cdn.example/a"), "//cdn.example/a");
        assert_eq!(with_base("", "/a"), "/a");
    }

    #[test]
    fn a_tag_of_the_page_leaves_with_the_component_that_asked_for_it() {
        use crate::ui::{mock, signal};
        struct Pages(crate::ui::Sig<u8>);
        impl Component for Pages {
            fn render(self) -> View {
                let at = self.0;
                head::lang("pl");
                head::meta("layout", "l");
                rt::show(
                    move || at.get() == 0,
                    || {
                        head::lang("de");
                        head::meta("description", "first");
                        head::property("og:title", "first");
                        head::stylesheet("/first.css");
                        rt::text("a").into()
                    },
                    || {
                        head::meta("description", "second");
                        rt::text("b").into()
                    },
                )
            }
        }
        struct Root(std::rc::Rc<std::cell::Cell<Option<crate::ui::Sig<u8>>>>);
        impl Component for Root {
            fn render(self) -> View {
                let at = signal(0);
                self.0.set(Some(at));
                Pages(at).render()
            }
        }
        let at = std::rc::Rc::new(std::cell::Cell::new(None));
        let app = mock::mount(Root(at.clone()));
        assert_eq!(app.lang().as_deref(), Some("de"));
        crate::ui::ambient::run(|| at.get().unwrap().set(1));
        let head = app.head_html();
        assert!(!head.contains("first\""), "{head}");
        assert!(head.contains("second") && head.contains("layout"), "{head}");
        assert!(head.contains("/first.css"), "a stylesheet stays loaded: {head}");
        assert_eq!(app.lang().as_deref(), Some("pl"));
    }

    struct Raw;
    impl Component for Raw {
        fn render(self) -> View {
            let d = rt::element("div");
            rt::bind_prop(d, "innerHTML", || "<b>bold</b> text");
            rt::add(d, rt::text("not shown"));
            d.into()
        }
    }

    #[test]
    fn a_raw_html_property_is_written_into_the_page() {
        let page = render(Request::default(), Raw);
        assert_eq!(page.html, "<div><b>bold</b> text</div>");
    }

    #[test]
    fn renders_can_follow_each_other_on_one_thread() {
        let a = render(Request { url: "/a".into(), ..Default::default() }, Hello);
        let b = render(Request { url: "/b".into(), ..Default::default() }, Hello);
        assert!(a.html.contains("/a") && b.html.contains("/b"));
    }

    #[test]
    fn a_panic_during_render_releases_the_runtime_immediately() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        struct Panics(Arc<AtomicBool>);
        impl Component for Panics {
            fn render(self) -> View {
                let flag = Flag(self.0);
                crate::ui::on_cleanup(move || drop(flag));
                panic!("boom");
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let flag = dropped.clone();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _ = render(Request::default(), Panics(flag));
        }));
        assert!(res.is_err());
        assert!(!crate::ui::is_mounted(), "runtime must be cleared on unwind");
        assert!(dropped.load(Ordering::SeqCst), "cleanups must be dropped during unwind");
    }

    #[cfg(feature = "server")]
    mod resources {
        use super::*;
        use crate::data::resource;
        use crate::ui::signal;
        use std::time::{Duration, Instant};

        async fn slow(text: &'static str) -> Option<String> {
            tokio::time::sleep(Duration::from_millis(150)).await;
            Some(text.to_string())
        }

        struct Asks;
        impl Component for Asks {
            fn render(self) -> View {
                let first = resource("a", "/a", || slow("one"));
                let second = resource("b", "/b", || slow("two"));
                let third = resource("c", "/c", || slow("three"));
                // asked only once the first has come in
                let later =
                    resource(if first.get().is_some() { "d" } else { "none" }, "/d", || {
                        slow("four")
                    });
                let p = rt::element("p");
                let all = format!(
                    "{:?}{:?}{:?}{:?}",
                    first.get(),
                    second.get(),
                    third.get(),
                    later.get()
                );
                rt::add(p, rt::text(&all));
                let _ = signal(0);
                p.into()
            }
        }

        #[test]
        fn what_a_page_asks_for_is_answered_at_the_same_time() {
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            let started = Instant::now();
            let page = runtime.block_on(async {
                tokio::task::spawn_blocking(|| render_with(Request::default(), || Asks))
                    .await
                    .unwrap()
            });
            let took = started.elapsed();
            assert!(
                page.html.contains("Some(\"one\")")
                    && page.html.contains("Some(\"two\")")
                    && page.html.contains("Some(\"three\")"),
                "{}",
                page.html
            );
            assert!(
                page.html.contains("Some(\"four\")"),
                "a question asked in the second round is answered too: {}",
                page.html
            );
            // four answers of 150 ms in two rounds: about 300 ms, where one after the other it would be 600
            assert!(took < Duration::from_millis(480), "took {took:?}");
        }

        struct Prefetches;
        impl Component for Prefetches {
            fn render(self) -> View {
                crate::data::prefetch("late", || slow("later"));
                let first = resource("a", "/a", || slow("one"));
                let late =
                    resource(if first.get().is_some() { "late" } else { "none" }, "/l", || {
                        slow("never asked")
                    });
                let p = rt::element("p");
                rt::add(p, rt::text(&format!("{:?}{:?}", first.get(), late.get())));
                p.into()
            }
        }

        #[test]
        fn a_question_prefetched_at_the_top_goes_out_with_the_first_round() {
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            let started = Instant::now();
            let page = runtime.block_on(async {
                tokio::task::spawn_blocking(|| render_with(Request::default(), || Prefetches))
                    .await
                    .unwrap()
            });
            assert!(
                page.html.contains("Some(\"one\")") && page.html.contains("Some(\"later\")"),
                "{}",
                page.html
            );
            assert!(started.elapsed() < Duration::from_millis(250), "took {:?}", started.elapsed());
        }
    }
}
