use super::ambient;
use super::signals::{Sig, on_cleanup, signal_always};
use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;
use yawn_reactivity::Scope;

thread_local! {
    static CONTEXT: RefCell<HashMap<TypeId, Vec<(u64, Box<dyn Any>)>>> = RefCell::new(HashMap::new());
    static NEXT: Cell<u64> = const { Cell::new(0) };
}

/// Makes `value` available to [`use_context`] for as long as the component calling this lives
pub fn provide<T: Clone + 'static>(value: T) {
    ambient::with(|rt| rt.provide_context(value.clone()));
    let at = NEXT.with(|n| {
        n.set(n.get() + 1);
        n.get()
    });
    CONTEXT
        .with(|c| c.borrow_mut().entry(TypeId::of::<T>()).or_default().push((at, Box::new(value))));
    on_cleanup(move || {
        CONTEXT.with(|c| {
            if let Some(stack) = c.borrow_mut().get_mut(&TypeId::of::<T>()) {
                stack.retain(|(other, _)| *other != at);
            }
        })
    });
}

/// The value of type `T` the nearest component above provided, if any
pub fn use_context<T: Clone + 'static>() -> Option<T> {
    let active = ambient::is_active();
    if let Some(found) = active.then(|| ambient::with(|rt| rt.context::<T>())).flatten() {
        return Some(found);
    }
    #[cfg(not(target_arch = "wasm32"))]
    if active {
        return None;
    }
    CONTEXT.with(|c| {
        c.borrow()
            .get(&TypeId::of::<T>())
            .and_then(|s| s.last())
            .and_then(|(_, v)| v.downcast_ref::<T>())
            .cloned()
    })
}

#[inline(never)]
fn spawn_guard() -> (Rc<Cell<bool>>, Option<Scope>) {
    let alive = Rc::new(Cell::new(true));
    // an effect that runs again is the same owner, still alive, but the answer to its earlier run is stale
    if ambient::with(|rt| rt.has_owner() && !rt.in_handler()) {
        let alive = alive.clone();
        on_cleanup(move || alive.set(false));
    }
    (alive, ambient::capture_owner())
}

/// Runs `future` in the browser and hands what it returns to `then`, inside the component, effect
/// or event handler that called this
pub fn spawn<T: 'static>(
    future: impl Future<Output = T> + 'static,
    then: impl FnOnce(T) + 'static,
) {
    let (alive, owner) = spawn_guard();
    #[cfg(target_arch = "wasm32")]
    crate::dom::spawn_local(async move {
        let out = future.await;
        if alive.get() {
            ambient::run_in_owner(owner, || then(out));
        }
    });
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (future, then, alive, owner);
    }
}

/// Asks, on the server, for what a [`resource`] further down the page will need, without waiting
/// until the page gets there
pub fn prefetch<F>(name: &str, server: impl FnOnce() -> F)
where
    F: Future<Output = Option<String>> + 'static,
{
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = super::ssr::fetched(name, || Box::pin(server()));
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (name, server);
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Clone)]
pub(crate) enum CacheEntry {
    Text(String),
    #[cfg_attr(not(feature = "json"), allow(dead_code))]
    Value(Rc<dyn Any>, Rc<[u8]>),
}

