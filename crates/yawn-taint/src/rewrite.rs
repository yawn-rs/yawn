use proc_macro2::{TokenStream, TokenTree};
use quote::{ToTokens, quote};
use std::collections::{BTreeMap, BTreeSet};
use syn::spanned::Spanned;
use syn::visit_mut::{self, VisitMut};
use syn::{
    Attribute, Expr, FnArg, GenericArgument, ImplItem, Item, ItemFn, Lit, Meta, Path,
    PathArguments, ReturnType, Signature, TraitItem, Type, TypeParamBound, UseTree,
};

const WASM: &str = "#[cfg(target_arch = \"wasm32\")]";
const NEVER: &str = "#[cfg(any())]";
const NOT_WASM: &str = "#[cfg(not(target_arch = \"wasm32\"))]";
const STD: [&str; 4] = ["std", "core", "alloc", "proc_macro"];

#[derive(Default, Clone, Debug)]
pub struct Taint {
    pub crates: BTreeSet<String>,
    pub externs: BTreeSet<String>,
    pub names: BTreeSet<String>,
    pub force: BTreeSet<String>,
    pub modules: Vec<Vec<String>>,
    pub client: Option<Box<Taint>>,
    pub client_side: bool,
}

#[derive(Debug, Default)]
pub struct Output {
    pub text: String,
    pub names: BTreeSet<String>,
    pub stubs: Vec<String>,
    pub lifts: Vec<String>,
}

pub fn transform(text: &str, taint: &Taint) -> Option<Output> {
    let file = syn::parse_file(text).ok()?;
    let cx = Cx::prepared(taint, &file.items);
    let other = taint.client.as_deref().map(|c| Cx::prepared(c, &file.items));
    let starts = line_starts(text);
    let mut out = Output::default();
    let mut edits = Vec::new();
    cx.walk(&file.items, text, &starts, &mut edits, &mut out, other.as_ref());
    out.names = cx.local.clone();
    if edits.is_empty() {
        out.text = text.to_string();
        return Some(out);
    }
    edits.sort_by_key(|e: &Edit| (e.at, e.order));
    let mut s = String::with_capacity(text.len() + edits.len() * 64);
    let mut at = 0;
    for e in &edits {
        s.push_str(&text[at..e.at]);
        s.push_str(&e.text);
        at = e.end;
    }
    s.push_str(&text[at..]);
    out.text = s;
    Some(out)
}

struct Edit {
    at: usize,
    end: usize,
    order: u8,
    text: String,
}

fn line_starts(text: &str) -> Vec<usize> {
    let mut v = vec![0];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            v.push(i + 1);
        }
    }
    v
}

fn offset(text: &str, starts: &[usize], line: usize, col: usize) -> Option<usize> {
    let start = *starts.get(line.checked_sub(1)?)?;
    let rest = text.get(start..)?;
    let mut it = rest.char_indices();
    for _ in 0..col {
        it.next()?;
    }
    Some(start + it.next().map(|(i, _)| i).unwrap_or(rest.len()))
}

fn hash(path: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in path.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn seg_names(p: &Path) -> Vec<String> {
    p.segments.iter().map(|s| s.ident.to_string()).collect()
}

fn leaves(tree: &UseTree, prefix: &mut Vec<String>, out: &mut Vec<(String, Vec<String>)>) {
    match tree {
        UseTree::Path(p) => {
            prefix.push(p.ident.to_string());
            leaves(&p.tree, prefix, out);
            prefix.pop();
        }
        UseTree::Name(n) => {
            let name = n.ident.to_string();
            let mut full = prefix.clone();
            full.push(name.clone());
            if name == "self" {
                if let Some(last) = prefix.last() {
                    out.push((last.clone(), prefix.clone()));
                }
            } else {
                out.push((name, full));
            }
        }
        UseTree::Rename(r) => {
            let mut full = prefix.clone();
            full.push(r.ident.to_string());
            out.push((r.rename.to_string(), full));
        }
        UseTree::Glob(_) => {
            let mut full = prefix.clone();
            full.push("*".into());
            out.push(("*".into(), full));
        }
        UseTree::Group(g) => {
            for t in &g.items {
                leaves(t, prefix, out);
            }
        }
    }
}

struct Cx<'a> {
    taint: &'a Taint,
    imports: BTreeMap<String, Vec<String>>,
    defined: BTreeSet<String>,
    local: BTreeSet<String>,
    values: BTreeSet<String>,
    macros: BTreeSet<String>,
    reexported: BTreeSet<String>,
    project_glob: bool,
    layout: BTreeSet<String>,
}

impl<'a> Cx<'a> {
    fn new(taint: &'a Taint) -> Self {
        Cx {
            taint,
            imports: BTreeMap::new(),
            defined: BTreeSet::new(),
            local: BTreeSet::new(),
            values: BTreeSet::new(),
            macros: BTreeSet::new(),
            reexported: BTreeSet::new(),
            project_glob: false,
            layout: BTreeSet::new(),
        }
    }

