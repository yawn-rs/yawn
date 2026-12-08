use super::backend::{Event, NodeId};
use super::rt::{self, IntoHandler};
use super::view::AttrValue;
use std::cell::RefCell;
use std::rc::Rc;

type Apply = Rc<dyn Fn(NodeId)>;

/// What a caller wrote on a component that isn't a prop: `on:`, `class:`, `prop:` and `attr:`
/// directives and names with a `-` (`aria-label`, `data-id`). The component puts them on one of its
/// elements with `{..attrs}`, after that element's own attributes, so a name set twice takes the
/// caller's value
#[derive(Clone, Default)]
pub struct Attrs(Vec<Apply>);

impl Attrs {
    /// An attribute: a `bool` sets or removes a valueless one, `None` removes it
    pub fn attr<V: AttrValue>(self, name: &'static str, f: impl FnMut() -> V + 'static) -> Self {
        let f = Rc::new(RefCell::new(f));
        self.with(move |node| {
            let f = f.clone();
            rt::bind_attr(node, name, move || (f.borrow_mut())());
        })
    }

    /// A class that's there while `f` returns true
    pub fn class(self, name: &'static str, f: impl FnMut() -> bool + 'static) -> Self {
        let f = Rc::new(RefCell::new(f));
        self.with(move |node| {
            let f = f.clone();
            rt::bind_class(node, name, move || (f.borrow_mut())());
        })
    }

    /// A DOM property, such as an input's `value`
    pub fn prop<V: AttrValue>(self, name: &'static str, f: impl FnMut() -> V + 'static) -> Self {
        let f = Rc::new(RefCell::new(f));
        self.with(move |node| {
            let f = f.clone();
            rt::bind_prop(node, name, move || (f.borrow_mut())());
        })
    }

    /// A listener; `handler` is `|| ...` or `|e: Event| ...`
    pub fn on<M>(self, event: &'static str, handler: impl IntoHandler<M>) -> Self {
        let h = Rc::new(RefCell::new(handler.into_handler()));
        self.with(move |node| {
            let h = h.clone();
            rt::listen(node, event, move |e: Event| (h.borrow_mut())(e));
        })
    }

    fn with(mut self, apply: impl Fn(NodeId) + 'static) -> Self {
        self.0.push(Rc::new(apply));
        self
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Binds everything to `node`; an element built again (in an `if` or a list row) binds them again
    pub fn apply(&self, node: NodeId) {
        for a in &self.0 {
            a(node);
        }
    }
}
