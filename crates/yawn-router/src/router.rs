//! The router component, `<Outlet />`, `<Link />` and the hooks.

use crate::history::{BaseHistory, History, default_history, with_base};
use crate::location::Location;
use crate::routes::{Arena, Matched, Routes};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use yawn::data::Source;
use yawn::ui::rt::{self, switch};
use yawn::ui::{self, Children, Component, Event, Memo, Sig, View, memo, on_cleanup, signal};

struct State {
    history: Rc<dyn History>,
    location: Sig<Location>,
    matched: Memo<Matched>,
    arena: Rc<Arena>,
    base: String,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    transitions: bool,
    nav: Cell<u64>,
    /// Ticket of the navigation currently waiting on chunks or data (0 when idle), so the delayed
    /// `pending` indicator only shows if this navigation is still waiting after `PENDING_DELAY_MS`
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    in_flight: Cell<u64>,
    /// Bumped by every delayed prefetch and navigation: a delayed prefetch runs only if it is still the latest.
    /// An immediate prefetch leaves it alone, so a background warm-up cannot cancel the one for a hovered link
    prefetching: Cell<u64>,
    pending: Sig<bool>,
    /// Set while a navigation of ours is applying its change: it already runs in its own transition
    pushing: Rc<Cell<bool>>,
}

#[cfg(target_arch = "wasm32")]
/// A safety net only: the navigation goes on as soon as the data arrives or fails, this is for a request that never answers
const PRELOAD_WAIT_MS: i32 = 15000;
#[cfg(target_arch = "wasm32")]
/// How long a navigation may take before `use_navigating()` turns true: fast transitions never flash a bar
const PENDING_DELAY_MS: i32 = 150;
/// How long the pointer rests on a [`Link`] before its page is prefetched
const PREFETCH_HOVER_MS: i32 = 40;

