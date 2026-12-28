use blitz_dom::{BaseDocument, DocumentMutator, LocalName, NodeId as BlitzId, QualName, ns};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use yawn::ui::{Backend, Handler, ListenerId, NodeId, Rect};

/// What the renderer and the event dispatch both need to know about the page
#[derive(Default)]
pub(crate) struct State {
    nodes: HashMap<u32, BlitzId>,
    ids: HashMap<BlitzId, u32>,
    next_node: u32,
    next_listener: u32,
    listeners: HashMap<u32, (BlitzId, String)>,
    handlers: HashMap<BlitzId, Vec<(u32, String, Handler)>>,
    pub dirty: bool,
}

impl State {
    pub fn adopt(&mut self, node: BlitzId) -> NodeId {
        let id = self.next_node;
        self.next_node += 1;
        self.nodes.insert(id, node);
        self.ids.insert(node, id);
        NodeId(id)
    }

    pub fn handlers(&self, node: BlitzId, event: &str) -> Vec<Handler> {
        let Some(all) = self.handlers.get(&node) else { return Vec::new() };
        all.iter().filter(|(_, name, _)| name == event).map(|(_, _, h)| h.clone()).collect()
    }

    fn forget(&mut self, node: BlitzId) {
        if let Some(id) = self.ids.remove(&node) {
            self.nodes.remove(&id);
        }
        for (id, _, _) in self.handlers.remove(&node).unwrap_or_default() {
            self.listeners.remove(&id);
        }
    }
}

pub(crate) struct BlitzBackend {
    pub doc: Rc<RefCell<BaseDocument>>,
    pub state: Rc<RefCell<State>>,
    pub head: BlitzId,
    pub title: BlitzId,
}

pub(crate) fn attr_name(name: &str) -> QualName {
    QualName::new(None, ns!(), LocalName::from(name))
}

pub(crate) fn tag_name(tag: &str) -> QualName {
    const SVG: [&str; 18] = [
        "svg",
        "g",
        "path",
        "circle",
        "ellipse",
        "line",
        "polyline",
        "polygon",
        "rect",
        "defs",
        "use",
        "symbol",
        "text",
        "tspan",
        "linearGradient",
        "radialGradient",
        "stop",
        "clipPath",
    ];
    let space = if SVG.contains(&tag) { ns!(svg) } else { ns!(html) };
    QualName::new(None, space, LocalName::from(tag))
}

impl BlitzBackend {
    fn edit<R>(&self, f: impl FnOnce(&mut DocumentMutator<'_>) -> R) -> R {
        self.state.borrow_mut().dirty = true;
        f(&mut self.doc.borrow_mut().mutate())
    }

    fn node(&self, id: NodeId) -> BlitzId {
        self.find(id).unwrap_or_else(|| panic!("yawn: use of released node {}", id.0))
    }

    fn find(&self, id: NodeId) -> Option<BlitzId> {
        self.state.borrow().nodes.get(&id.0).copied()
    }

    fn drop_tree(&self, node: BlitzId) {
        let mut dropped = Vec::new();
        self.edit(|m| m.remove_and_drop_node_with(node, &mut |id| dropped.push(id)));
        let mut state = self.state.borrow_mut();
        for id in dropped {
            state.forget(id);
        }
    }

    /// Takes a node off the page. The renderer may put back one it still has an id for; nothing can reach any other.
    fn detach(&self, node: BlitzId) {
        if self.state.borrow().ids.contains_key(&node) {
            self.edit(|m| m.remove_node(node));
        } else {
            self.drop_tree(node);
        }
    }

    /// The siblings `start..=end`
    fn range(&self, start: NodeId, end: NodeId) -> Vec<BlitzId> {
        let (start, end) = (self.node(start), self.node(end));
        self.edit(|m| {
            let parent = m.parent_id(start).expect("yawn: a range outside the page");
            let children = m.child_ids(parent);
            let from = children.iter().position(|c| *c == start).unwrap();
            let len = children[from..]
                .iter()
                .position(|c| *c == end)
                .expect("yawn: range ends have different parents");
            children[from..=from + len].to_vec()
        })
    }
}

impl Backend for BlitzBackend {
    fn create_element(&mut self, tag: &str) -> NodeId {
        let node = self.edit(|m| m.create_element(tag_name(tag), Vec::new()));
        self.state.borrow_mut().adopt(node)
    }

    fn create_text(&mut self, text: &str) -> NodeId {
        let node = self.edit(|m| m.create_text_node(text));
        self.state.borrow_mut().adopt(node)
    }

    fn create_comment(&mut self) -> NodeId {
        let node = self.edit(|m| m.create_comment_node(""));
        self.state.borrow_mut().adopt(node)
    }

    fn set_text(&mut self, node: NodeId, text: &str) {
        let node = self.node(node);
        self.edit(|m| m.set_node_text(node, text));
    }

    fn set_attr(&mut self, node: NodeId, name: &str, value: &str) {
        let node = self.node(node);
        self.edit(|m| m.set_attribute(node, attr_name(name), value));
    }