    fn prepared(taint: &'a Taint, items: &[Item]) -> Cx<'a> {
        let mut cx = Cx::new(taint);
        cx.collect(items);
        cx.settle(items);
        let mut layout = BTreeSet::new();
        cx.layout_of(items, &mut layout);
        cx.layout = layout;
        cx
    }

    fn module_tainted(&self, segs: &[String]) -> bool {
        self.taint
            .modules
            .iter()
            .any(|m| !m.is_empty() && segs.len() >= m.len() && segs[..m.len()] == m[..])
    }

    fn is_extern(&self, root: &str) -> bool {
        STD.contains(&root) || self.taint.externs.contains(root) || self.taint.crates.contains(root)
    }

    fn collect(&mut self, items: &[Item]) {
        for item in items {
            match item {
                Item::Use(u) => {
                    let mut ls = Vec::new();
                    leaves(&u.tree, &mut Vec::new(), &mut ls);
                    for (name, full) in ls {
                        if name == "*" {
                            let root = full.first().map(String::as_str).unwrap_or("");
                            if !self.is_extern(root) {
                                self.project_glob = true;
                            }
                        } else {
                            if matches!(u.vis, syn::Visibility::Public(_))
                                && name.chars().next().is_some_and(|c| c.is_uppercase())
                            {
                                self.reexported.insert(name.clone());
                            }
                            self.imports.insert(name, full);
                        }
                    }
                }
                Item::ExternCrate(e) => {
                    if let Some((_, alias)) = &e.rename {
                        self.imports.insert(alias.to_string(), vec![e.ident.to_string()]);
                    }
                }
                Item::Mod(m) => {
                    self.defined.insert(m.ident.to_string());
                    if let Some((_, inner)) = &m.content {
                        self.collect(inner);
                    }
                }
                Item::Fn(f) => {
                    self.defined.insert(f.sig.ident.to_string());
                }
                Item::Struct(s) => {
                    self.defined.insert(s.ident.to_string());
                }
                Item::Enum(s) => {
                    self.defined.insert(s.ident.to_string());
                }
                Item::Union(s) => {
                    self.defined.insert(s.ident.to_string());
                }
                Item::Trait(s) => {
                    self.defined.insert(s.ident.to_string());
                }
                Item::Type(s) => {
                    self.defined.insert(s.ident.to_string());
                }
                Item::Const(s) => {
                    self.defined.insert(s.ident.to_string());
                }
                Item::Static(s) => {
                    self.defined.insert(s.ident.to_string());
                }
                Item::Macro(m) if m.mac.path.is_ident("macro_rules") => {
                    if let Some(id) = &m.ident {
                        self.defined.insert(id.to_string());
                    }
                }
                _ => {}
            }
        }
    }

    fn import_tainted(&self, full: &[String]) -> bool {
        let Some(root) = full.first() else { return false };
        if self.module_tainted(full) {
            return true;
        }
        if self.taint.crates.contains(root) {
            return true;
        }
        if self.is_extern(root) {
            return false;
        }
        full.last().is_some_and(|l| self.taint.names.contains(l))
    }

    fn settle(&mut self, items: &[Item]) {
        let macros = self.macro_names(items);
        self.macros = macros;
        loop {
            let before = self.local.len();
            self.settle_pass(items);
            if self.local.len() == before {
                break;
            }
        }
    }

    fn macro_names(&mut self, items: &[Item]) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        loop {
            let before = out.len();
            for it in flat(items) {
                if let Item::Macro(m) = it
                    && m.mac.path.is_ident("macro_rules")
                    && let Some(id) = &m.ident
                    && self.mentions_with(&self.strip_stmts(m.mac.tokens.clone()).0, &out)
                {
                    out.insert(id.to_string());
                }
            }
            if out.len() == before {
                return out;
            }
        }
    }