impl State {
    #[cfg(target_arch = "wasm32")]
    fn plan_preload(
        &self,
        url: &str,
    ) -> (Matched, Location, Vec<(&'static str, Option<PreloadFn>)>, bool) {
        let path_end = url.find(['?', '#']).unwrap_or(url.len());
        let (path, rest) = url.split_at(path_end);
        let stripped = match path.strip_prefix(&self.base) {
            Some(r) if !self.base.is_empty() && r.is_empty() => "/".to_string(),
            Some(r) if !self.base.is_empty() && r.starts_with('/') => r.to_string(),
            _ => path.to_string(),
        };
        let location = Location::parse(&format!("{stripped}{rest}"));
        let target = self.arena.resolve(&location.segments());
        let current = self.matched.peek();
        let mut needed = Vec::new();
        // whether a route about to be built has something only the server can decide
        let mut ask = false;
        for (depth, id) in target.chain.iter().enumerate() {
            let unchanged = current.chain.get(depth) == Some(id) && current.params == target.params;
            if !unchanged {
                let node = &self.arena.nodes[*id];
                needed.push((node.key, node.preload));
                ask |= node.server;
            }
        }
        (target, location, needed, ask)
    }

    #[cfg(target_arch = "wasm32")]
    fn make_target(target: &Matched, location: &Location) -> Target {
        let matched = target.clone();
        Target {
            params: Params(memo(move || matched.clone())),
            query: Query(signal(location.clone())),
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn mark_pending(self: &Rc<Self>, ticket: u64) {
        self.in_flight.set(ticket);
        let st = self.clone();
        let born = ui::runtime_id();
        yawn::task::after(PENDING_DELAY_MS, move || {
            if ui::runtime_id() == born && st.nav.get() == ticket && st.in_flight.get() == ticket {
                st.pending.set(true);
            }
        });
    }

    #[cfg(target_arch = "wasm32")]
    fn preload_for(&self, url: &str) {
        let (target, location, needed, _) = self.plan_preload(url);
        let aimed = Self::make_target(&target, &location);
        let mut any_cold_chunk = false;
        for (key, preload) in needed {
            if yawn::dom::split_ready(key) {
                if let Some(preload) = preload {
                    for source in ui::untracked(|| preload(&aimed)) {
                        source.preload();
                    }
                }
            } else {
                any_cold_chunk = true;
                yawn::dom::split_load(key, || {});
            }
        }
        if any_cold_chunk {
            let full = with_base(&self.base, url);
            yawn::data::preload_route(&full, |_| {});
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn push_with_preload(
        self: &Rc<Self>,
        url: &str,
        ticket: u64,
        on_ready: Option<Box<dyn FnOnce()>>,
    ) {
        let (target, location, needed, ask) = self.plan_preload(url);
        let pending_chunks: Vec<&'static str> = needed
            .iter()
            .filter_map(|&(key, _)| (!yawn::dom::split_ready(key)).then_some(key))
            .collect();
        let on_ready = Rc::new(RefCell::new(on_ready));
        let commit = {
            let (st, url, needed, on_ready) = (self.clone(), url.to_string(), needed, on_ready);
            move |redirect: Option<String>| {
                if st.nav.get() != ticket {
                    return;
                }
                if let Some(to) = redirect {
                    let full = with_base(&st.base, &url);
                    if to != full {
                        st.in_flight.set(0);
                        st.pending.set(false);
                        if to.starts_with('/') && !to.starts_with("//") {
                            let next = match to.strip_prefix(&st.base) {
                                Some(r) if !st.base.is_empty() && r.is_empty() => "/".to_string(),
                                Some(r) if !st.base.is_empty() && r.starts_with('/') => {
                                    r.to_string()
                                }
                                _ => to,
                            };
                            let (h, on_ready) = (st.history.clone(), on_ready.clone());
                            st.go(move || {
                                h.push(&next);
                                if let Some(cb) = on_ready.borrow_mut().take() {
                                    cb();
                                }
                            });
                        } else {
                            yawn::dom::assign_url(&to);
                        }
                        return;
                    }
                }
                let mut list = Vec::new();
                let aimed = State::make_target(&target, &location);
                for &(_, preload) in &needed {
                    if let Some(preload) = preload {
                        for source in ui::untracked(|| preload(&aimed)) {
                            source.preload();
                            list.push(source.name().to_string());
                        }
                    }
                }
                if yawn::data::loading(&list) {
                    let (h, url, moved, on_ready) =
                        (st.history.clone(), url.clone(), st.clone(), on_ready.clone());
                    st.mark_pending(ticket);
                    yawn::data::when_loaded(&list, PRELOAD_WAIT_MS, move || {
                        if moved.nav.get() == ticket {
                            moved.in_flight.set(0);
                            moved.pending.set(false);
                            let on_ready = on_ready.clone();
                            moved.go(move || {
                                h.push(&url);
                                if let Some(cb) = on_ready.borrow_mut().take() {
                                    cb();
                                }
                            });
                        }
                    });
                } else {
                    st.in_flight.set(0);
                    st.pending.set(false);
                    let (h, url, on_ready) = (st.history.clone(), url, on_ready);
                    st.go(move || {
                        h.push(&url);
                        if let Some(cb) = on_ready.borrow_mut().take() {
                            cb();
                        }
                    });
                }
            }
        };
        if pending_chunks.is_empty() && !ask {
            commit(None);
            return;
        }
        self.mark_pending(ticket);
        // Download route chunks and the server's preloaded data bundle in parallel (1 RTT instead of 2).
        let remaining = Rc::new(Cell::new(pending_chunks.len() + 1));
        let redirect: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let commit = Rc::new(RefCell::new(Some(commit)));
        let born = ui::runtime_id();
        {
            let (remaining, redirect, commit) =
                (remaining.clone(), redirect.clone(), commit.clone());
            let full = with_base(&self.base, url);
            yawn::data::preload_route(&full, move |to| {
                if ui::runtime_id() != born {
                    return;
                }
                ui::run(|| {
                    if to.is_some() {
                        *redirect.borrow_mut() = to;
                    }
                    let left = remaining.get() - 1;
                    remaining.set(left);
                    if left == 0
                        && let Some(done) = commit.borrow_mut().take()
                    {
                        done(redirect.borrow_mut().take());
                    }
                });
            });
        }
        for key in pending_chunks {
            let (remaining, redirect, commit) =
                (remaining.clone(), redirect.clone(), commit.clone());
            yawn::dom::split_load(key, move || {
                if ui::runtime_id() != born {
                    return;
                }
                ui::run(|| {
                    let left = remaining.get() - 1;
                    remaining.set(left);
                    if left == 0
                        && let Some(done) = commit.borrow_mut().take()
                    {
                        done(redirect.borrow_mut().take());
                    }
                });
            });
        }
    }

    fn go(&self, f: impl FnOnce() + 'static) {
        let pushing = self.pushing.clone();
        let born = ui::runtime_id();
        let f = move || {
            if ui::runtime_id() != born {
                return;
            }
            pushing.set(true);
            f();
            pushing.set(false);
        };
        #[cfg(target_arch = "wasm32")]
        if self.transitions {
            return yawn::dom::with_view_transition(f);
        }
        f()
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Rc<State>>> = const { RefCell::new(None) };
    /// Index into the matched chain of the next `<Outlet />` to be built
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

#[derive(Clone, Copy)]
struct Depth(usize);

fn state() -> Rc<State> {
    CURRENT.with(|c| c.borrow().clone()).expect("yawn-router: no <Router> above this component")
}

/// Mounts the routes: renders the first matching route (inside its layouts) and follows the URL
pub struct Router {
    /// The route table: from `routes::table()` with folder routing, or built with [`Routes`]
    pub routes: Routes,
}

impl Component for Router {
    fn render(self) -> View {
        render_with(self.routes, default_history())
    }
}

/// [`Router`] with an explicit history, for tests and for embedding
pub fn render_with(routes: Routes, history: Rc<dyn History>) -> View {
    let base = routes.base.clone();
    let transitions = routes.transitions;
    let raw = history.clone();
    let history: Rc<dyn History> =
        if base.is_empty() { history } else { Rc::new(BaseHistory::new(history, &base)) };
    let arena = Rc::new(routes.compile());
    let location = signal(history.current());
    let alive = Rc::new(Cell::new(true));
    let pushing = Rc::new(Cell::new(false));
    {
        let (alive, history, raw, pushing, base_check) =
            (alive.clone(), history.clone(), raw, pushing.clone(), base.clone());
        let h = history.clone();
        h.subscribe(Box::new(move || {
            if alive.get() {
                #[cfg(target_arch = "wasm32")]
                if !pushing.get() && !base_check.is_empty() {
                    let raw_loc = raw.current();
                    let in_base = raw_loc.path == base_check
                        || raw_loc
                            .path
                            .strip_prefix(&base_check)
                            .is_some_and(|r| r.starts_with('/'));
                    if !in_base {
                        yawn::dom::assign_url(&raw_loc.url());
                        return;
                    }
                }
                let now = history.current();
                // changes come from outside the runtime too (back button)
                #[cfg(target_arch = "wasm32")]
                if !pushing.get() {
                    let url = now.url();
                    let asked = CURRENT.with(|c| c.borrow().clone()).filter(|st| {
                        let ask = Cell::new(false);
                        ui::run(|| ask.set(st.plan_preload(&url).3));
                        ask.get()
                    });
                    let full = asked.map(|st| with_base(&st.base, &url));
                    let (alive, born, history) = (alive.clone(), ui::runtime_id(), history.clone());
                    let current = move || {
                        alive.get() && ui::runtime_id() == born && history.current().url() == url
                    };
                    let show = move || {
                        if transitions {
                            yawn::dom::with_view_transition(move || {
                                if current() {
                                    ui::run(|| location.set(now));
                                }
                            });
                        } else if current() {
                            ui::run(|| location.set(now));
                        }
                    };
                    match full {
                        // only the server can say whether this page may show
                        Some(full) => yawn::data::preload_route(&full.clone(), move |to| match to
                            .filter(|to| *to != full)
                        {
                            Some(to) => yawn::dom::assign_url(&to),
                            None => show(),
                        }),
                        None => show(),
                    }
                    return;
                }
                let _ = (&raw, &base_check, &pushing, transitions);
                ui::run(|| location.set(now));
            }
        }));
    }
    let matched = {
        let arena = arena.clone();
        memo(move || arena.resolve(&location.get().segments()))
    };
    let st = Rc::new(State {
        history,
        location,
        matched,
        arena,
        base,
        transitions,
        nav: Cell::new(0),
        in_flight: Cell::new(0),
        prefetching: Cell::new(0),
        pending: signal(false),
        pushing,
    });
    let mine = st.clone();
    let previous = CURRENT.with(|c| c.replace(Some(st)));
    on_cleanup(move || {
        alive.set(false);
        // A router built to replace this one may already be the current one: leave that alone.
        CURRENT.with(|c| {
            let mut c = c.borrow_mut();
            if c.as_ref().is_some_and(|cur| Rc::ptr_eq(cur, &mine)) {
                *c = previous;
            }
        });
    });
    #[cfg(not(target_arch = "wasm32"))]
    {
        // the server: what the matched routes need is asked for before any of them is built
        let chain = ui::untracked(st_matched_chain);
        let arena = state().arena.clone();
        yawn::ui::ssr::set_base(&state().base);
        if chain.last().is_none_or(|id| arena.nodes[*id].missing) {
            yawn::ui::ssr::status(404);
        }
        if let Some(node) = chain.last().map(|id| &arena.nodes[*id])
            && !node.missing
            // a parameter matches every missing file too
            && !(node.ends_in_a_parameter() && names_a_file(&state().location.get().path))
        {
            yawn::ui::ssr::routed();
        }
        let keys: Vec<&str> = chain.iter().map(|id| arena.nodes[*id].key).collect();
        yawn::ui::head::meta("yawn-routes", &keys.join("|"));
        let aimed = Target { params: Params(state().matched), query: Query(state().location) };
        for id in chain {
            if let Some(preload) = arena.nodes[id].preload {
                for source in ui::untracked(|| preload(&aimed)) {
                    source.prefetch();
                }
            }
        }
    }
    let prev_depth = DEPTH.replace(0);
    let view = outlet(0);
    DEPTH.set(prev_depth);
    view
}

/// Whether the last segment of `path` is a hidden file or ends like a file a browser or a crawler
/// asks for
#[cfg(not(target_arch = "wasm32"))]
fn names_a_file(path: &str) -> bool {
    const EXTENSIONS: [&str; 31] = [
        "avif",
        "br",
        "css",
        "gif",
        "gz",
        "html",
        "ico",
        "jpeg",
        "jpg",
        "js",
        "json",
        "map",
        "mjs",
        "mp3",
        "mp4",
        "ogg",
        "otf",
        "pdf",
        "php",
        "png",
        "svg",
        "ttf",
        "txt",
        "wasm",
        "webm",
        "webmanifest",
        "webp",
        "woff",
        "woff2",
        "xml",
        "zip",
    ];
    let last = path.rsplit('/').next().unwrap_or_default();
    last.starts_with('.')
        || last
            .rsplit_once('.')
            .is_some_and(|(_, ext)| EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

#[cfg(not(target_arch = "wasm32"))]
fn st_matched_chain() -> Vec<usize> {
    state().matched.get().chain.clone()
}

fn outlet(depth: usize) -> View {
    let st = state();
    let key = st.clone();
    let lifts = yawn::taint::LiftScope::new();
    let scope = lifts.clone();
    let built = Cell::new(None);
    switch(
        move || (key.matched.get().chain.get(depth).copied(), scope.version()),
        move |(id, _)| match id {
            None => View::empty(),
            Some(id) => {
                let node = &st.arena.nodes[id];
                let (key, entry) = (node.key, node.entry);
                if built.replace(Some(id)) != Some(id) {
                    lifts.forget();
                }
                yawn::context::provide(Depth(depth + 1));
                yawn::context::provide(lifts.clone());
                let before = DEPTH.replace(depth + 1);
                let view = crate::routes::gated(key, entry);
                DEPTH.set(before);
                view
            }
        },
    )
}

/// Where a layout shows the route below it
#[derive(Default)]
pub struct Outlet {}

impl Component for Outlet {
    fn render(self) -> View {
        outlet(yawn::context::use_context::<Depth>().map_or_else(|| DEPTH.get(), |d| d.0))
    }
}

/// A link that navigates without loading the page. It also prefetches what the page reads: after
/// the pointer rests on it for a moment, and at once on press or touch
pub struct Link {
    /// Where it goes: `/users/3`, `/about?x=1`, or an outside URL
    pub href: String,
    /// What the link shows
    pub children: Children,
}

fn trimmed(path: &str) -> &str {
    let t = path.trim_end_matches('/');
    if t.is_empty() { "/" } else { t }
}

impl Component for Link {
    fn render(self) -> View {
        let Link { href, children } = self;
        let a = rt::element("a");
        rt::attr(a, "href", &with_base(&state().base, &href));
        if href.starts_with('/') && !href.starts_with("//") {
            let nav = use_navigate();
            let location = use_location();
            let target = href.clone();
            let hover = target.clone();
            rt::listen(a, "mouseenter", move |_: Event| {
                nav.prefetch(&hover, Some(PREFETCH_HOVER_MS))
            });
            let press = target.clone();
            rt::listen(a, "mousedown", move |_: Event| nav.prefetch(&press, None));
            let touch = target.clone();
            rt::listen(a, "touchstart", move |_: Event| nav.prefetch(&touch, None));
            rt::listen(a, "click", move |e: Event| {
                if e.modified {
                    return;
                }
                e.prevent_default();
                nav.push(&target);
            });
            let own = Location::parse(&href).path;
            rt::bind_class(a, "active", move || trimmed(&location.get().path) == trimmed(&own));
        }
        rt::add(a, children.view());
        View::One(a)
    }
}

/// Moves around: the handle [`use_navigate`] returns
#[derive(Clone, Copy)]
pub struct Navigator;

impl Navigator {
    /// Goes to `url` (`/users/3?tab=posts`, or a [`Url`](yawn::url::Url)) and adds a history entry
    pub fn push(&self, url: impl AsRef<str>) {
        self.push_internal(url.as_ref(), None);
    }

    /// Like [`push`](Self::push), calling `on_ready` right after the target route commits (once its
    /// chunk and preloaded data are in place). Useful for holding a splash screen until the new
    /// view is actually drawn.
    pub fn push_then(&self, url: impl AsRef<str>, on_ready: impl FnOnce() + 'static) {
        self.push_internal(url.as_ref(), Some(Box::new(on_ready)));
    }

    fn push_internal(&self, url: &str, on_ready: Option<Box<dyn FnOnce()>>) {
        let st = state();
        let ticket = st.nav.get() + 1;
        st.nav.set(ticket);
        st.in_flight.set(0);
        st.prefetching.set(st.prefetching.get() + 1);
        st.pending.set(false);
        #[cfg(target_arch = "wasm32")]
        {
            st.push_with_preload(url, ticket, on_ready);
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (h, url) = (st.history.clone(), url.to_string());
            st.go(move || {
                h.push(&url);
                if let Some(cb) = on_ready {
                    cb();
                }
            });
        }
    }

    /// Starts downloading what the page at `url` will read, without going there: for a link that is
    /// hovered or touched, so the data is already on its way when it is clicked.
    ///
    /// With `Some(ms)` it waits that long first and gives up if another delayed prefetch or a navigation
    /// came in the meantime, so only the last of a quick run of calls (the pointer passing over a
    /// list of links) reaches the server
    pub fn prefetch(&self, url: impl AsRef<str>, delay_ms: Option<i32>) {
        let url = url.as_ref();
        #[cfg(target_arch = "wasm32")]
        let st = state();
        #[cfg(target_arch = "wasm32")]
        match delay_ms {
            None => {
                st.preload_for(url);
            }
            Some(ms) => {
                let ticket = st.prefetching.get() + 1;
                st.prefetching.set(ticket);
                let (url, moved) = (url.to_string(), st.clone());
                yawn::task::after(ms, move || {
                    if moved.prefetching.get() == ticket {
                        moved.preload_for(&url);
                    }
                });
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = (url, delay_ms);
    }

    /// Goes to `url` in place of the current history entry
    pub fn replace(&self, url: impl AsRef<str>) {
        state().history.replace(url.as_ref());
    }

    /// Goes one entry back in the history, like the browser's back button
    pub fn back(&self) {
        state().history.back();
    }

    /// Goes one entry forward in the history
    pub fn forward(&self) {
        state().history.forward();
    }
}

/// The [`Navigator`]: `use_navigate().push("/users/3")`. Panics outside a [`Router`]
pub fn use_navigate() -> Navigator {
    // fail here, where the mistake is, and not later inside an event handler
    drop(state());
    Navigator
}

/// The current location; reading it in a view or effect follows navigation
#[derive(Clone, Copy)]
pub struct LocationHandle(Sig<Location>);

impl LocationHandle {
    /// The current location (path, query, hash)
    pub fn get(&self) -> Location {
        self.0.get()
    }
}

/// The current [`Location`] of the router above this component, as a reactive handle. Panics
/// outside a [`Router`]
pub fn use_location() -> LocationHandle {
    LocationHandle(state().location)
}

/// Path parameters of the matched routes (`:id`, `*rest`)
#[derive(Clone, Copy)]
pub struct Params(Memo<Matched>);

/// The address a route is being built for, as its `preload` sees it: the path parameters and the
/// query string
pub struct Target {
    /// The path parameters of the matched routes
    pub params: Params,
    /// The query string
    pub query: Query,
}

/// What a route's `preload` is: given the address it's being built for, the data it will read
pub type PreloadFn = fn(&Target) -> Vec<Source>;

impl Params {
    /// Value of the path parameter `name` (`:id` in `/users/:id`, or the name of a `*splat`),
    /// percent-decoded
    pub fn get(&self, name: &str) -> String {
        self.find(name).unwrap_or_default()
    }

    /// Like [`get`](Self::get), but `None` when the matched routes have no such parameter
    pub fn find(&self, name: &str) -> Option<String> {
        self.0.get().params.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    }

    /// All the parameters, in the order of the address (a layout's before its page's), to take
    /// apart: `let (id, module) = use_params().values();`
    pub fn values<T: FromParams>(&self) -> T {
        T::from_params(self.0.get().params.iter().map(|(_, v)| v.clone()).collect())
    }

    /// Several parameters at once, to take apart: `let [id, module] = use_params().take(["id",
    /// "module"]);`
    pub fn take<const N: usize>(&self, names: [&str; N]) -> [String; N] {
        names.map(|name| self.get(name))
    }
}

/// A tuple of texts that [`Params::values`] can fill, from one to six
pub trait FromParams {
    #[doc(hidden)]
    fn from_params(values: Vec<String>) -> Self;
}

macro_rules! from_params {
    ($($name:ident),+) => {
        impl FromParams for ($(from_params!(@text $name),)+) {
            fn from_params(values: Vec<String>) -> Self {
                let mut values = values.into_iter();
                ($({ let $name = values.next().unwrap_or_default(); $name },)+)
            }
        }
    };
    (@text $name:ident) => { String };
}

from_params!(a);
from_params!(a, b);
from_params!(a, b, c);
from_params!(a, b, c, d);
from_params!(a, b, c, d, e);
from_params!(a, b, c, d, e, f);

/// Path parameters of the routes that match now: `use_params().get("id")` is the text,
/// `.find("id")` an `Option` of it. Panics outside a [`Router`]
pub fn use_params() -> Params {
    Params(state().matched)
}

/// Whether a navigation is waiting for the data of the page it goes to (a progress bar can show
/// it). Panics outside a [`Router`]
pub fn use_navigating() -> Sig<bool> {
    state().pending
}

/// Query string parameters (`?tab=posts`); reading follows navigation
#[derive(Clone, Copy)]
pub struct Query(Sig<Location>);

impl Query {
    /// Value of the first `name=` in the query string, percent-decoded, or `None`
    pub fn get(&self, name: &str) -> Option<String> {
        self.0.get().query_param(name)
    }
}

/// Query string parameters of the current URL: `use_query().get("tab")`. Panics outside a
/// [`Router`]
pub fn use_query() -> Query {
    Query(state().location)
}
