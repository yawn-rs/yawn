use crate::backend::{BlitzBackend, State, attr_name, tag_name};
use crate::tasks::{Tasks, Window};
use blitz_dom::{
    Attribute, BaseDocument, DocGuard, DocGuardMut, Document, DocumentConfig, EventDriver,
    EventHandler, NodeId, StyleThreading,
};
use blitz_traits::events::{DomEvent, DomEventData, EventState, UiEvent};
use blitz_traits::net::NetProvider;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Context;
use tokio::sync::mpsc::UnboundedReceiver;
use yawn::ui::{Component, Event};

/// A page of a Yawn application as Blitz keeps it
pub struct YawnDocument {
    doc: Rc<RefCell<BaseDocument>>,
    state: Rc<RefCell<State>>,
    tasks: Rc<Tasks>,
    style: NodeId,
}

impl YawnDocument {
    /// Builds the page. Call it inside a tokio runtime: timers and server functions run on it.
    pub fn new<C: Component>(title: &str, css: &str, root: C) -> YawnDocument {
        Self::with_loader(title, css, None, root)
    }

    pub(crate) fn with_loader<C: Component>(
        title: &str,
        css: &str,
        loader: Option<Arc<dyn NetProvider>>,
        root: C,
    ) -> YawnDocument {
        let mut doc = BaseDocument::new(DocumentConfig {
            base_url: Some("yawn://app/".to_string()),
            net_provider: loader,
            style_threading: StyleThreading::Parallel,
            ..Default::default()
        });
        let (head, title_text, style, host) = {
            let document = doc.root_node().id;
            let mut m = doc.mutate();
            let mut child = |parent, tag: &str, attrs| {
                let node = m.create_element(tag_name(tag), attrs);
                m.append_children(parent, &[node]);
                node
            };
            let html = child(document, "html", vec![]);
            let head = child(html, "head", vec![]);
            let title_tag = child(head, "title", vec![]);
            let style = child(head, "style", vec![]);
            let body = child(html, "body", vec![]);
            let host = child(
                body,
                "div",
                vec![Attribute { name: attr_name("id"), value: "app".to_string() }],
            );
            let title_text = m.create_text_node(title);
            m.append_children(title_tag, &[title_text]);
            let css = m.create_text_node(css);
            m.append_children(style, &[css]);
            (head, title_text, css, host)
        };
        let doc = Rc::new(RefCell::new(doc));
        let state = Rc::new(RefCell::new(State::default()));
        let host = state.borrow_mut().adopt(host);
        let backend =
            BlitzBackend { doc: doc.clone(), state: state.clone(), head, title: title_text };
        let tasks = Rc::new(Tasks::default());
        yawn::ui::host::install(Rc::new(Window(tasks.clone())));
        yawn::ui::mount(Box::new(backend), host, root);
        YawnDocument { doc, state, tasks, style }
    }

    /// Replaces the stylesheet with each one that comes
    pub(crate) fn follow_css(&self, mut sheets: UnboundedReceiver<String>) {
        let (doc, state, style) = (self.doc.clone(), self.state.clone(), self.style);
        self.tasks.add(Box::pin(async move {
            while let Some(css) = sheets.recv().await {
                doc.borrow_mut().mutate().set_node_text(style, &css);
                state.borrow_mut().dirty = true;
            }
        }));
    }
}

impl Document for YawnDocument {
    fn inner(&self) -> DocGuard<'_> {
        DocGuard::RefCell(self.doc.borrow())
    }

    fn inner_mut(&mut self) -> DocGuardMut<'_> {
        DocGuardMut::RefCell(self.doc.borrow_mut())
    }

    fn handle_ui_event(&mut self, event: UiEvent) {
        EventDriver::new(&mut self.doc, Dispatch(self.state.clone())).handle_ui_event(event);
    }

    fn poll(&mut self, cx: Option<Context>) -> bool {
        if let Some(mut cx) = cx {
            self.tasks.run(&mut cx);
        }
        if self.doc.borrow().has_pending_events() {
            EventDriver::new(&mut self.doc, Dispatch(self.state.clone())).flush_pending_events();
        }
        std::mem::take(&mut self.state.borrow_mut().dirty)
    }
}

struct Dispatch(Rc<RefCell<State>>);

impl EventHandler for Dispatch {
    fn handle_event(
        &mut self,
        chain: &[NodeId],
        event: &mut DomEvent,
        _: &mut dyn Document,
        state: &mut EventState,
    ) {
        let name = event.name();
        let chain = if event.bubbles { chain } else { &chain[..chain.len().min(1)] };
        let mut seen = None;
        for node in chain {
            let handlers = self.0.borrow().handlers(*node, name);
            if handlers.is_empty() {
                continue;
            }
            let ev = seen.get_or_insert_with(|| to_yawn(&event.data));
            for handler in handlers {
                (handler.borrow_mut())(ev.clone());
            }
            if ev.propagation_stopped() {
                state.stop_propagation();
                break;
            }
        }
        if seen.is_some_and(|ev| ev.default_prevented()) {
            state.prevent_default();
        }
    }
}

fn to_yawn(data: &DomEventData) -> Event {
    use DomEventData as D;
    let mut ev = Event::default();
    match data {
        D::PointerMove(p)
        | D::PointerDown(p)
        | D::PointerUp(p)
        | D::PointerCancel(p)
        | D::PointerEnter(p)
        | D::PointerLeave(p)
        | D::PointerOver(p)
        | D::PointerOut(p)
        | D::MouseMove(p)
        | D::MouseDown(p)
        | D::MouseUp(p)
        | D::MouseEnter(p)
        | D::MouseLeave(p)
        | D::MouseOver(p)
        | D::MouseOut(p)
        | D::Click(p)
        | D::AuxClick(p)
        | D::ContextMenu(p)
        | D::DoubleClick(p) => {
            ev.x = p.client_x() as f64;
            ev.y = p.client_y() as f64;
            (ev.ctrl, ev.shift, ev.alt, ev.meta) =
                (p.mods.ctrl(), p.mods.shift(), p.mods.alt(), p.mods.meta());
            ev.modified =
                ev.ctrl || ev.shift || ev.alt || ev.meta || matches!(data, D::AuxClick(_));
        }
        D::KeyDown(k) | D::KeyUp(k) | D::KeyPress(k) => {
            ev.key = k.key.to_string();
            let m = &k.modifiers;
            (ev.ctrl, ev.shift, ev.alt, ev.meta) = (m.ctrl(), m.shift(), m.alt(), m.meta());
        }
        D::Input(i) | D::Change(i) => ev.value = i.value.clone(),
        _ => {}
    }
    ev
}