    fn settle_pass(&mut self, items: &[Item]) {
        for it in flat(items) {
            match it {
                Item::Type(t) if self.type_tainted(&t.ty) => {
                    self.local.insert(t.ident.to_string());
                }
                Item::Static(st) if self.value_tainted(&st.ty, &st.expr) => {
                    self.local.insert(st.ident.to_string());
                    self.values.insert(st.ident.to_string());
                }
                Item::Const(c) if self.value_tainted(&c.ty, &c.expr) => {
                    self.local.insert(c.ident.to_string());
                    self.values.insert(c.ident.to_string());
                }
                Item::Use(u) if matches!(u.vis, syn::Visibility::Public(_)) => {
                    let mut ls = Vec::new();
                    leaves(&u.tree, &mut Vec::new(), &mut ls);
                    for (name, full) in ls {
                        if name != "*" && self.import_tainted(&full) {
                            self.local.insert(name);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn value_tainted(&self, ty: &Type, expr: &syn::Expr) -> bool {
        self.type_tainted(ty) || self.mentions(&expr.to_token_stream())
    }

    fn path_tainted(&self, p: &Path) -> bool {
        let segs = seg_names(p);
        self.segs_tainted(&segs, p.leading_colon.is_some())
    }

    fn segs_extern(&self, segs: &[String]) -> bool {
        let Some(first) = segs.first() else { return false };
        if self.module_tainted(segs) {
            return true;
        }
        if segs.len() > 1 && self.taint.crates.contains(first) {
            return true;
        }
        if segs.len() == 1 && self.reexported.contains(first) {
            return false;
        }
        self.imports.get(first).is_some_and(|f| {
            self.module_tainted(f)
                || ((f.len() > 1 || segs.len() > 1)
                    && f.first().is_some_and(|r| self.taint.crates.contains(r)))
        })
    }

    fn segs_tainted(&self, segs: &[String], colon: bool) -> bool {
        let Some(first) = segs.first() else { return false };
        if self.module_tainted(segs) {
            return true;
        }
        if segs.len() > 1 && self.taint.crates.contains(first) {
            return true;
        }
        let _ = colon;
        if segs.len() == 1 {
            if let Some(full) = self.imports.get(first) {
                return self.import_tainted(full) || self.local.contains(first);
            }
            if self.defined.contains(first) {
                return self.local.contains(first);
            }
            return self.project_glob && self.taint.names.contains(first);
        }
        if let Some(full) = self.imports.get(first)
            && self.import_tainted(full)
        {
            return true;
        }
        if STD.contains(&first.as_str()) || self.taint.externs.contains(first) {
            return false;
        }
        let last = segs.last().unwrap();
        if matches!(first.as_str(), "crate" | "self" | "super") || self.defined.contains(first) {
            return self.taint.names.contains(last)
                && !(first == "self" && self.defined.contains(last) && !self.local.contains(last));
        }
        false
    }

    fn resolve_root(&self, p: &Path) -> Option<String> {
        let segs = seg_names(p);
        let first = segs.first()?;
        let mut full: Vec<String> = match self.imports.get(first) {
            Some(f) => f.clone(),
            None => vec![first.clone()],
        };
        full.extend(segs[1..].iter().cloned());
        let root = full.first()?;
        if let Some(m) = self
            .taint
            .modules
            .iter()
            .find(|m| !m.is_empty() && full.len() >= m.len() && full[..m.len()] == m[..])
        {
            return Some(format!("{}::{}", m.join("::"), full.last()?));
        }
        if self.taint.crates.contains(root) {
            return Some(format!("{}::{}", root, full.last()?));
        }
        None
    }

    fn type_tainted(&self, t: &Type) -> bool {
        let mut found = false;
        let mut t = t.clone();
        let mut v = Probe { cx: self, found: &mut found };
        v.visit_type_mut(&mut t);
        found
    }

    fn mentions(&self, ts: &TokenStream) -> bool {
        self.mentions_with(ts, &self.macros) || self.layout_risk(ts)
    }

    fn layout_of(&self, items: &[Item], out: &mut BTreeSet<String>) {
        for it in items {
            let name = match it {
                Item::Struct(s) => s.ident.to_string(),
                Item::Enum(e) => e.ident.to_string(),
                Item::Union(u) => u.ident.to_string(),
                Item::Mod(m) => {
                    if let Some((_, inner)) = &m.content {
                        self.layout_of(inner, out);
                    }
                    continue;
                }
                _ => continue,
            };
            if matches!(self.item(it), Verdict::Change(_)) {
                out.insert(name);
            }
        }
    }

    fn layout_risk(&self, ts: &TokenStream) -> bool {
        const SIZE: [&str; 4] = ["size_of", "align_of", "size_of_val", "align_of_val"];
        const SAFE: [&str; 12] = [
            "Option",
            "Vec",
            "String",
            "Box",
            "Rc",
            "Arc",
            "Self",
            "Result",
            "Cell",
            "RefCell",
            "PhantomData",
            "Duration",
        ];
        let tokens: Vec<TokenTree> = ts.clone().into_iter().collect();
        let mut has_size = false;
        let mut idents = Vec::new();
        fn walk(tokens: &[TokenTree], has_size: &mut bool, idents: &mut Vec<String>) {
            for t in tokens {
                match t {
                    TokenTree::Group(g) => {
                        walk(&g.stream().into_iter().collect::<Vec<_>>(), has_size, idents)
                    }
                    TokenTree::Ident(i) => {
                        let n = i.to_string();
                        if SIZE.contains(&n.as_str()) {
                            *has_size = true;
                        }
                        idents.push(n);
                    }
                    _ => {}
                }
            }
        }
        walk(&tokens, &mut has_size, &mut idents);
        if !has_size {
            return false;
        }
        idents.iter().any(|n| {
            self.layout.contains(n)
                || (n.chars().next().is_some_and(|c| c.is_uppercase())
                    && !SAFE.contains(&n.as_str())
                    && !self.defined.contains(n)
                    && !self.taint.crates.contains(n)
                    && self.imports.get(n).is_some_and(|f| {
                        matches!(f.first().map(String::as_str), Some("crate" | "super" | "self"))
                    }))
        })
    }

    fn mentions_with(&self, ts: &TokenStream, macros: &BTreeSet<String>) -> bool {
        let tokens: Vec<TokenTree> = ts.clone().into_iter().collect();
        let mut i = 0;
        while i < tokens.len() {
            match &tokens[i] {
                TokenTree::Group(g) => {
                    if self.mentions_with(&g.stream(), macros) {
                        return true;
                    }
                }
                TokenTree::Ident(id) => {
                    let first = id.to_string();
                    let mut segs = vec![first.clone()];
                    let mut j = i + 1;
                    while j + 2 < tokens.len() {
                        let (TokenTree::Punct(a), TokenTree::Punct(b), TokenTree::Ident(n)) =
                            (&tokens[j], &tokens[j + 1], &tokens[j + 2])
                        else {
                            break;
                        };
                        if a.as_char() == ':' && b.as_char() == ':' {
                            segs.push(n.to_string());
                            j += 3;
                        } else {
                            break;
                        }
                    }
                    let prev_dot = i > 0
                        && matches!(&tokens[i - 1], TokenTree::Punct(p) if p.as_char() == '.');
                    if !prev_dot {
                        if let Some(TokenTree::Punct(p)) = tokens.get(i + segs.len() * 3 - 3 + 1)
                            && p.as_char() == '!'
                            && macros.contains(segs.last().unwrap())
                        {
                            return true;
                        }
                        if self.segs_extern(&segs) {
                            return true;
                        }
                        if self.segs_tainted(&segs, false) {
                            let after = tokens.get(i + segs.len() * 2 - 1 + (segs.len() - 1));
                            let call = matches!(after, Some(TokenTree::Group(g))
                                if matches!(g.delimiter(), proc_macro2::Delimiter::Parenthesis | proc_macro2::Delimiter::Brace));
                            let value = segs.len() == 1 && self.values.contains(&segs[0]);
                            if segs.len() > 1 || call || value {
                                return true;
                            }
                        }
                    }
                    i = j - 1;
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn attr_tainted(&self, a: &Attribute) -> bool {
        self.path_tainted(a.path())
    }

    fn cfg_target(attrs: &[Attribute]) -> bool {
        attrs.iter().any(|a| {
            a.path().is_ident("cfg") && a.to_token_stream().to_string().contains("target_arch")
        })
    }

    fn cfg_test(attrs: &[Attribute]) -> bool {
        attrs.iter().any(|a| {
            a.path().is_ident("cfg")
                && a.to_token_stream().to_string().replace(' ', "") == "#[cfg(test)]"
        }) || attrs.iter().any(|a| a.path().is_ident("test"))
    }

    fn walk(
        &self,
        items: &[Item],
        text: &str,
        starts: &[usize],
        edits: &mut Vec<Edit>,
        out: &mut Output,
        other: Option<&Cx>,
    ) {
        for item in items {
            if let Item::Mod(m) = item {
                if let Some((_, inner)) = &m.content
                    && !Self::cfg_test(&m.attrs)
                    && !Self::cfg_target(&m.attrs)
                {
                    self.walk(inner, text, starts, edits, out, other);
                }
                continue;
            }
            let attrs = item_attrs(item);
            if Self::cfg_target(attrs) || Self::cfg_test(attrs) {
                continue;
            }
            let server = self.item(item);
            let client = other.map_or(Verdict::Keep, |c| c.item(item));
            if matches!((&server, &client), (Verdict::Keep, Verdict::Keep)) {
                continue;
            }
            let sp = item.span();
            let (s, e) = (sp.start(), sp.end());
            let (Some(a), Some(b)) =
                (offset(text, starts, s.line, s.column), offset(text, starts, e.line, e.column))
            else {
                continue;
            };
            if let Verdict::Lift { server: srv, client: cli, logs } = server {
                out.lifts.extend(logs);
                let replacement =
                    format!("{} {}", gate_items(srv, NOT_WASM), gate_items(cli, WASM),);
                edits.push(Edit { at: a, end: b, order: 0, text: replacement });
                continue;
            }
            let gate = match (&server, &client) {
                (Verdict::Change(_), Verdict::Change(_)) => NEVER,
                (Verdict::Change(_), Verdict::Keep) => NOT_WASM,
                _ => WASM,
            };
            edits.push(Edit { at: a, end: a, order: 0, text: format!("{gate} ") });
            if let Verdict::Change(Some(stub)) = server {
                out.stubs.push(item_name(item));
                edits.push(Edit {
                    at: b,
                    end: b,
                    order: 1,
                    text: format!(" {}", gate_items(stub, WASM)),
                });
            }
            if let Verdict::Change(Some(stub)) = client {
                out.stubs.push(item_name(item));
                edits.push(Edit {
                    at: b,
                    end: b,
                    order: 2,
                    text: format!(" {}", gate_items(stub, NOT_WASM)),
                });
            }
        }
    }

    fn item(&self, item: &Item) -> Verdict {
        match item {
            Item::Fn(f) => self.item_fn(f),
            Item::Impl(i) => self.item_impl(i),
            Item::Struct(s) => {
                let mut s = s.clone();
                let mut ch = self.strip_attrs(&mut s.attrs);
                let mut t = self.types();
                t.visit_fields_mut(&mut s.fields);
                t.visit_generics_mut(&mut s.generics);
                ch |= t.changed;
                for f in s.fields.iter_mut() {
                    ch |= self.strip_attrs(&mut f.attrs);
                }
                self.done(ch, Item::Struct(s))
            }
            Item::Enum(e) => {
                let mut e = e.clone();
                let mut ch = self.strip_attrs(&mut e.attrs);
                let mut t = self.types();
                t.visit_generics_mut(&mut e.generics);
                for v in e.variants.iter_mut() {
                    t.visit_fields_mut(&mut v.fields);
                    ch |= self.strip_attrs(&mut v.attrs);
                    for f in v.fields.iter_mut() {
                        ch |= self.strip_attrs(&mut f.attrs);
                    }
                }
                ch |= t.changed;
                self.done(ch, Item::Enum(e))
            }
            Item::Union(u) => {
                let mut u = u.clone();
                let mut t = self.types();
                t.visit_fields_named_mut(&mut u.fields);
                self.done(t.changed, Item::Union(u))
            }
            Item::Type(ty) => {
                let mut ty = ty.clone();
                let mut t = self.types();
                t.alias_params(&ty.generics);
                t.visit_type_mut(&mut ty.ty);
                t.visit_generics_mut(&mut ty.generics);
                self.done(t.changed, Item::Type(ty))
            }
            Item::Const(c) => {
                let mut c = c.clone();
                let mut t = self.types();
                let tainted_init = self.mentions(&c.expr.to_token_stream());
                t.visit_type_mut(&mut c.ty);
                let mut ch = t.changed;
                if tainted_init {
                    let id = hash(&c.ident.to_string());
                    c.ty = syn::parse_quote!(::yawn::taint::ServerConst<#id>);
                    c.expr =
                        Box::new(syn::parse_quote!(::yawn::taint::ServerConst::<#id>::SENTINEL));
                    ch = true;
                }
                self.done(ch, Item::Const(c))
            }
            Item::Static(s) => {
                let mut s = s.clone();
                let mut t = self.types();
                let tainted_init = self.mentions(&s.expr.to_token_stream());
                t.visit_type_mut(&mut s.ty);
                let mut ch = t.changed;
                if tainted_init {
                    let id = hash(&s.ident.to_string());
                    s.ty = Box::new(syn::parse_quote!(::yawn::taint::ServerConst<#id>));
                    s.expr =
                        Box::new(syn::parse_quote!(::yawn::taint::ServerConst::<#id>::SENTINEL));
                    ch = true;
                }
                self.done(ch, Item::Static(s))
            }
            Item::Trait(t) => {
                let mut t = t.clone();
                let mut ty = self.types();
                let mut ch = false;
                ty.visit_generics_mut(&mut t.generics);
                for b in t.supertraits.iter_mut() {
                    ty.visit_type_param_bound_mut(b);
                }
                for it in t.items.iter_mut() {
                    if let TraitItem::Fn(f) = it {
                        ty.visit_signature_mut(&mut f.sig);
                        if let Some(body) = &f.default
                            && self.mentions(&body.to_token_stream())
                        {
                            let sig = f.sig.clone();
                            f.default = Some(self.stub_body(&sig, &f.sig.ident.to_string()));
                            ch = true;
                        }
                    }
                }
                self.done(ch | ty.changed, Item::Trait(t))
            }
            Item::Use(u) => self.item_use(u),
            Item::ExternCrate(e) => {
                if self.taint.crates.contains(&e.ident.to_string()) {
                    Verdict::Change(None)
                } else {
                    Verdict::Keep
                }
            }
            Item::Macro(m)
                if !m.mac.path.is_ident("macro_rules") && self.path_tainted(&m.mac.path) =>
            {
                Verdict::Change(None)
            }
            Item::Macro(m) if m.mac.path.is_ident("macro_rules") => {
                let (tokens, changed) = self.strip_stmts(m.mac.tokens.clone());
                if changed {
                    let mut m = m.clone();
                    m.mac.tokens = tokens;
                    Verdict::Change(Some(m.to_token_stream()))
                } else {
                    Verdict::Keep
                }
            }
            _ => Verdict::Keep,
        }
    }

    fn strip_stmts(&self, ts: TokenStream) -> (TokenStream, bool) {
        let mut changed = false;
        let mut out: Vec<TokenTree> = Vec::new();
        let mut seg: Vec<TokenTree> = Vec::new();
        for tt in ts {
            match tt {
                TokenTree::Group(g) => {
                    let (inner, ch) = self.strip_stmts(g.stream());
                    changed |= ch;
                    let mut ng = proc_macro2::Group::new(g.delimiter(), inner);
                    ng.set_span(g.span());
                    seg.push(TokenTree::Group(ng));
                }
                TokenTree::Punct(p) if p.as_char() == ';' => {
                    if self.server_call(&seg) {
                        changed = true;
                    } else {
                        out.append(&mut seg);
                        out.push(TokenTree::Punct(p));
                    }
                    seg.clear();
                }
                other => seg.push(other),
            }
        }
        out.append(&mut seg);
        (out.into_iter().collect(), changed)
    }

    fn server_call(&self, seg: &[TokenTree]) -> bool {
        let is = |t: Option<&TokenTree>, c: char| matches!(t, Some(TokenTree::Punct(p)) if p.as_char() == c);
        let mut i = 0;
        if is(seg.first(), ':') && is(seg.get(1), ':') {
            i = 2;
        }
        let Some(TokenTree::Ident(root)) = seg.get(i) else { return false };
        let root = root.to_string();
        if !self.taint.crates.contains(&root) || self.defined.contains(&root) {
            return false;
        }
        i += 1;
        while is(seg.get(i), ':') && is(seg.get(i + 1), ':') {
            if !matches!(seg.get(i + 2), Some(TokenTree::Ident(_))) {
                return false;
            }
            i += 3;
        }
        is(seg.get(i), '!')
            && matches!(seg.get(i + 1), Some(TokenTree::Group(_)))
            && i + 2 == seg.len()
    }

    fn done(&self, changed: bool, item: Item) -> Verdict {
        if changed { Verdict::Change(Some(item.to_token_stream())) } else { Verdict::Keep }
    }

    fn types(&self) -> Types<'_, 'a> {
        Types { cx: self, changed: false, params: Vec::new() }
    }

    fn strip_attrs(&self, attrs: &mut Vec<Attribute>) -> bool {
        let before = attrs.len();
        let mut changed = false;
        let mut kept = Vec::new();
        for a in attrs.drain(..) {
            if a.path().is_ident("derive")
                && let Ok(list) = a.meta.require_list()
            {
                let paths: Vec<Path> = list
                    .parse_args_with(
                        syn::punctuated::Punctuated::<Path, syn::Token![,]>::parse_terminated,
                    )
                    .map(|p| p.into_iter().collect())
                    .unwrap_or_default();
                let good: Vec<&Path> = paths.iter().filter(|p| !self.path_tainted(p)).collect();
                if good.len() != paths.len() {
                    changed = true;
                    if !good.is_empty() {
                        kept.push(syn::parse_quote!(#[derive(#(#good),*)]));
                    }
                    continue;
                }
            }
            if self.attr_tainted(&a) {
                changed = true;
                continue;
            }
            kept.push(a);
        }
        *attrs = kept;
        changed || attrs.len() != before
    }

    fn regions(&self, block: &mut syn::Block) -> bool {
        let mut r = Regions { cx: self, changed: false };
        r.visit_block_mut(block);
        r.changed
    }

    fn item_fn(&self, f: &ItemFn) -> Verdict {
        let mut f = f.clone();
        let mut ch = self.strip_attrs(&mut f.attrs);
        ch |= self.regions(&mut f.block);
        let inputs = self.inputs_tainted(&f.sig, &f.block, false);
        let mut t = self.types();
        t.visit_signature_mut(&mut f.sig);
        ch |= t.changed;
        let key = f.sig.ident.to_string();
        let body = live_tokens(&f.block);
        if self.mentions(&body) || self.taint.force.contains(&key) || inputs {
            if f.sig.constness.is_some() {
                f.block = Box::new(syn::parse_quote!({ panic!("server only") }));
            } else {
                f.block = Box::new(self.stub_body(&f.sig, &key));
                f.attrs.push(syn::parse_quote!(#[inline(never)]));
            }
            f.attrs.push(syn::parse_quote!(#[allow(unused_variables, unused_mut, unused_assignments, dead_code)]));
            ch = true;
        }
        self.done(ch, Item::Fn(f))
    }

    fn item_impl(&self, i: &syn::ItemImpl) -> Verdict {
        if let Some((p, _)) = &i.trait_
            && self.path_tainted(p)
        {
            return Verdict::Change(None);
        }
        let mut i = i.clone();
        let mut ch = self.strip_attrs(&mut i.attrs);
        let mut t = self.types();
        t.visit_generics_mut(&mut i.generics);
        t.visit_type_mut(&mut i.self_ty);
        let owner = type_key(&i.self_ty);
        if let Some((p, _)) = &mut i.trait_ {
            t.visit_path_mut(p);
        }
        let header = t.changed;
        ch |= t.changed;
        // Component body (`impl Comp { pub fn __yawn_body(self) -> ::yawn::ui::View }`):
        // instead of replacing the whole component with `trap()` on wasm32, automatically lift
        // the server-tainted subgraph via Escape-Edge Cut.
        let component = i
            .trait_
            .as_ref()
            .is_some_and(|(p, _)| p.segments.last().is_some_and(|s| s.ident == "Component"));
        if !self.taint.client_side
            && !header
            && i.items.len() == 1
            && let ImplItem::Fn(f) = &i.items[0]
            && (i.trait_.is_none() && f.sig.ident == "__yawn_body"
                || component && f.sig.ident == "render")
        {
            let name = f.sig.ident.to_string();
            let mut srv_impl = i.clone();
            let mut cli_impl = i.clone();
            if let (ImplItem::Fn(sf), ImplItem::Fn(cf)) =
                (&mut srv_impl.items[0], &mut cli_impl.items[0])
            {
                let _ = self.regions(&mut cf.block);
                let body = live_tokens(&cf.block);
                let key = format!("{owner}::{name}");
                let forced = self.taint.force.contains(&key) || self.taint.force.contains(&name);
                if !forced && self.mentions(&body) {
                    let lifted = crate::lift::lift_component(&owner, &sf.block, &cf.block, |ts| {
                        self.mentions(ts)
                    });
                    sf.block = lifted.server_block;
                    cf.block = lifted.client_block;
                    return Verdict::Lift {
                        server: srv_impl.to_token_stream(),
                        client: cli_impl.to_token_stream(),
                        logs: lifted.logs,
                    };
                }
            }
        }
        for it in i.items.iter_mut() {
            match it {
                ImplItem::Fn(f) => {
                    ch |= self.regions(&mut f.block);
                    let inputs = self.inputs_tainted(&f.sig, &f.block, header);
                    let mut t = self.types();
                    ch |= self.strip_attrs(&mut f.attrs);
                    t.visit_signature_mut(&mut f.sig);
                    let key = format!("{owner}::{}", f.sig.ident);
                    let body = live_tokens(&f.block);
                    let bad = inputs
                        || self.mentions(&body)
                        || self.taint.force.contains(&key)
                        || self.taint.force.contains(&f.sig.ident.to_string());
                    if bad {
                        f.block = if f.sig.constness.is_some() {
                            syn::parse_quote!({ panic!("server only") })
                        } else {
                            f.attrs.push(syn::parse_quote!(#[inline(never)]));
                            self.stub_body(&f.sig, &key)
                        };
                        f.attrs.push(syn::parse_quote!(#[allow(unused_variables, unused_mut, unused_assignments, dead_code)]));
                    }
                    ch |= t.changed | bad;
                }
                ImplItem::Type(ty) => {
                    let mut t = self.types();
                    t.visit_type_mut(&mut ty.ty);
                    ch |= t.changed;
                }
                ImplItem::Const(c) => {
                    let mut t = self.types();
                    t.visit_type_mut(&mut c.ty);
                    if self.mentions(&c.expr.to_token_stream()) {
                        let id = hash(&c.ident.to_string());
                        c.ty = syn::parse_quote!(::yawn::taint::ServerConst<#id>);
                        c.expr = syn::parse_quote!(::yawn::taint::ServerConst::<#id>::SENTINEL);
                        ch = true;
                    }
                    ch |= t.changed;
                }
                _ => {}
            }
        }
        self.done(ch, Item::Impl(i))
    }

    fn item_use(&self, u: &syn::ItemUse) -> Verdict {
        let mut any = false;
        let tree = self.filter_use(&u.tree, &mut Vec::new(), &mut any);
        if !any {
            return Verdict::Keep;
        }
        let mut extra = TokenStream::new();
        if matches!(u.vis, syn::Visibility::Public(_)) {
            let mut ls = Vec::new();
            leaves(&u.tree, &mut Vec::new(), &mut ls);
            for (name, full) in ls {
                if name != "*"
                    && self.import_tainted(&full)
                    && name.chars().next().is_some_and(|c| c.is_uppercase())
                {
                    let id = hash(&format!("{}::{}", full[0], full.last().unwrap()));
                    let ident = syn::Ident::new(&name, proc_macro2::Span::call_site());
                    let vis = &u.vis;
                    extra.extend(quote!(#vis type #ident = ::yawn::taint::ServerOnly<#id>;));
                }
            }
        }
        let mut ts = TokenStream::new();
        if let Some(tree) = tree {
            let mut u2 = u.clone();
            u2.tree = tree;
            ts.extend(u2.to_token_stream());
        }
        ts.extend(extra);
        if ts.is_empty() { Verdict::Change(None) } else { Verdict::Change(Some(ts)) }
    }

    fn filter_use(
        &self,
        tree: &UseTree,
        prefix: &mut Vec<String>,
        any: &mut bool,
    ) -> Option<UseTree> {
        match tree {
            UseTree::Path(p) => {
                prefix.push(p.ident.to_string());
                let inner = self.filter_use(&p.tree, prefix, any);
                prefix.pop();
                inner.map(|t| {
                    let mut p = p.clone();
                    p.tree = Box::new(t);
                    UseTree::Path(p)
                })
            }
            UseTree::Name(n) => {
                let mut full = prefix.clone();
                full.push(n.ident.to_string());
                if self.extern_tainted(&full) {
                    *any = true;
                    None
                } else {
                    Some(tree.clone())
                }
            }
            UseTree::Rename(r) => {
                let mut full = prefix.clone();
                full.push(r.ident.to_string());
                if self.extern_tainted(&full) {
                    *any = true;
                    None
                } else {
                    Some(tree.clone())
                }
            }
            UseTree::Glob(_) => {
                if self.module_tainted(prefix)
                    || prefix.first().is_some_and(|r| self.taint.crates.contains(r))
                {
                    *any = true;
                    None
                } else {
                    Some(tree.clone())
                }
            }
            UseTree::Group(g) => {
                let mut items = syn::punctuated::Punctuated::new();
                for t in &g.items {
                    if let Some(t) = self.filter_use(t, prefix, any) {
                        items.push(t);
                    }
                }
                if items.is_empty() {
                    None
                } else {
                    let mut g = g.clone();
                    g.items = items;
                    Some(UseTree::Group(g))
                }
            }
        }
    }

    fn extern_tainted(&self, full: &[String]) -> bool {
        self.module_tainted(full) || full.first().is_some_and(|r| self.taint.crates.contains(r))
    }

    fn inputs_tainted(&self, sig: &Signature, body: &syn::Block, header: bool) -> bool {
        let mut generic_names: BTreeSet<String> = BTreeSet::new();
        for p in &sig.generics.params {
            if let syn::GenericParam::Type(tp) = p {
                let mut t = self.types();
                let mut tp2 = tp.clone();
                t.visit_type_param_mut(&mut tp2);
                if t.changed {
                    generic_names.insert(tp.ident.to_string());
                }
            }
        }
        if let Some(w) = &sig.generics.where_clause {
            for pred in &w.predicates {
                if let syn::WherePredicate::Type(pt) = pred {
                    let mut t = self.types();
                    let mut pt2 = pt.clone();
                    t.visit_predicate_type_mut(&mut pt2);
                    if t.changed
                        && let Type::Path(tp) = &pt.bounded_ty
                        && let Some(id) = tp.path.get_ident()
                    {
                        generic_names.insert(id.to_string());
                    }
                }
            }
        }
        let mut names: BTreeSet<String> = BTreeSet::new();
        for a in &sig.inputs {
            match a {
                FnArg::Receiver(_) => {
                    if header {
                        names.insert("self".into());
                    }
                }
                FnArg::Typed(pt) => {
                    let mut t = self.types();
                    let mut ty = (*pt.ty).clone();
                    t.visit_type_mut(&mut ty);
                    let mentions_generic = pt
                        .ty
                        .to_token_stream()
                        .into_iter()
                        .any(|tt| matches!(tt, TokenTree::Ident(i) if generic_names.contains(&i.to_string())))
                        || type_mentions(&pt.ty, &generic_names);
                    if t.changed || mentions_generic {
                        collect_idents(&pt.pat.to_token_stream(), &mut names);
                    }
                }
            }
        }
        if names.is_empty() {
            return false;
        }
        let mut used = BTreeSet::new();
        collect_idents(&body.to_token_stream(), &mut used);
        names.iter().any(|n| used.contains(n))
    }

    fn stub_body(&self, sig: &Signature, key: &str) -> syn::Block {
        let _ = key;
        match &sig.output {
            ReturnType::Type(_, ty) => {
                if let Type::ImplTrait(it) = ty.as_ref()
                    && let Some(hidden) = hidden_type(it)
                {
                    let text = hidden.to_string();
                    if let Some(rest) = text.strip_prefix("closure") {
                        let rest: TokenStream = rest.parse().unwrap_or_default();
                        let (params, out) = split_closure(rest);
                        return syn::parse_quote!({
                            let __v = |#params| #out { ::yawn::taint::trap() };
                            __v
                        });
                    }
                    return syn::parse_quote!({
                        let __v: #hidden = ::yawn::taint::trap();
                        __v
                    });
                }
                syn::parse_quote!({ ::yawn::taint::trap() })
            }
            ReturnType::Default => syn::parse_quote!({ ::yawn::taint::trap() }),
        }
    }
}

fn hidden_type(it: &syn::TypeImplTrait) -> Option<TokenStream> {
    for b in &it.bounds {
        let TypeParamBound::Trait(tb) = b else { continue };
        let last = tb.path.segments.last()?;
        if let PathArguments::Parenthesized(p) = &last.arguments {
            let params: Vec<TokenStream> = p
                .inputs
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let id = syn::Ident::new(&format!("__a{i}"), proc_macro2::Span::call_site());
                    quote!(#id: #t)
                })
                .collect();
            let out = match &p.output {
                ReturnType::Type(_, t) => quote!(-> #t),
                ReturnType::Default => quote!(),
            };
            return Some(quote!(closure #(#params),* #out));
        }
        let assoc = |name: &str| -> Option<Type> {
            if let PathArguments::AngleBracketed(a) = &last.arguments {
                for g in &a.args {
                    if let GenericArgument::AssocType(at) = g
                        && at.ident == name
                    {
                        return Some(at.ty.clone());
                    }
                }
            }
            None
        };
        match last.ident.to_string().as_str() {
            "Iterator" | "IntoIterator" | "DoubleEndedIterator" | "ExactSizeIterator" => {
                let item = assoc("Item").map(|t| t.to_token_stream()).unwrap_or(quote!(()));
                return Some(quote!(::core::iter::Empty<#item>));
            }
            "Future" | "IntoFuture" => {
                let out = assoc("Output").map(|t| t.to_token_stream()).unwrap_or(quote!(()));
                return Some(quote!(::core::future::Pending<#out>));
            }
            "Send" | "Sync" | "Unpin" | "Sized" | "Copy" | "Clone" => continue,
            _ => return Some(quote!(::yawn::taint::ServerOnly<0u64>)),
        }
    }
    None
}

fn collect_idents(ts: &TokenStream, out: &mut BTreeSet<String>) {
    for tt in ts.clone() {
        match tt {
            TokenTree::Ident(i) => {
                out.insert(i.to_string());
            }
            TokenTree::Group(g) => collect_idents(&g.stream(), out),
            _ => {}
        }
    }
}

fn type_mentions(t: &Type, names: &BTreeSet<String>) -> bool {
    let mut set = BTreeSet::new();
    collect_idents(&t.to_token_stream(), &mut set);
    set.iter().any(|n| names.contains(n))
}

fn split_closure(ts: TokenStream) -> (TokenStream, TokenStream) {
    let mut params = TokenStream::new();
    let mut out = TokenStream::new();
    let mut in_out = false;
    let toks: Vec<TokenTree> = ts.into_iter().collect();
    let mut i = 0;
    while i < toks.len() {
        if let TokenTree::Punct(p) = &toks[i]
            && p.as_char() == '-'
            && matches!(toks.get(i + 1), Some(TokenTree::Punct(q)) if q.as_char() == '>')
        {
            in_out = true;
        }
        if in_out {
            out.extend([toks[i].clone()]);
        } else {
            params.extend([toks[i].clone()]);
        }
        i += 1;
    }
    (params, out)
}

fn type_key(t: &Type) -> String {
    match t {
        Type::Path(p) => p.path.segments.last().map(|s| s.ident.to_string()).unwrap_or_default(),
        Type::Reference(r) => type_key(&r.elem),
        _ => String::new(),
    }
}

fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Fn(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Const(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        _ => &[],
    }
}

fn item_name(item: &Item) -> String {
    match item {
        Item::Fn(f) => f.sig.ident.to_string(),
        Item::Impl(i) => format!("impl {}", type_key(&i.self_ty)),
        Item::Struct(i) => i.ident.to_string(),
        Item::Enum(i) => i.ident.to_string(),
        Item::Type(i) => i.ident.to_string(),
        Item::Const(i) => i.ident.to_string(),
        Item::Static(i) => i.ident.to_string(),
        Item::Trait(i) => i.ident.to_string(),
        Item::Use(_) => "use".into(),
        _ => String::new(),
    }
}

fn flat(items: &[Item]) -> Vec<&Item> {
    let mut v = Vec::new();
    for it in items {
        v.push(it);
        if let Item::Mod(m) = it
            && let Some((_, inner)) = &m.content
        {
            v.extend(flat(inner));
        }
    }
    v
}

fn one_line(ts: TokenStream) -> String {
    let mut out = String::new();
    print(flatten_literals(ts), &mut out);
    out.replace('\n', " ")
}

/// Tokens as text, like their `Display` but with paths written `a::b`: what reads the generated code
/// afterwards, such as the split of `yawn dev`, looks for `crate::`
fn print(ts: TokenStream, out: &mut String) {
    use proc_macro2::{Delimiter, Spacing, TokenTree};
    let mut tokens = ts.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Group(g) => {
                let (open, close) = match g.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Brace => ("{ ", "}"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::None => ("", ""),
                };
                out.push_str(open);
                print(g.stream(), out);
                out.push_str(close);
                out.push(' ');
            }
            TokenTree::Punct(p)
                if p.as_char() == ':'
                    && p.spacing() == Spacing::Joint
                    && matches!(tokens.peek(), Some(TokenTree::Punct(n)) if n.as_char() == ':') =>
            {
                tokens.next();
                // only off a name or a generic: `x : ::y` must keep its space
                let before = out.trim_end();
                if before.ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '>') {
                    out.truncate(before.len());
                }
                out.push_str("::");
            }
            TokenTree::Punct(p) => {
                out.push(p.as_char());
                if p.spacing() == Spacing::Alone {
                    out.push(' ');
                }
            }
            other => {
                out.push_str(&other.to_string());
                out.push(' ');
            }
        }
    }
}

fn gated_off(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("cfg")
            && a.to_token_stream().to_string().replace(' ', "")
                == "#[cfg(not(target_arch=\"wasm32\"))]"
    })
}

struct Regions<'a, 'b> {
    cx: &'a Cx<'b>,
    changed: bool,
}

impl VisitMut for Regions<'_, '_> {
    fn visit_expr_call_mut(&mut self, c: &mut syn::ExprCall) {
        let name = match &*c.func {
            Expr::Path(p) => p.path.segments.last().map(|s| s.ident.to_string()),
            _ => None,
        };
        let arm = match (name.as_deref(), self.cx.taint.client_side) {
            (Some("server_only" | "server_or"), false) => Some(0),
            (Some("server_or"), true) => Some(1),
            _ => None,
        };
        if let Some(arm) = arm
            && let Some(Expr::Closure(cl)) = c.args.iter_mut().nth(arm)
            && self.cx.mentions(&cl.body.to_token_stream())
        {
            *cl.body = syn::parse_quote!(::yawn::taint::trap());
            self.changed = true;
        }
        visit_mut::visit_expr_call_mut(self, c);
    }
}

struct Prune;

impl VisitMut for Prune {
    fn visit_block_mut(&mut self, b: &mut syn::Block) {
        b.stmts.retain(|s| {
            let attrs: &[Attribute] = match s {
                syn::Stmt::Local(l) => &l.attrs,
                syn::Stmt::Item(i) => item_attrs(i),
                syn::Stmt::Expr(e, _) => expr_attrs(e),
                syn::Stmt::Macro(m) => &m.attrs,
            };
            !gated_off(attrs)
        });
        visit_mut::visit_block_mut(self, b);
    }
}

fn expr_attrs(e: &syn::Expr) -> &[Attribute] {
    match e {
        syn::Expr::Block(b) => &b.attrs,
        syn::Expr::If(i) => &i.attrs,
        syn::Expr::Call(c) => &c.attrs,
        syn::Expr::MethodCall(c) => &c.attrs,
        syn::Expr::Macro(m) => &m.attrs,
        syn::Expr::Return(r) => &r.attrs,
        syn::Expr::Assign(a) => &a.attrs,
        syn::Expr::ForLoop(l) => &l.attrs,
        syn::Expr::Loop(l) => &l.attrs,
        syn::Expr::Match(m) => &m.attrs,
        syn::Expr::Unsafe(u) => &u.attrs,
        syn::Expr::While(w) => &w.attrs,
        _ => &[],
    }
}

fn live_tokens(block: &syn::Block) -> TokenStream {
    let mut b = block.clone();
    Prune.visit_block_mut(&mut b);
    b.to_token_stream()
}

fn gate_items(ts: TokenStream, gate: &str) -> String {
    match syn::parse2::<syn::File>(ts.clone()) {
        Ok(file) if file.items.len() > 1 => file
            .items
            .iter()
            .map(|it| format!("{gate} {}", one_line(it.to_token_stream())))
            .collect::<Vec<_>>()
            .join(" "),
        _ => format!("{gate} {}", one_line(ts)),
    }
}

fn flatten_literals(ts: TokenStream) -> TokenStream {
    use proc_macro2::{Group, Literal, TokenTree};
    ts.into_iter()
        .map(|tt| match tt {
            TokenTree::Group(g) => {
                let mut n = Group::new(g.delimiter(), flatten_literals(g.stream()));
                n.set_span(g.span());
                TokenTree::Group(n)
            }
            TokenTree::Literal(l) if l.to_string().contains('\n') => {
                let text = l.to_string();
                let fixed = match syn::parse_str::<syn::Lit>(&text) {
                    Ok(syn::Lit::Str(v)) => Some(Literal::string(&v.value())),
                    Ok(syn::Lit::ByteStr(v)) => Some(Literal::byte_string(&v.value())),
                    Ok(syn::Lit::CStr(v)) => Some(Literal::c_string(&v.value())),
                    _ => None,
                };
                match fixed {
                    Some(mut f) => {
                        f.set_span(l.span());
                        TokenTree::Literal(f)
                    }
                    None => TokenTree::Literal(l),
                }
            }
            other => other,
        })
        .collect()
}

enum Verdict {
    Keep,
    Change(Option<TokenStream>),
    Lift { server: TokenStream, client: TokenStream, logs: Vec<String> },
}

struct Probe<'a, 'b> {
    cx: &'a Cx<'b>,
    found: &'a mut bool,
}

impl VisitMut for Probe<'_, '_> {
    fn visit_type_path_mut(&mut self, tp: &mut syn::TypePath) {
        if tp.qself.is_none() && self.cx.path_tainted(&tp.path) {
            *self.found = true;
        }
        visit_mut::visit_type_path_mut(self, tp);
    }
}

struct Types<'a, 'b> {
    cx: &'a Cx<'b>,
    changed: bool,
    params: Vec<GenericArgument>,
}

impl Types<'_, '_> {
    fn alias_params(&mut self, g: &syn::Generics) {
        for p in &g.params {
            match p {
                syn::GenericParam::Lifetime(l) => {
                    let lt = &l.lifetime;
                    self.params.push(GenericArgument::Type(syn::parse_quote!(&#lt ())));
                }
                syn::GenericParam::Type(t) => {
                    let id = &t.ident;
                    self.params.push(GenericArgument::Type(syn::parse_quote!(#id)));
                }
                _ => {}
            }
        }
    }

    fn server_type(&mut self, p: &Path) -> Type {
        let id = hash(&self.cx.resolve_root(p).unwrap_or_default());
        let mut args: Vec<Type> = Vec::new();
        if let Some(last) = p.segments.last()
            && let PathArguments::AngleBracketed(a) = &last.arguments
        {
            for g in &a.args {
                match g {
                    GenericArgument::Type(t) => {
                        let mut t = t.clone();
                        self.visit_type_mut(&mut t);
                        args.push(t);
                    }
                    GenericArgument::Lifetime(l) => args.push(syn::parse_quote!(&#l ())),
                    _ => {}
                }
            }
        }
        for g in self.params.drain(..) {
            if let GenericArgument::Type(t) = g {
                args.push(t);
            }
        }
        if args.is_empty() {
            syn::parse_quote!(::yawn::taint::ServerOnly<#id>)
        } else {
            syn::parse_quote!(::yawn::taint::ServerOnly<#id, (#(#args,)*)>)
        }
    }
}

impl VisitMut for Types<'_, '_> {
    fn visit_type_mut(&mut self, t: &mut Type) {
        if let Type::Path(tp) = t
            && tp.qself.is_none()
            && self.cx.resolve_root(&tp.path).is_some()
        {
            let p = tp.path.clone();
            *t = self.server_type(&p);
            self.changed = true;
            return;
        }
        visit_mut::visit_type_mut(self, t);
    }

    fn visit_type_param_bound_mut(&mut self, b: &mut TypeParamBound) {
        if let TypeParamBound::Trait(tb) = b
            && let Some(key) = self.cx.resolve_root(&tb.path)
        {
            let id = hash(&key);
            tb.path = syn::parse_quote!(::yawn::taint::ServerOnlyTrait<#id>);
            self.changed = true;
            return;
        }
        visit_mut::visit_type_param_bound_mut(self, b);
    }

    fn visit_fn_arg_mut(&mut self, a: &mut FnArg) {
        visit_mut::visit_fn_arg_mut(self, a);
    }

    fn visit_expr_mut(&mut self, _: &mut Expr) {}
    fn visit_lit_mut(&mut self, _: &mut Lit) {}
    fn visit_meta_mut(&mut self, _: &mut Meta) {}
}

pub fn parses(text: &str) -> bool {
    syn::parse_file(text).is_ok()
}

pub fn parse_error(text: &str) -> Option<String> {
    syn::parse_file(text)
        .err()
        .map(|e| format!("{}:{} {}", e.span().start().line, e.span().start().column, e))
}

pub fn enclosing_fn(text: &str, line: usize) -> Option<String> {
    let file = syn::parse_file(text).ok()?;
    fn find(items: &[Item], line: usize) -> Option<String> {
        for it in items {
            let sp = it.span();
            if sp.start().line > line || sp.end().line < line {
                continue;
            }
            match it {
                Item::Fn(f) => return Some(f.sig.ident.to_string()),
                Item::Impl(i) => {
                    for ii in &i.items {
                        if let ImplItem::Fn(f) = ii {
                            let s = f.span();
                            if s.start().line <= line && s.end().line >= line {
                                return Some(format!("{}::{}", type_key(&i.self_ty), f.sig.ident));
                            }
                        }
                    }
                    return None;
                }
                Item::Mod(m) => {
                    if let Some((_, inner)) = &m.content {
                        return find(inner, line);
                    }
                }
                _ => {}
            }
        }
        None
    }
    find(&file.items, line)
}
