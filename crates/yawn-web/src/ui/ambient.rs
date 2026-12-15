use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::ptr;
use yawn_reactivity::{Runtime, Scope};

enum RootState {
    Empty,
    Mounted(Box<Runtime>),
    InUse,
}

thread_local! {
    static CURRENT: Cell<*mut Runtime> = const { Cell::new(ptr::null_mut()) };
    static ROOT: RefCell<RootState> = const { RefCell::new(RootState::Empty) };
}

/// Keeps a runtime published as the ambient one
pub struct Entered<'a> {
    prev: *mut Runtime,
    _borrow: PhantomData<&'a mut Runtime>,
}

pub fn enter(rt: &mut Runtime) -> Entered<'_> {
    let prev = CURRENT.with(|c| c.replace(rt as *mut Runtime));
    Entered { prev, _borrow: PhantomData }
}

impl Drop for Entered<'_> {
    fn drop(&mut self) {
        CURRENT.with(|c| c.set(self.prev));
    }
}

/// Whether code is currently running inside the runtime
pub fn is_active() -> bool {
    CURRENT.with(|c| !c.get().is_null())
}

/// Runs `f` with the ambient runtime. Panics when there is none (signals used outside render,
/// effects and event handlers) or when called from inside another `with` closure
#[inline]
#[track_caller]
pub fn with<R>(f: impl FnOnce(&mut Runtime) -> R) -> R {
    let mut taken = take();
    f(taken.runtime())
}

struct Taken(*mut Runtime);

impl Taken {
    fn runtime(&mut self) -> &mut Runtime {
        // SAFETY: the pointer comes from a live `&mut Runtime` in `enter`, whose guard outlives
        // this one, and `CURRENT` is null while `self` lives
        unsafe { &mut *self.0 }
    }
}

impl Drop for Taken {
    #[inline(never)]
    fn drop(&mut self) {
        CURRENT.with(|c| c.set(self.0));
    }
}

#[inline(never)]
#[track_caller]
fn take() -> Taken {
    let ptr = CURRENT.with(|c| c.replace(ptr::null_mut()));
    assert!(
        !ptr.is_null(),
        "yawn: no active runtime. Signals can only be used while rendering a component, in effects, \
         memos and event handlers (and not inside a closure passed to `Sig::update` or `Sig::with`)"
    );
    Taken(ptr)
}

pub(crate) fn install_root(rt: Runtime) {
    ROOT.with(|r| *r.borrow_mut() = RootState::Mounted(Box::new(rt)));
}

pub(crate) fn clear_root() {
    ROOT.with(|r| *r.borrow_mut() = RootState::Empty);
}

/// Whether an application is mounted, so [`run`] has a runtime to enter
pub fn is_mounted() -> bool {
    is_active()
        || ROOT.with(|cell| {
            cell.try_borrow().map(|r| matches!(*r, RootState::Mounted(_))).unwrap_or(false)
        })
}

pub fn runtime_id() -> Option<u32> {
    if is_mounted() { Some(run(|| with(|rt| rt.id()))) } else { None }
}

/// [`run`] for what may outlive the page: a timer, a listener or a request answered after the
/// application was replaced or dropped (a hot reload does that)
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub fn run_if_mounted<R>(f: impl FnOnce() -> R) -> Option<R> {
    if is_mounted() { Some(run(f)) } else { None }
}

struct RunGuard {
    prev: *mut Runtime,
    root: Option<Box<Runtime>>,
}

impl Drop for RunGuard {
    #[inline(never)]
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            CURRENT.with(|c| c.set(self.prev));
            ROOT.with(|cell| *cell.borrow_mut() = RootState::Mounted(root));
        }
    }
}

#[inline(never)]
fn run_begin() -> RunGuard {
    if is_active() {
        return RunGuard { prev: ptr::null_mut(), root: None };
    }
    let mut rt = ROOT.with(|cell| {
        let mut slot = cell.try_borrow_mut().expect("yawn: the runtime is already in use");
        match std::mem::replace(&mut *slot, RootState::InUse) {
            RootState::Mounted(rt) => rt,
            RootState::InUse => panic!("yawn: the runtime is already in use"),
            RootState::Empty => {
                *slot = RootState::Empty;
                panic!("yawn: no app is mounted");
            }
        }
    });
    let prev = CURRENT.with(|c| c.replace(&mut *rt as *mut Runtime));
    RunGuard { prev, root: Some(rt) }
}

/// Runs `f` with the runtime entered: from inside the runtime when already running, otherwise from
/// the installed application runtime
#[inline]
pub fn run<R>(f: impl FnOnce() -> R) -> R {
    let _guard = run_begin();
    f()
}

/// The component, effect or branch whose code is running now: what a handler, timer or answer from
/// the network registered inside it hands to [`run_in_owner`] when it comes back later
pub fn capture_owner() -> Option<Scope> {
    if is_active() { with(|rt| rt.current_scope()) } else { None }
}

struct OwnerGuard {
    saved: Option<(Option<u32>, bool)>,
    _run: RunGuard,
}

impl Drop for OwnerGuard {
    #[inline(never)]
    fn drop(&mut self) {
        if let Some(saved) = self.saved.take() {
            with(|rt| rt.exit_owner(saved));
        }
    }
}

#[inline(never)]
fn run_in_owner_begin(owner: Option<Scope>) -> Option<OwnerGuard> {
    if !is_mounted() {
        return None;
    }
    let run = run_begin();
    match owner {
        None => Some(OwnerGuard { saved: None, _run: run }),
        Some(owner) => {
            let saved = with(|rt| rt.enter_owner(owner))?;
            Some(OwnerGuard { saved: Some(saved), _run: run })
        }
    }
}

/// [`run_if_mounted`] inside `owner`, so the code is part of the component that asked for it: it
/// can start work that ends with it and register cleanups
#[inline]
pub fn run_in_owner<R>(owner: Option<Scope>, f: impl FnOnce() -> R) -> Option<R> {
    let _guard = run_in_owner_begin(owner)?;
    Some(f())
}
