use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_arch = "wasm32")]
mod bind {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen(inline_js = r#"
const fns = Object.create(null);
const cleanups = [];
const refs = [];
const spare = [];
const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
function keep(v) {
  if (spare.length) {
    const i = spare.pop();
    refs[i] = v;
    return i;
  }
  refs.push(v);
  return refs.length - 1;
}
function parse(args, els) {
  return JSON.parse(args, (k, v) => {
    if (v !== null && typeof v === 'object') {
      if ('$el' in v) return els[v.$el];
      if ('$ref' in v) return v.$ref < 0 ? undefined : refs[v.$ref];
    }
    return v;
  });
}
function finish(v, mode) {
  if (mode === 1) return v === undefined ? '-1' : String(keep(v));
  if (typeof v === 'function') {
    cleanups.push(v);
    return '{"$fn":' + (cleanups.length - 1) + '}';
  }
  return v === undefined ? '' : (JSON.stringify(v) ?? '');
}
function fail(e) {
  return '\u0000' + ((e && e.message) || String(e));
}
export function jsRegister(key, params, body, isAsync) {
  try {
    fns[key] = new (isAsync ? AsyncFunction : Function)('el', 'event', ...(params ? params.split(',') : []), body);
  } catch (e) {
    fns[key] = () => { throw e; };
  }
}
export function jsCall(key, el, event, args, els, mode) {
  try {
    return finish(fns[key](el, event, ...parse(args, els)), mode);
  } catch (e) {
    return fail(e);
  }
}
export function jsCallAsync(key, el, event, args, els, mode, done) {
  try {
    Promise.resolve(fns[key](el, event, ...parse(args, els))).then(v => done(finish(v, mode)), e => done(fail(e)));
  } catch (e) {
    done(fail(e));
  }
}
export function jsMount(key, el, args, els) {
  try {
    const v = fns[key](el, undefined, ...parse(args, els));
    if (typeof v === 'function') {
      cleanups.push(v);
      return cleanups.length - 1;
    }
  } catch (e) {
    console.error('js block failed', e);
  }
  return -1;
}
export function jsUnmount(handle) {
  const f = cleanups[handle];
  cleanups[handle] = null;
  if (f) {
    try { f(); } catch (e) { console.error('js cleanup failed', e); }
  }
}
export function jsGet(id) {
  try {
    const v = refs[id];
    return v === undefined ? '' : (JSON.stringify(v) ?? '');
  } catch (e) {
    return fail(e);
  }
}
export function jsRelease(id) {
  refs[id] = undefined;
  spare.push(id);
}
export function jsWarn(message) {
  console.error(message);
}
"#)]
    extern "C" {
        #[wasm_bindgen(js_name = jsRegister)]
        pub fn register(key: &str, params: &str, body: &str, is_async: bool);
        #[wasm_bindgen(js_name = jsCall)]
        pub fn call(
            key: &str,
            el: &JsValue,
            event: &JsValue,
            args: &str,
            els: Vec<JsValue>,
            mode: i32,
        ) -> String;
        #[wasm_bindgen(js_name = jsCallAsync)]
        pub fn call_async(
            key: &str,
            el: &JsValue,
            event: &JsValue,
            args: &str,
            els: Vec<JsValue>,
            mode: i32,
            done: &JsValue,
        );
        #[wasm_bindgen(js_name = jsMount)]
        pub fn mount(key: &str, el: &JsValue, args: &str, els: Vec<JsValue>) -> i32;
        #[wasm_bindgen(js_name = jsUnmount)]
        pub fn unmount(handle: i32);
        #[wasm_bindgen(js_name = jsGet)]
        pub fn get(id: i32) -> String;
        #[wasm_bindgen(js_name = jsRelease)]
        pub fn release(id: i32);
        #[wasm_bindgen(js_name = jsWarn)]
        pub fn warn(message: &str);
    }
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    static EVENT: std::cell::RefCell<wasm_bindgen::JsValue> =
        const { std::cell::RefCell::new(wasm_bindgen::JsValue::UNDEFINED) };
}

/// Makes the browser event the one `js { }` blocks started by the handler see as `event`
#[cfg(target_arch = "wasm32")]
pub(crate) fn with_event<R>(event: wasm_bindgen::JsValue, f: impl FnOnce() -> R) -> R {
    let before = EVENT.with(|e| e.replace(event));
    let out = f();
    EVENT.with(|e| *e.borrow_mut() = before);
    out
}

/// One `js { }` block of an `.rsx` file, made by the compiler. The JavaScript is compiled once,
/// the first time the block runs.
pub struct Block {
    key: &'static str,
    params: &'static str,
    body: &'static str,
    is_async: bool,
    ready: AtomicBool,
}

impl Block {
    pub const fn new(
        key: &'static str,
        params: &'static str,
        body: &'static str,
        is_async: bool,
    ) -> Block {
        Block { key, params, body, is_async, ready: AtomicBool::new(false) }
    }