    fn remove_attr(&mut self, node: NodeId, name: &str) {
        let node = self.node(node);
        self.edit(|m| m.clear_attribute(node, attr_name(name)));
    }

    fn set_prop(&mut self, node: NodeId, name: &str, value: &str) {
        let node = self.node(node);
        self.edit(|m| match name {
            "innerHTML" => m.set_inner_html(node, value),
            _ => m.set_attribute(node, attr_name(name), value),
        });
    }

    fn set_prop_bool(&mut self, node: NodeId, name: &str, value: bool) {
        if value {
            self.set_attr(node, name, "true");
        } else {
            self.remove_attr(node, name);
        }
    }

    fn set_class(&mut self, node: NodeId, class: &str, on: bool) {
        let id = self.node(node);
        let now = {
            let doc = self.doc.borrow();
            doc.get_node(id)
                .and_then(|n| n.attr(LocalName::from("class")))
                .unwrap_or_default()
                .to_string()
        };
        let mut all: Vec<&str> = now.split_whitespace().filter(|c| *c != class).collect();
        if on {
            all.push(class);
        }
        self.set_attr(node, "class", &all.join(" "));
    }

    fn append(&mut self, parent: NodeId, child: NodeId) {
        let (parent, child) = (self.node(parent), self.node(child));
        self.edit(|m| m.append_children(parent, &[child]));
    }

    fn insert_before(&mut self, reference: NodeId, node: NodeId) {
        let (reference, node) = (self.node(reference), self.node(node));
        self.edit(|m| m.insert_nodes_before(reference, &[node]));
    }

    fn remove(&mut self, node: NodeId) {
        self.detach(self.node(node));
    }

    fn remove_between(&mut self, start: NodeId, end: NodeId) {
        let all = self.range(start, end);
        for node in &all[1..all.len() - 1] {
            self.detach(*node);
        }
    }

    fn remove_range(&mut self, start: NodeId, end: NodeId) {
        for node in self.range(start, end) {
            self.detach(node);
        }
    }

    fn move_range(&mut self, start: NodeId, end: NodeId, reference: NodeId) {
        let nodes = self.range(start, end);
        let reference = self.node(reference);
        self.edit(|m| m.insert_nodes_before(reference, &nodes));
    }

    fn listen(&mut self, node: NodeId, event: &str, handler: Handler) -> ListenerId {
        let node = self.node(node);
        let mut state = self.state.borrow_mut();
        let id = state.next_listener;
        state.next_listener += 1;
        state.listeners.insert(id, (node, event.to_string()));
        state.handlers.entry(node).or_default().push((id, event.to_string(), handler));
        ListenerId(id)
    }

    fn unlisten(&mut self, id: ListenerId) {
        let mut state = self.state.borrow_mut();
        if let Some((node, _)) = state.listeners.remove(&id.0)
            && let Some(all) = state.handlers.get_mut(&node)
        {
            all.retain(|(k, _, _)| *k != id.0);
            if all.is_empty() {
                state.handlers.remove(&node);
            }
        }
    }

    fn release(&mut self, nodes: &[NodeId]) {
        for id in nodes {
            let Some(node) = self.find(*id) else { continue };
            {
                let mut state = self.state.borrow_mut();
                state.nodes.remove(&id.0);
                state.ids.remove(&node);
            }
            let on_page = self.doc.borrow().get_node(node).is_none_or(|n| n.parent.is_some());
            if !on_page {
                self.drop_tree(node);
            }
        }
    }

    fn set_title(&mut self, title: &str) {
        let text = self.title;
        self.edit(|m| m.set_node_text(text, title));
    }

    fn rect(&mut self, node: NodeId) -> Option<Rect> {
        let node = self.find(node)?;
        let r = self.doc.borrow().get_client_bounding_rect(node)?;
        Some(Rect { left: r.x, top: r.y, right: r.x + r.width, bottom: r.y + r.height })
    }

    fn element_by_id(&mut self, id: &str) -> Option<NodeId> {
        let node = self.doc.borrow().get_element_by_id(id)?;
        let known = self.state.borrow().ids.get(&node).copied();
        Some(known.map(NodeId).unwrap_or_else(|| self.state.borrow_mut().adopt(node)))
    }

    fn focus(&mut self, node: NodeId, on: bool) {
        let node = self.node(node);
        let mut doc = self.doc.borrow_mut();
        if on {
            doc.set_focus_to(node);
        } else if doc.get_focussed_node_id() == Some(node) {
            doc.clear_focus();
        }
        self.state.borrow_mut().dirty = true;
    }

    fn head_tag(&mut self, tag: &str, attrs: &[(&str, &str)]) {
        let attrs = attrs
            .iter()
            .map(|(k, v)| blitz_dom::Attribute { name: attr_name(k), value: v.to_string() })
            .collect();
        let head = self.head;
        self.edit(|m| {
            let node = m.create_element(tag_name(tag), attrs);
            m.append_children(head, &[node]);
        });
    }
}