#[cfg(target_arch = "wasm32")]
impl CacheEntry {
    fn as_text(&self) -> Option<&str> {
        match self {
            CacheEntry::Text(s) => Some(s),
            CacheEntry::Value(_, _) => None,
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Clone)]
enum LiveSig {
    Text(Sig<Option<String>>),
    Entry(Sig<Option<CacheEntry>>),
}

#[cfg(target_arch = "wasm32")]
impl LiveSig {
    fn is_alive(&self) -> bool {
        match self {
            LiveSig::Text(s) => s.is_alive(),
            LiveSig::Entry(s) => s.is_alive(),
        }
    }
}

#[cfg(target_arch = "wasm32")]
type Waiter = (Vec<String>, Rc<RefCell<Option<Box<dyn FnOnce()>>>>);

#[cfg(target_arch = "wasm32")]
type Live = Vec<LiveSig>;

/// How the browser gets a value that has no URL: it calls a server function
#[cfg(target_arch = "wasm32")]
pub(crate) type Fetcher =
    Rc<dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = Option<CacheEntry>>>>>;

#[cfg(target_arch = "wasm32")]
#[cfg_attr(not(feature = "json"), allow(dead_code))]
pub(crate) fn register_fetcher(name: &str, fetcher: Fetcher) {
    FETCHERS.with(|f| f.borrow_mut().insert(name.to_string(), fetcher));
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    static PRELOADED: RefCell<HashMap<String, (Option<Option<CacheEntry>>, i64)>> = RefCell::new(HashMap::new());
    static SNAPSHOT: RefCell<HashMap<String, CacheEntry>> = RefCell::new(HashMap::new());
    static WAITERS: RefCell<Vec<Waiter>> = const { RefCell::new(Vec::new()) };
    static LIVE: RefCell<HashMap<String, Live>> = RefCell::new(HashMap::new());
    static URLS: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    static FETCHERS: RefCell<HashMap<String, Fetcher>> = RefCell::new(HashMap::new());
    static REFRESHING: RefCell<std::collections::HashSet<String>> = RefCell::new(std::collections::HashSet::new());
    static BOOTED: RefCell<std::collections::HashSet<String>> = RefCell::new(std::collections::HashSet::new());
    static ROUTE_PRELOADS: RefCell<HashMap<String, Vec<Box<dyn FnOnce(Option<String>)>>>> = RefCell::new(HashMap::new());
    static INVALIDATION_GEN: Cell<u64> = const { Cell::new(0) };
}

/// The text the page came with, the first time only: after that it lives in `PRELOADED`, where it
/// ages and is invalidated like a download, so coming back to a page doesn't show the first copy
#[cfg(target_arch = "wasm32")]
fn boot_once(name: &str) -> Option<CacheEntry> {
    if BOOTED.with(|b| b.borrow().contains(name)) {
        return None;
    }
    let text = crate::web::boot(name)?;
    BOOTED.with(|b| b.borrow_mut().insert(name.to_string()));
    let entry = CacheEntry::Text(text);
    remember(name, entry.clone());
    Some(entry)
}

#[cfg(target_arch = "wasm32")]
const FRESH_MS: i64 = 3_000;

#[cfg(target_arch = "wasm32")]
thread_local! {
    static PUSHED: Cell<bool> = const { Cell::new(false) };
}

/// Tells the cache that something else (a [`stream`](super::stream::stream_with_state) the server
/// pushes changes through) will call [`invalidate`] whenever the data changes, so a downloaded text
/// stays current until then and not for a few seconds only
pub fn keep_until_invalidated(on: bool) {
    #[cfg(target_arch = "wasm32")]
    PUSHED.with(|p| p.set(on));
    #[cfg(not(target_arch = "wasm32"))]
    let _ = on;
}

#[cfg(target_arch = "wasm32")]
fn current(age: i64) -> bool {
    PUSHED.with(|p| p.get()) || age < FRESH_MS
}

/// Lets go of the signals the mounted resources hold: they belong to a runtime that is going away,
pub(crate) fn forget_live() {
    #[cfg(target_arch = "wasm32")]
    {
        LIVE.with(|l| l.borrow_mut().clear());
        SNAPSHOT.with(|s| {
            PRELOADED.with(|p| {
                let mut pre = p.borrow_mut();
                for (name, entry) in s.borrow().iter() {
                    if !matches!(pre.get(name), Some((Some(Some(_)), _))) {
                        pre.insert(name.clone(), (Some(Some(entry.clone())), 0));
                    }
                }
            });
        });
    }
}

/// Forgets every downloaded text, so the next navigation that needs one fetches it again and waits
/// for it
pub fn invalidate() {
    #[cfg(target_arch = "wasm32")]
    {
        INVALIDATION_GEN.with(|g| g.set(g.get() + 1));
        PRELOADED.with(|p| p.borrow_mut().retain(|_, (state, _)| state.is_none()));
        let shown: Vec<String> = ambient::run_if_mounted(|| {
            LIVE.with(|l| {
                l.borrow()
                    .iter()
                    .filter(|(_, sigs)| sigs.iter().any(|s| s.is_alive()))
                    .map(|(name, _)| name.clone())
                    .collect()
            })
        })
        .unwrap_or_default();
        for name in shown {
            if let Some(url) = URLS.with(|u| u.borrow().get(&name).cloned()) {
                refresh(&name, &url);
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
async fn fetch_entry(url: String) -> Option<CacheEntry> {
    if let Some(name) = url.strip_prefix("fn:") {
        let fetcher = FETCHERS.with(|f| f.borrow().get(name).cloned());
        return match fetcher {
            Some(fetch) => fetch().await,
            None => None,
        };
    }
    let req = crate::dom::FetchRequest {
        url: &url,
        method: "GET",
        headers: &[],
        body: &[],
        timeout_ms: 30000,
    };
    match crate::dom::fetch_bytes(req).await {
        Ok(res) if (200..300).contains(&res.status) => {
            String::from_utf8(res.body).ok().map(CacheEntry::Text)
        }
        _ => None,
    }
}

#[cfg(target_arch = "wasm32")]
fn remember(name: &str, entry: CacheEntry) {
    let at = crate::browser::platform::now_millis();
    SNAPSHOT.with(|s| s.borrow_mut().insert(name.to_string(), entry.clone()));
    PRELOADED.with(|p| p.borrow_mut().insert(name.to_string(), (Some(Some(entry)), at)));
}

#[cfg(target_arch = "wasm32")]
fn cached(name: &str) -> Option<(CacheEntry, i64)> {
    let now = crate::browser::platform::now_millis();
    PRELOADED.with(|p| match p.borrow().get(name) {
        Some((Some(Some(entry)), at)) => Some((entry.clone(), now - at)),
        _ => None,
    })
}

#[cfg(target_arch = "wasm32")]
fn is_loading(name: &str) -> bool {
    PRELOADED.with(|p| matches!(p.borrow().get(name), Some((None, _))))
}

/// Whether any of the texts called `names` is being downloaded for the first time, so a page that
/// reads it has nothing to start from
pub fn loading(names: &[String]) -> bool {
    #[cfg(target_arch = "wasm32")]
    return names.iter().any(|n| is_loading(n));
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = names;
        false
    }
}

#[cfg(target_arch = "wasm32")]
fn settle() {
    let ready: Vec<Waiter> = WAITERS.with(|w| {
        let mut all = w.borrow_mut();
        let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut *all)
            .into_iter()
            .partition(|(names, _)| !names.iter().any(|n| is_loading(n)));
        *all = waiting;
        ready
    });
    for (_, slot) in ready {
        let then = slot.borrow_mut().take();
        if let Some(then) = then {
            ambient::run_if_mounted(|| super::signals::batch(then));
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn publish(name: &str, entry: &CacheEntry) {
    let sigs: Live = LIVE.with(|l| l.borrow().get(name).cloned().unwrap_or_default());
    if sigs.is_empty() {
        return;
    }
    ambient::run_if_mounted(|| {
        super::signals::batch(|| {
            for sig in sigs.iter().filter(|s| s.is_alive()) {
                match sig {
                    LiveSig::Text(s) => {
                        if let Some(text) = entry.as_text()
                            && s.peek().as_deref() != Some(text)
                        {
                            s.try_update(|v| *v = Some(text.to_string()));
                        }
                    }
                    LiveSig::Entry(s) => {
                        s.try_update(|v| *v = Some(entry.clone()));
                    }
                }
            }
        });
        LIVE.with(|l| {
            if let Some(all) = l.borrow_mut().get_mut(name) {
                all.retain(|s| s.is_alive());
            }
        });
    });
}

#[cfg(target_arch = "wasm32")]
fn refresh(name: &str, url: &str) {
    if REFRESHING.with(|r| !r.borrow_mut().insert(name.to_string())) {
        return;
    }
    let (name, url) = (name.to_string(), url.to_string());
    crate::dom::spawn_local(async move {
        let entry = fetch_entry(url).await;
        REFRESHING.with(|r| r.borrow_mut().remove(&name));
        if let Some(entry) = entry {
            remember(&name, entry.clone());
            publish(&name, &entry);
        } else {
            PRELOADED.with(|p| {
                let mut map = p.borrow_mut();
                if matches!(map.get(&name), Some((None, _))) {
                    map.remove(&name);
                }
            });
        }
        settle();
    });
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn preload_url(name: &str, url: &str) {
    if boot_once(name).is_some() {
        return;
    }
    URLS.with(|u| u.borrow_mut().insert(name.to_string(), url.to_string()));
    let now = crate::browser::platform::now_millis();
    let seen =
        PRELOADED.with(|p| p.borrow().get(name).map(|(state, at)| (state.clone(), now - at)));
    match seen {
        Some((None, _)) => return,
        Some((Some(Some(_)), age)) => {
            if !current(age) {
                refresh(name, url);
            }
            return;
        }
        _ => {}
    }
    if REFRESHING.with(|r| r.borrow().contains(name)) {
        PRELOADED.with(|p| p.borrow_mut().insert(name.to_string(), (None, now)));
        return;
    }
    PRELOADED.with(|p| p.borrow_mut().insert(name.to_string(), (None, now)));
    let (name, url) = (name.to_string(), url.to_string());
    crate::dom::spawn_local(async move {
        let entry = fetch_entry(url).await;
        match entry {
            Some(entry) => {
                remember(&name, entry.clone());
                publish(&name, &entry);
            }
            None => {
                let at = crate::browser::platform::now_millis();
                PRELOADED.with(|p| p.borrow_mut().insert(name, (Some(None), at)));
            }
        }
        settle();
    });
}

/// Whether a download that a navigation would have to wait for is still going in the browser: one
/// of a text nothing was kept of
pub fn preloading() -> bool {
    #[cfg(target_arch = "wasm32")]
    return PRELOADED.with(|p| p.borrow().values().any(|(state, _)| state.is_none()));
    #[cfg(not(target_arch = "wasm32"))]
    false
}

/// Calls `then` once none of the texts called `names` is still being downloaded for the first time,
/// or after `timeout_ms` if that takes longer, whichever comes first; at once when none is
pub fn when_loaded(names: &[String], timeout_ms: i32, then: impl FnOnce() + 'static) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (names, timeout_ms);
        then();
    }
    #[cfg(target_arch = "wasm32")]
    {
        if !names.iter().any(|n| is_loading(n)) {
            then();
            return;
        }
        let slot: Rc<RefCell<Option<Box<dyn FnOnce()>>>> =
            Rc::new(RefCell::new(Some(Box::new(then))));
        WAITERS.with(|w| w.borrow_mut().push((names.to_vec(), slot.clone())));
        super::timer::after(timeout_ms, move || {
            let then = slot.borrow_mut().take();
            if let Some(then) = then {
                then();
            }
        });
    }
}

/// Like [`when_loaded`], for everything being downloaded now
pub fn when_preloaded(timeout_ms: i32, then: impl FnOnce() + 'static) {
    #[cfg(target_arch = "wasm32")]
    {
        let names: Vec<String> = PRELOADED.with(|p| {
            p.borrow()
                .iter()
                .filter(|(_, (state, _))| state.is_none())
                .map(|(n, _)| n.clone())
                .collect()
        });
        when_loaded(&names, timeout_ms, then);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = timeout_ms;
        then();
    }
}

#[cfg(target_arch = "wasm32")]
fn encode_query_component(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    /// The lifted values of the last preload answer
    static LIFTED: std::cell::RefCell<std::collections::HashMap<String, String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// The lifted value under `key` that a navigation was answered with
#[cfg(target_arch = "wasm32")]
pub(crate) fn preloaded_lift(key: &str) -> Option<String> {
    LIFTED.with(|l| l.borrow().get(key).cloned())
}

/// Asks `/__yawn/preload` on the server for all loader values `url` will read, seeds the client
/// cache in one round trip, and invokes `then` with any server redirect target. Concurrent calls
/// for the same `url` share one request.
pub fn preload_route(url: &str, then: impl FnOnce(Option<String>) + 'static) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = url;
        then(None);
    }
    #[cfg(target_arch = "wasm32")]
    {
        let key = url.to_string();
        let already = ROUTE_PRELOADS.with(|m| {
            let mut m = m.borrow_mut();
            if let Some(waiters) = m.get_mut(&key) {
                waiters.push(Box::new(then));
                true
            } else {
                m.insert(key.clone(), vec![Box::new(then)]);
                false
            }
        });
        if already {
            return;
        }
        let epoch = INVALIDATION_GEN.with(|g| g.get());
        let now = crate::browser::platform::now_millis();
        let mut endpoint = format!("/__yawn/preload?url={}", encode_query_component(url));
        let have: Vec<String> = PRELOADED.with(|p| {
            p.borrow()
                .iter()
                .filter_map(|(name, (state, at))| {
                    matches!(state, Some(Some(_)))
                        .then(|| current(now - at).then(|| name.clone()))
                        .flatten()
                })
                .collect()
        });
        if !have.is_empty() {
            let joined = encode_query_component(&have.join(","));
            if joined.len() <= 1500 {
                endpoint.push_str("&have=");
                endpoint.push_str(&joined);
            }
        }
        crate::dom::spawn_local(async move {
            let req = crate::dom::FetchRequest {
                url: &endpoint,
                method: "GET",
                headers: &[],
                body: &[],
                timeout_ms: 4000,
            };
            let redirect = match crate::dom::fetch_bytes(req).await {
                Ok(res) if (200..300).contains(&res.status) => {
                    match yawn_bits::from_slice::<(Option<String>, Vec<(String, String)>)>(
                        &res.body,
                    ) {
                        Ok((redirect, entries)) => {
                            if INVALIDATION_GEN.with(|g| g.get()) == epoch {
                                LIFTED.with(|l| l.borrow_mut().clear());
                                for (name, text) in entries {
                                    if let Some(key) = name.strip_prefix(super::ssr::LIFTED) {
                                        LIFTED
                                            .with(|l| l.borrow_mut().insert(key.to_string(), text));
                                        continue;
                                    }
                                    BOOTED.with(|b| b.borrow_mut().insert(name.clone()));
                                    let entry = CacheEntry::Text(text);
                                    remember(&name, entry.clone());
                                    publish(&name, &entry);
                                }
                                settle();
                            }
                            redirect
                        }
                        Err(_) => None,
                    }
                }
                _ => None,
            };
            let waiters = ROUTE_PRELOADS.with(|m| m.borrow_mut().remove(&key)).unwrap_or_default();
            for waiter in waiters {
                waiter(redirect.clone());
            }
        });
    }
}

/// Text the page needs at startup, with `None` until it's there
pub fn resource<F>(name: &str, url: &str, server: impl FnOnce() -> F) -> Sig<Option<String>>
where
    F: Future<Output = Option<String>> + 'static,
{
    #[cfg(not(target_arch = "wasm32"))]
    {
        let text = super::ssr::fetched(name, || Box::pin(server())).flatten();
        if let Some(text) = &text {
            if url.starts_with("fn:") {
                super::head::boot_text(name, text);
            } else {
                super::head::boot(name, url);
            }
        }
        signal_always(text)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = server;
        let boot = boot_once(name);
        let kept = cached(name);
        let booted = boot
            .or_else(|| kept.as_ref().map(|(e, _)| e.clone()))
            .and_then(|e| e.as_text().map(str::to_string));
        let missing = booted.is_none();
        // never carried over a rebuild (see `carry`): resources of one kind share a place in the source
        let out = signal_always(booted);
        URLS.with(|u| u.borrow_mut().insert(name.to_string(), url.to_string()));
        LIVE.with(|l| l.borrow_mut().entry(name.to_string()).or_default().push(LiveSig::Text(out)));
        if kept.as_ref().is_some_and(|(_, age)| !current(*age)) {
            refresh(name, url);
        }
        if missing && !is_loading(name) {
            let (url, name) = (url.to_string(), name.to_string());
            spawn(fetch_entry(url), move |entry| {
                if let Some(entry) = entry {
                    let text = entry.as_text().map(str::to_string);
                    remember(&name, entry);
                    if let Some(text) = text {
                        out.set(Some(text));
                    }
                }
            });
        }
        out
    }
}

/// Like [`resource`], but preserves typed client-side values without re-encoding them through text
#[cfg(target_arch = "wasm32")]
#[cfg_attr(not(feature = "json"), allow(dead_code))]
pub(crate) fn resource_entry(name: &str, url: &str) -> Sig<Option<CacheEntry>> {
    let boot = boot_once(name);
    let kept = cached(name);
    let booted = boot.or_else(|| kept.as_ref().map(|(e, _)| e.clone()));
    let missing = booted.is_none();
    let out = signal_always(booted);
    URLS.with(|u| u.borrow_mut().insert(name.to_string(), url.to_string()));
    LIVE.with(|l| l.borrow_mut().entry(name.to_string()).or_default().push(LiveSig::Entry(out)));
    if kept.as_ref().is_some_and(|(_, age)| !current(*age)) {
        refresh(name, url);
    }
    if missing && !is_loading(name) {
        let (url, name) = (url.to_string(), name.to_string());
        spawn(fetch_entry(url), move |entry| {
            if let Some(entry) = entry {
                remember(&name, entry.clone());
                out.set(Some(entry));
            }
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::mock;
    use crate::ui::rt::Frag;
    use crate::ui::{Component, View};

    struct Page;
    impl Component for Page {
        fn render(self) -> View {
            Frag::new().finish()
        }
    }

    #[test]
    fn spawn_works_from_an_event_handler_that_belongs_to_no_component() {
        let _app = mock::mount(Page);
        crate::ui::run(|| spawn(async {}, |_| {}));
    }

    thread_local! {
        static SEEN: Cell<(u32, bool)> = const { Cell::new((0, false)) };
    }

    struct Button;
    impl Component for Button {
        fn render(self) -> View {
            let mut f = Frag::new();
            let b = crate::ui::rt::element("button");
            crate::ui::rt::listen(b, "click", move |_: crate::ui::Event| {
                spawn(async {}, |_| {});
                let owned = ambient::with(|rt| rt.has_owner() && rt.in_handler());
                SEEN.with(|s| s.set((s.get().0 + 1, owned)));
            });
            crate::ui::rt::add(&mut f, b);
            f.finish()
        }
    }

    #[test]
    fn an_event_handler_runs_inside_the_component_that_registered_it() {
        let app = mock::mount(Button);
        app.dispatch(app.find("button"), "click", crate::ui::Event::default());
        assert_eq!(SEEN.with(|s| s.get()), (1, true));
    }

    #[test]
    fn a_value_provided_by_a_component_is_found_by_what_it_builds_later() {
        struct Parent;
        impl Component for Parent {
            fn render(self) -> View {
                provide(7u32);
                Frag::new().finish()
            }
        }
        let _app = mock::mount(Parent);
        assert_eq!(use_context::<u32>(), Some(7));
    }
}