    #[cfg(target_arch = "wasm32")]
    fn ensure(&self) {
        if !self.ready.swap(true, Ordering::Relaxed) {
            bind::register(self.key, self.params, self.body, self.is_async);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn ensure(&self) {
        let _ = (self.key, self.params, self.body, self.is_async);
        self.ready.store(true, Ordering::Relaxed);
    }
}

/// Why a `js { }` block gave no value: it threw, or returned something of another type
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsError(String);

impl JsError {
    pub fn message(&self) -> &str {
        &self.0
    }

    fn waiting() -> JsError {
        JsError("an element the block uses is not on the page yet".into())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn server() -> JsError {
        JsError("js blocks run in the browser".into())
    }
}

impl std::fmt::Display for JsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for JsError {}

/// The arguments of a block on their way to it: JSON, and the elements it refers to
#[derive(Default)]
pub struct JsOut {
    json: String,
    nodes: Vec<crate::ui::NodeId>,
}

impl JsOut {
    pub fn push(&mut self, c: char) {
        self.json.push(c);
    }

    pub fn push_str(&mut self, s: &str) {
        self.json.push_str(s);
    }

    /// An element of the page: the block gets the DOM node
    pub fn node(&mut self, node: crate::ui::NodeId) {
        self.json.push_str(&format!("{{\"$el\":{}}}", self.nodes.len()));
        self.nodes.push(node);
    }
}

/// A Rust value a `js { }` block can take: it reaches the block as JSON, or as a DOM node
pub trait ToJs {
    fn to_js(&self, out: &mut JsOut);

    /// `false` while the value isn't there yet, such as a [`NodeRef`](crate::ui::NodeRef) whose
    /// element isn't built: a block waits until all of its arguments are ready
    fn ready(&self) -> bool {
        true
    }
}

/// What a `js { }` block can give back to Rust
pub trait FromJs: Sized {
    /// Keeps the value in JavaScript and hands Rust a [`JsRef`] to it, instead of converting it
    const BY_REF: bool = false;

    fn parse(json: &mut Json) -> Option<Self>;

    fn from_js(text: &str) -> Option<Self> {
        let mut json = Json { s: text, i: 0 };
        let value = Self::parse(&mut json)?;
        json.skip_ws();
        (json.i == text.len()).then_some(value)
    }
}

#[cfg(target_arch = "wasm32")]
fn encode(args: &[&dyn ToJs]) -> JsOut {
    let mut out = JsOut::default();
    out.push('[');
    for (i, a) in args.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        a.to_js(&mut out);
    }
    out.push(']');
    out
}

#[cfg(target_arch = "wasm32")]
fn elements(nodes: &[crate::ui::NodeId]) -> Vec<wasm_bindgen::JsValue> {
    nodes
        .iter()
        .map(|n| crate::ui::rt::with_backend(|b| b.js_value(*n)).unwrap_or_default())
        .collect()
}

/// Asks every argument, so that an effect follows all the elements it waits for
#[allow(clippy::unnecessary_fold)]
fn ready(args: &[&dyn ToJs]) -> bool {
    args.iter().fold(true, |all, a| a.ready() && all)
}

#[cfg(target_arch = "wasm32")]
fn decode<T: FromJs>(out: &str) -> Result<T, JsError> {
    if let Some(message) = out.strip_prefix('\u{0}') {
        return Err(JsError(message.to_string()));
    }
    if out.is_empty() {
        return T::from_js("").ok_or_else(|| JsError("the block returned nothing".into()));
    }
    T::from_js(out).ok_or_else(|| {
        JsError(format!("the block returned {out}, which is not the type it is used as"))
    })
}

fn report(error: &JsError) {
    #[cfg(target_arch = "wasm32")]
    bind::warn(&format!("js block failed: {error}"));
    #[cfg(not(target_arch = "wasm32"))]
    let _ = error;
}

fn run<T: FromJs>(block: &'static Block, args: &[&dyn ToJs]) -> Result<T, JsError> {
    block.ensure();
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsValue;
        let sent = encode(args);
        let out = bind::call(
            block.key,
            &JsValue::UNDEFINED,
            &JsValue::UNDEFINED,
            &sent.json,
            elements(&sent.nodes),
            i32::from(T::BY_REF),
        );
        decode(&out)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = args;
        Err(JsError::server())
    }
}

/// A `js { }` block used as a value: runs it and takes what it returns. A block that fails or
/// returns something of another type gives the default and logs to the console.
pub fn eval<T: FromJs + Default>(block: &'static Block, args: &[&dyn ToJs]) -> T {
    if !ready(args) {
        return T::default();
    }
    run(block, args).unwrap_or_else(|e| {
        report(&e);
        T::default()
    })
}

/// `js { }?`: the same, but a failure comes back as an error
pub fn try_eval<T: FromJs>(block: &'static Block, args: &[&dyn ToJs]) -> Result<T, JsError> {
    if !ready(args) {
        return Err(JsError::waiting());
    }
    run(block, args)
}

#[cfg(target_arch = "wasm32")]
struct Settled {
    out: Option<String>,
    waker: Option<std::task::Waker>,
}

#[cfg(target_arch = "wasm32")]
struct Pending(Rc<std::cell::RefCell<Settled>>);

#[cfg(target_arch = "wasm32")]
impl std::future::Future for Pending {
    type Output = String;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<String> {
        let mut state = self.0.borrow_mut();
        match state.out.take() {
            Some(out) => std::task::Poll::Ready(out),
            None => {
                state.waker = Some(cx.waker().clone());
                std::task::Poll::Pending
            }
        }
    }
}

async fn run_async<T: FromJs>(block: &'static Block, args: &[&dyn ToJs]) -> Result<T, JsError> {
    if !ready(args) {
        return Err(JsError::waiting());
    }
    block.ensure();
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsValue;
        use wasm_bindgen::prelude::Closure;
        let sent = encode(args);
        let state = Rc::new(std::cell::RefCell::new(Settled { out: None, waker: None }));
        let settle = state.clone();
        let done = Closure::once_into_js(move |text: String| {
            let mut s = settle.borrow_mut();
            s.out = Some(text);
            if let Some(w) = s.waker.take() {
                w.wake();
            }
        });
        bind::call_async(
            block.key,
            &JsValue::UNDEFINED,
            &JsValue::UNDEFINED,
            &sent.json,
            elements(&sent.nodes),
            i32::from(T::BY_REF),
            &done,
        );
        decode(&Pending(state).await)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = args;
        Err(JsError::server())
    }
}

/// `js { }.await`: a block that awaits. It gives the default when it fails, like [`eval`].
pub async fn eval_async<T: FromJs + Default>(block: &'static Block, args: &[&dyn ToJs]) -> T {
    match run_async(block, args).await {
        Ok(v) => v,
        Err(e) => {
            report(&e);
            T::default()
        }
    }
}

/// `js { }.await?`: the same, with a failure as an error
pub async fn try_eval_async<T: FromJs>(
    block: &'static Block,
    args: &[&dyn ToJs],
) -> Result<T, JsError> {
    run_async(block, args).await
}

/// `on:event=js { }`: runs the block for an event of the element
pub fn event(block: &'static Block, node: crate::ui::NodeId, args: &[&dyn ToJs]) {
    if !ready(args) {
        return;
    }
    block.ensure();
    #[cfg(target_arch = "wasm32")]
    {
        let el = crate::ui::rt::with_backend(|b| b.js_value(node)).unwrap_or_default();
        let ev = EVENT.with(|e| e.borrow().clone());
        let sent = encode(args);
        let out = bind::call(block.key, &el, &ev, &sent.json, elements(&sent.nodes), 0);
        if let Some(message) = out.strip_prefix('\u{0}') {
            report(&JsError(message.to_string()));
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (node, args);
}

/// `on:mount=js { }`: runs the block once the element is on the page. A function it returns runs
/// when the element goes away.
pub fn mount(block: &'static Block, node: crate::ui::NodeId, args: &[&dyn ToJs]) {
    if !ready(args) {
        return;
    }
    block.ensure();
    #[cfg(target_arch = "wasm32")]
    {
        const PENDING: i32 = -2;
        const GONE: i32 = -3;
        let sent = encode(args);
        let handle = Rc::new(Cell::new(PENDING));
        let started = handle.clone();
        crate::task::after(0, move || {
            if started.get() == GONE {
                return;
            }
            let el = crate::ui::rt::with_backend(|b| b.js_value(node)).unwrap_or_default();
            started.set(bind::mount(block.key, &el, &sent.json, elements(&sent.nodes)));
        });
        crate::ui::on_cleanup(move || match handle.get() {
            PENDING => handle.set(GONE),
            h if h >= 0 => bind::unmount(h),
            _ => {}
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (node, args);
}

/// What a block returned that is a JavaScript function: it runs when the owner of the value (the
/// component, or the effect that made it) goes away, or when you call [`run`](Self::run)
#[derive(Default)]
pub struct JsCleanup(Rc<Cell<i32>>);

impl JsCleanup {
    /// Runs the function now. A second call does nothing.
    pub fn run(&self) {
        let handle = self.0.replace(-1);
        #[cfg(target_arch = "wasm32")]
        if handle >= 0 {
            bind::unmount(handle);
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = handle;
    }
}

impl FromJs for JsCleanup {
    fn parse(json: &mut Json) -> Option<Self> {
        if !(json.eat("{") && json.eat("\"$fn\"") && json.eat(":")) {
            return None;
        }
        let handle = json.number()? as i32;
        if !json.eat("}") {
            return None;
        }
        let cleanup = JsCleanup(Rc::new(Cell::new(handle)));
        let own = JsCleanup(cleanup.0.clone());
        crate::ui::on_cleanup(move || own.run());
        Some(cleanup)
    }

    fn from_js(text: &str) -> Option<Self> {
        if text.trim().is_empty() {
            return Some(JsCleanup::default());
        }
        let mut json = Json { s: text, i: 0 };
        Self::parse(&mut json)
    }
}

struct Slot(i32);

impl Drop for Slot {
    fn drop(&mut self) {
        #[cfg(target_arch = "wasm32")]
        if self.0 >= 0 {
            bind::release(self.0);
        }
    }
}

/// A value that stays in JavaScript: a DOM node, a `Map`, a class instance, a function, anything.
/// Rust keeps this handle, passes it to other `js { }` blocks (where it is the very same object)
/// and reads it with [`get`](Self::get) when it needs a Rust value. The JavaScript value is
/// released when the last clone is dropped.
#[derive(Clone)]
pub struct JsRef(Rc<Slot>);

impl PartialEq for JsRef {
    fn eq(&self, other: &JsRef) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Default for JsRef {
    fn default() -> JsRef {
        JsRef(Rc::new(Slot(-1)))
    }
}

impl JsRef {
    /// Converts the value to a Rust type by its JSON form; `None` when it doesn't fit
    pub fn get<T: FromJs>(&self) -> Option<T> {
        #[cfg(target_arch = "wasm32")]
        {
            let out = bind::get(self.0.0);
            if out.starts_with('\u{0}') {
                return None;
            }
            T::from_js(&out)
        }
        #[cfg(not(target_arch = "wasm32"))]
        None
    }
}

impl FromJs for JsRef {
    const BY_REF: bool = true;

    fn parse(json: &mut Json) -> Option<Self> {
        Some(JsRef(Rc::new(Slot(json.number()? as i32))))
    }
}

impl ToJs for JsRef {
    fn to_js(&self, out: &mut JsOut) {
        out.push_str(&format!("{{\"$ref\":{}}}", self.0.0));
    }
}

/// A reader of the JSON text a block returned
pub struct Json<'a> {
    s: &'a str,
    i: usize,
}

impl Json<'_> {
    fn skip_ws(&mut self) {
        while self.s[self.i..].starts_with(|c: char| c.is_ascii_whitespace()) {
            self.i += 1;
        }
    }

    fn eat(&mut self, text: &str) -> bool {
        self.skip_ws();
        let found = self.s[self.i..].starts_with(text);
        if found {
            self.i += text.len();
        }
        found
    }

    fn number(&mut self) -> Option<f64> {
        self.skip_ws();
        let rest = &self.s[self.i..];
        let end = rest
            .find(|c: char| !(c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E')))
            .unwrap_or(rest.len());
        let n = rest[..end].parse().ok()?;
        self.i += end;
        Some(n)
    }

    fn string(&mut self) -> Option<String> {
        if !self.eat("\"") {
            return None;
        }
        let mut out = String::new();
        let mut chars = self.s[self.i..].char_indices();
        while let Some((at, c)) = chars.next() {
            match c {
                '"' => {
                    self.i += at + 1;
                    return Some(out);
                }
                '\\' => match chars.next()?.1 {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'u' => {
                        let unit = |chars: &mut std::str::CharIndices| -> Option<u32> {
                            let hex: String = chars.by_ref().take(4).map(|(_, c)| c).collect();
                            u32::from_str_radix(&hex, 16).ok()
                        };
                        let high = unit(&mut chars)?;
                        let code = if (0xd800..0xdc00).contains(&high) {
                            chars.next().filter(|(_, c)| *c == '\\')?;
                            chars.next().filter(|(_, c)| *c == 'u')?;
                            let low = unit(&mut chars)?;
                            0x10000 + ((high - 0xd800) << 10) + (low.checked_sub(0xdc00)?)
                        } else {
                            high
                        };
                        out.push(char::from_u32(code)?);
                    }
                    other => out.push(other),
                },
                c => out.push(c),
            }
        }
        None
    }
}

impl FromJs for () {
    fn parse(_: &mut Json) -> Option<Self> {
        Some(())
    }

    fn from_js(_: &str) -> Option<Self> {
        Some(())
    }
}

impl FromJs for bool {
    fn parse(json: &mut Json) -> Option<Self> {
        if json.eat("true") {
            Some(true)
        } else if json.eat("false") {
            Some(false)
        } else {
            None
        }
    }
}

impl FromJs for String {
    fn parse(json: &mut Json) -> Option<Self> {
        json.string()
    }
}

macro_rules! from_js_number {
    ($($t:ty),*) => {$(
        impl FromJs for $t {
            fn parse(json: &mut Json) -> Option<Self> {
                let n = json.number()?;
                #[allow(clippy::float_cmp, trivial_numeric_casts)]
                let ok = n.fract() == 0.0 || !stringify!($t).starts_with(['i', 'u']);
                ok.then_some(n as $t)
            }
        }
        impl ToJs for $t {
            fn to_js(&self, out: &mut JsOut) {
                #[allow(clippy::float_cmp, trivial_numeric_casts)]
                if (*self as f64).is_finite() {
                    out.push_str(&self.to_string());
                } else {
                    out.push_str("null");
                }
            }
        }
    )*};
}

from_js_number!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize, f32, f64);

impl<T: FromJs> FromJs for Option<T> {
    fn parse(json: &mut Json) -> Option<Self> {
        if json.eat("null") { Some(None) } else { T::parse(json).map(Some) }
    }

    fn from_js(text: &str) -> Option<Self> {
        if text.trim().is_empty() {
            return Some(None);
        }
        let mut json = Json { s: text, i: 0 };
        let value = Self::parse(&mut json)?;
        json.skip_ws();
        (json.i == text.len()).then_some(value)
    }
}

impl<T: FromJs> FromJs for Vec<T> {
    fn parse(json: &mut Json) -> Option<Self> {
        if !json.eat("[") {
            return None;
        }
        let mut out = Vec::new();
        if json.eat("]") {
            return Some(out);
        }
        loop {
            out.push(T::parse(json)?);
            if json.eat("]") {
                return Some(out);
            }
            if !json.eat(",") {
                return None;
            }
        }
    }
}

impl ToJs for bool {
    fn to_js(&self, out: &mut JsOut) {
        out.push_str(if *self { "true" } else { "false" });
    }
}

impl ToJs for str {
    fn to_js(&self, out: &mut JsOut) {
        out.push('"');
        for c in self.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
    }
}

impl ToJs for String {
    fn to_js(&self, out: &mut JsOut) {
        self.as_str().to_js(out);
    }
}

impl<T: ToJs + ?Sized> ToJs for &T {
    fn to_js(&self, out: &mut JsOut) {
        (**self).to_js(out);
    }

    fn ready(&self) -> bool {
        (**self).ready()
    }
}

impl<T: ToJs> ToJs for Option<T> {
    fn to_js(&self, out: &mut JsOut) {
        match self {
            Some(v) => v.to_js(out),
            None => out.push_str("null"),
        }
    }
}

impl<T: ToJs> ToJs for [T] {
    fn to_js(&self, out: &mut JsOut) {
        out.push('[');
        for (i, v) in self.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            v.to_js(out);
        }
        out.push(']');
    }
}

impl<T: ToJs> ToJs for Vec<T> {
    fn to_js(&self, out: &mut JsOut) {
        self.as_slice().to_js(out);
    }
}

impl<T: ToJs + 'static> ToJs for crate::ui::Sig<T> {
    fn to_js(&self, out: &mut JsOut) {
        self.with(|v| v.to_js(out));
    }
}

impl ToJs for crate::ui::NodeRef {
    fn to_js(&self, out: &mut JsOut) {
        match self.node() {
            Some(node) => out.node(node),
            None => out.push_str("null"),
        }
    }

    fn ready(&self) -> bool {
        let Some(node) = self.node() else { return false };
        #[cfg(target_arch = "wasm32")]
        {
            let live = crate::ui::rt::with_backend(|b| b.js_value(node)).is_some();
            if !live {
                crate::ui::rt::backend_rev();
            }
            live
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = node;
            true
        }
    }
}

impl ToJs for crate::ui::Element {
    fn to_js(&self, out: &mut JsOut) {
        out.node(self.node());
    }
}
