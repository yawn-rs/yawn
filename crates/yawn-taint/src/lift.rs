use proc_macro2::{Span, TokenStream, TokenTree};
use quote::{ToTokens, format_ident, quote};
use std::collections::{BTreeMap, BTreeSet};
use syn::visit::{self, Visit};
use syn::visit_mut::{self, VisitMut};
use syn::{Block, Expr, ExprClosure, ExprField, Ident, Member, Pat, Stmt, Type};

/// Result of lifting server-only expressions out of a component's `__yawn_body`.
pub(crate) struct LiftedBody {
    pub server_block: Block,
    pub client_block: Block,
    pub server_items: TokenStream,
    pub logs: Vec<String>,
}

/// Escape edge crossing from the server-tainted subgraph into untainted client/DOM code.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Escape {
    /// Whole local variable crosses into client code.
    Var(String),
    /// Only a field projection (`var.field`) crosses into client code; `var` itself never escapes.
    Field(String, String),
    /// Only a zero-arg method call (`var.method()`) crosses into client code; `var` itself never escapes.
    Method(String, String),
}

impl Escape {
    fn label(&self) -> String {
        match self {
            Escape::Var(v) => v.clone(),
            Escape::Field(v, f) => format!("{v}.{f}"),
            Escape::Method(v, m) => format!("{v}.{m}()"),
        }
    }

    fn expr(&self) -> Expr {
        match self {
            Escape::Var(v) => {
                let id = Ident::new(v, Span::call_site());
                syn::parse_quote!(#id)
            }
            Escape::Field(v, f) => {
                let id = Ident::new(v, Span::call_site());
                let field = Ident::new(f, Span::call_site());
                syn::parse_quote!(#id.#field)
            }
            Escape::Method(v, m) => {
                let id = Ident::new(v, Span::call_site());
                let method = Ident::new(m, Span::call_site());
                syn::parse_quote!(#id.#method().to_owned())
            }
        }
    }
}

struct LiftSpec {
    index: usize,
    owner: String,
    key_str: String,
    stmts: Vec<Stmt>,
    escapes: Vec<(Escape, Option<Type>)>,
    captures: Vec<String>,
}

impl LiftSpec {
    fn handle_ident(&self) -> Ident {
        format_ident!("__yawn_lift_{}", self.index)
    }

    fn reg_ident(&self, suffix: &str) -> Ident {
        let clean: String =
            self.owner.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
        format_ident!("__YAWN_LIFT_REG_{}_{}_{}", clean, self.index, suffix)
    }

    fn log_line(&self) -> String {
        let names: Vec<String> = self.escapes.iter().map(|(e, _)| e.label()).collect();
        format!("{} ({}) -> server", self.owner, names.join(", "))
    }

    fn return_expr(&self) -> TokenStream {
        if self.escapes.len() == 1 {
            let e = self.escapes[0].0.expr();
            quote!(#e)
        } else {
            let es: Vec<Expr> = self.escapes.iter().map(|(e, _)| e.expr()).collect();
            quote!((#(#es),*))
        }
    }

    fn client_type(&self) -> TokenStream {
        if self.escapes.len() == 1 {
            match &self.escapes[0].1 {
                Some(ty) => quote!(#ty),
                None => quote!(_),
            }
        } else {
            let tys: Vec<TokenStream> = self
                .escapes
                .iter()
                .map(|(_, ty)| match ty {
                    Some(t) => quote!(#t),
                    None => quote!(_),
                })
                .collect();
            quote!((#(#tys),*))
        }
    }

    fn server_stmt(&self) -> Stmt {
        let handle = self.handle_ident();
        let key = &self.key_str;
        let stmts = &self.stmts;
        let ret = self.return_expr();
        syn::parse_quote! {
            let #handle = ::yawn::taint::lift_server(
                concat!(module_path!(), #key),
                || {
                    #(#stmts)*
                    #ret
                },
            );
        }
    }

    fn client_stmt(&self) -> Stmt {
        let handle = self.handle_ident();
        let key = &self.key_str;
        let ty = self.client_type();
        let args = if self.captures.is_empty() {
            quote!(&())
        } else {
            let caps: Vec<Ident> =
                self.captures.iter().map(|c| Ident::new(c, Span::call_site())).collect();
            quote!(&(#(#caps.clone(),)*))
        };
        syn::parse_quote! {
            let #handle = ::yawn::taint::lift_client::<#ty, _>(
                concat!(module_path!(), #key),
                #args,
            );
        }
    }

    fn server_registration(&self) -> TokenStream {
        let key = &self.key_str;
        let stmts = &self.stmts;
        let ret = self.return_expr();
        let linux_reg = self.reg_ident("LINUX");
        let mac_reg = self.reg_ident("MAC");
        let win_reg = self.reg_ident("WIN");
        let decode = if self.captures.is_empty() {
            quote!(let _ = __raw;)
        } else {
            let caps: Vec<Ident> =
                self.captures.iter().map(|c| Ident::new(c, Span::call_site())).collect();
            quote!(let (#(#caps,)*) = ::yawn::taint::decode_lift(__raw)?;)
        };
        let handler = quote! {
            |__raw: &[u8]| -> ::core::result::Result<::std::string::String, ::std::string::String> {
                #decode
                let __out = {
                    #(#stmts)*
                    #ret
                };
                ::yawn::taint::encode_lift(&__out)
            }
        };
        quote! {
            #[cfg(all(not(target_arch = "wasm32"), target_os = "linux"))]
            #[allow(non_upper_case_globals)]
            #[used]
            #[unsafe(link_section = ".init_array")]
            pub static #linux_reg: extern "C" fn() = {
                extern "C" fn register() {
                    ::yawn::taint::register_lift(concat!(module_path!(), #key), #handler);
                }
                register
            };
            #[cfg(all(not(target_arch = "wasm32"), target_os = "macos"))]
            #[allow(non_upper_case_globals)]
            #[used]
            #[unsafe(link_section = "__DATA,__mod_init_func")]
            pub static #mac_reg: extern "C" fn() = {
                extern "C" fn register() {
                    ::yawn::taint::register_lift(concat!(module_path!(), #key), #handler);
                }
                register
            };
            #[cfg(all(not(target_arch = "wasm32"), target_os = "windows"))]
            #[allow(non_upper_case_globals)]
            #[used]
            #[unsafe(link_section = ".CRT$XCU")]
            pub static #win_reg: extern "C" fn() = {
                extern "C" fn register() {
                    ::yawn::taint::register_lift(concat!(module_path!(), #key), #handler);
                }
                register
            };
        }
    }
}

/// Attempts to automatically lift server-only expressions out of a component's `__yawn_body`.
pub(crate) fn lift_component<F>(
    owner: &str,
    server_src: &Block,
    client_src: &Block,
    is_tainted: F,
) -> LiftedBody
where
    F: Fn(&TokenStream) -> bool,
{
    if let Some(msg) = check_tainted_loop(client_src, &is_tainted) {
        let err_block: Block = syn::parse_quote!({
            compile_error!(#msg);
        });
        return LiftedBody {
            server_block: err_block.clone(),
            client_block: err_block,
            server_items: TokenStream::new(),
            logs: Vec::new(),
        };
    }

    let mut next_idx = 0usize;
    let mut specs: Vec<LiftSpec> = Vec::new();
    let mut error: Option<String> = None;
    let mut server_block = server_src.clone();
    let mut client_block = client_src.clone();

    // 1. Lift tainted subgraphs inside `memo(move || { ... })` closures, hoisting handles outside.
    hoist_memo_lifts(
        owner,
        &mut server_block,
        &mut client_block,
        &is_tainted,
        &mut next_idx,
        &mut specs,
        &mut error,
    );

    // 2. Lift top-level tainted statements in `__yawn_body` via Escape-Edge Cut.
    if error.is_none() {
        lift_block_stmts(
            owner,
            &mut server_block,
            &mut client_block,
            &is_tainted,
            &mut next_idx,
            &mut specs,
            &BTreeSet::new(),
            &mut error,
        );
    }

    if let Some(msg) = error {
        let err_block: Block = syn::parse_quote!({
            compile_error!(#msg);
        });
        return LiftedBody {
            server_block: err_block.clone(),
            client_block: err_block,
            server_items: TokenStream::new(),
            logs: Vec::new(),
        };
    }

    // 3. Safety net: if anything tainted still remains in `client_block`, fail at compile time
    //    rather than shipping a runtime `trap()` to the browser.
    let remaining = client_block.to_token_stream();
    if is_tainted(&remaining) {
        let msg = format!(
            "yawn: component `{owner}` uses server-only code that could not be automatically lifted; move it into a server fn or `yawn::server_or`"
        );
        let err_block: Block = syn::parse_quote!({
            compile_error!(#msg);
        });
        return LiftedBody {
            server_block: err_block.clone(),
            client_block: err_block,
            server_items: TokenStream::new(),
            logs: Vec::new(),
        };
    }

    let mut server_items = TokenStream::new();
    let mut logs = Vec::new();
    for spec in &specs {
        server_items.extend(spec.server_registration());
        logs.push(spec.log_line());
    }

    LiftedBody { server_block, client_block, server_items, logs }
}

/// Checks whether a loop (`for` / `while` / `loop`) contains tainted code that depends on a
/// loop-bound variable (or cannot be hoisted).
fn check_tainted_loop<F>(block: &Block, is_tainted: &F) -> Option<String>
where
    F: Fn(&TokenStream) -> bool,
{
    struct LoopChecker<'a, F> {
        is_tainted: &'a F,
        found: Option<String>,
    }
    impl<F: Fn(&TokenStream) -> bool> Visit<'_> for LoopChecker<'_, F> {
        fn visit_expr_for_loop(&mut self, node: &syn::ExprForLoop) {
            if self.found.is_some() {
                return;
            }
            if (self.is_tainted)(&node.body.to_token_stream()) {
                self.found = Some(
                    "yawn: server-only expression inside a `for` loop cannot be lifted automatically; compute it before the loop or in a server fn"
                        .to_string(),
                );
                return;
            }
            visit::visit_expr_for_loop(self, node);
        }
        fn visit_expr_while(&mut self, node: &syn::ExprWhile) {
            if self.found.is_some() {
                return;
            }
            if (self.is_tainted)(&node.body.to_token_stream()) {
                self.found = Some(
                    "yawn: server-only expression inside a `while` loop cannot be lifted automatically; compute it before the loop or in a server fn"
                        .to_string(),
                );
                return;
            }
            visit::visit_expr_while(self, node);
        }
        fn visit_expr_loop(&mut self, node: &syn::ExprLoop) {
            if self.found.is_some() {
                return;
            }
            if (self.is_tainted)(&node.body.to_token_stream()) {
                self.found = Some(
                    "yawn: server-only expression inside a `loop` cannot be lifted automatically; compute it before the loop or in a server fn"
                        .to_string(),
                );
                return;
            }
            visit::visit_expr_loop(self, node);
        }
    }
    let mut checker = LoopChecker { is_tainted, found: None };
    checker.visit_block(block);
    checker.found
}

/// Finds `let x = memo(move || { ... });` statements whose closure body contains tainted code,
/// extracts the tainted subgraph via Escape-Edge Cut, hoists the lifted handle right BEFORE the
/// `memo(...)` statement, and reads `.get()` inside the closure.
fn hoist_memo_lifts<F>(
    owner: &str,
    server_block: &mut Block,
    client_block: &mut Block,
    is_tainted: &F,
    next_idx: &mut usize,
    specs: &mut Vec<LiftSpec>,
    error: &mut Option<String>,
) where
    F: Fn(&TokenStream) -> bool,
{
    let mut outer_client_vars = BTreeSet::new();
    let mut new_server = Vec::with_capacity(server_block.stmts.len());
    let mut new_client = Vec::with_capacity(client_block.stmts.len());

    let pairs = server_block.stmts.drain(..).zip(client_block.stmts.drain(..));
    for (mut s_stmt, mut c_stmt) in pairs {
        let mut hoisted_server = Vec::new();
        let mut hoisted_client = Vec::new();

        if error.is_none()
            && let (Stmt::Local(s_loc), Stmt::Local(c_loc)) = (&mut s_stmt, &mut c_stmt)
            && let (Some(s_init), Some(c_init)) = (&mut s_loc.init, &mut c_loc.init)
            && let (Some(s_cl), Some(c_cl)) =
                (memo_closure_mut(&mut s_init.expr), memo_closure_mut(&mut c_init.expr))
            && is_tainted(&s_cl.body.to_token_stream())
            && let (Expr::Block(s_blk), Expr::Block(c_blk)) = (&mut *s_cl.body, &mut *c_cl.body)
        {
            lift_block_stmts_with_hoist(
                owner,
                &mut s_blk.block,
                &mut c_blk.block,
                is_tainted,
                next_idx,
                specs,
                &outer_client_vars,
                Some((&mut hoisted_server, &mut hoisted_client)),
                error,
            );
        }

        // Track untainted outer variables that subsequent statements may capture.
        if let Stmt::Local(loc) = &s_stmt
            && !is_tainted(&loc.to_token_stream())
        {
            collect_pat_idents(&loc.pat, &mut outer_client_vars);
        }

        new_server.extend(hoisted_server);
        new_server.push(s_stmt);
        new_client.extend(hoisted_client);
        new_client.push(c_stmt);
    }

    server_block.stmts = new_server;
    client_block.stmts = new_client;
}

fn memo_closure_mut(expr: &mut Expr) -> Option<&mut ExprClosure> {
    let Expr::Call(call) = expr else { return None };
    let Expr::Path(p) = &*call.func else { return None };
    let last = p.path.segments.last()?.ident.to_string();
    if last != "memo" || call.args.len() != 1 {
        return None;
    }
    match call.args.first_mut()? {
        Expr::Closure(cl) => Some(cl),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn lift_block_stmts<F>(
    owner: &str,
    server_block: &mut Block,
    client_block: &mut Block,
    is_tainted: &F,
    next_idx: &mut usize,
    specs: &mut Vec<LiftSpec>,
    outer_vars: &BTreeSet<String>,
    error: &mut Option<String>,
) where
    F: Fn(&TokenStream) -> bool,
{
    lift_block_stmts_with_hoist(
        owner,
        server_block,
        client_block,
        is_tainted,
        next_idx,
        specs,
        outer_vars,
        None,
        error,
    );
}

#[allow(clippy::too_many_arguments)]
fn lift_block_stmts_with_hoist<F>(
    owner: &str,
    server_block: &mut Block,
    client_block: &mut Block,
    is_tainted: &F,
    next_idx: &mut usize,
    specs: &mut Vec<LiftSpec>,
    outer_vars: &BTreeSet<String>,
    mut hoist_into: Option<(&mut Vec<Stmt>, &mut Vec<Stmt>)>,
    error: &mut Option<String>,
) where
    F: Fn(&TokenStream) -> bool,
{
    // Phase 1: classify each statement as belonging to the tainted server subgraph or client code.
    let mut server_vars: BTreeSet<String> = BTreeSet::new();
    let mut safe_bare_vars: BTreeSet<String> = BTreeSet::new();
    let mut var_types: BTreeMap<String, Option<Type>> = BTreeMap::new();
    let mut client_vars: BTreeSet<String> = outer_vars.clone();
    let mut tainted_indices: BTreeSet<usize> = BTreeSet::new();

    for (idx, stmt) in server_block.stmts.iter().enumerate() {
        if let Stmt::Local(loc) = stmt
            && let Some(init) = &loc.init
        {
            let mut bound = BTreeSet::new();
            collect_pat_idents(&loc.pat, &mut bound);
            if bound.iter().any(|b| b.starts_with("__yawn_lift_")) {
                continue;
            }
            let init_ts = init.expr.to_token_stream();
            let directly_tainted = is_tainted(&init_ts);
            let uses_server_var = mentions_any_ident(&init_ts, &server_vars);
            if directly_tainted || uses_server_var {
                tainted_indices.insert(idx);
                let inferred = pat_type(&loc.pat).or_else(|| infer_expr_type(&init.expr));
                let is_safe = inferred.as_ref().is_some_and(is_scalar_type)
                    || is_projected_from(&init.expr, &server_vars);
                for b in bound {
                    if is_safe {
                        safe_bare_vars.insert(b.clone());
                    }
                    var_types.insert(b.clone(), inferred.clone());
                    server_vars.insert(b);
                }
                continue;
            }
            client_vars.extend(bound);
        }
    }

    if tainted_indices.is_empty() {
        return;
    }

    // Phase 2: find escape edges from `server_vars` into non-tainted statements.
    // If a server var `cfg` ONLY escapes via field projections (`cfg.name`) or zero-arg method
    // calls (`cfg.name()`), lift those projections rather than `cfg`, so unused fields (like
    // `cfg.secret`) never leave the server.
    let mut bare_escapes: BTreeSet<String> = BTreeSet::new();
    let mut field_escapes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut method_escapes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for (idx, stmt) in server_block.stmts.iter().enumerate() {
        if tainted_indices.contains(&idx) {
            continue;
        }
        scan_escapes(
            stmt,
            &server_vars,
            &mut bare_escapes,
            &mut field_escapes,
            &mut method_escapes,
        );
    }

    let mut escapes: Vec<(Escape, Option<Type>)> = Vec::new();
    for var in &server_vars {
        if bare_escapes.contains(var) {
            if !safe_bare_vars.contains(var) {
                *error = Some(format!(
                    "yawn: whole server value `{var}` passed to client code in `{owner}`; project specific fields (e.g. `{var}.field`) instead"
                ));
                return;
            }
            let ty = var_types.get(var).cloned().flatten();
            escapes.push((Escape::Var(var.clone()), ty));
        } else {
            if let Some(fields) = field_escapes.get(var) {
                for f in fields {
                    escapes.push((Escape::Field(var.clone(), f.clone()), None));
                }
            }
            if let Some(methods) = method_escapes.get(var) {
                for m in methods {
                    escapes.push((Escape::Method(var.clone(), m.clone()), None));
                }
            }
        }
    }

    if escapes.is_empty() {
        // Server statements produced no value used by client code — drop them on the client.
        let kept: Vec<Stmt> = client_block
            .stmts
            .iter()
            .enumerate()
            .filter(|(i, _)| !tainted_indices.contains(i))
            .map(|(_, s)| s.clone())
            .collect();
        client_block.stmts = kept;
        return;
    }

    // Phase 3: collect untainted local variables captured by the tainted subgraph.
    let mut server_stmts: Vec<Stmt> = Vec::new();
    let mut captures_set: BTreeSet<String> = BTreeSet::new();
    let mut inner_bound: BTreeSet<String> = BTreeSet::new();
    for (idx, stmt) in server_block.stmts.iter().enumerate() {
        if tainted_indices.contains(&idx) {
            let mut used = BTreeSet::new();
            collect_all_idents(&stmt.to_token_stream(), &mut used);
            for u in used {
                if client_vars.contains(&u) && !inner_bound.contains(&u) {
                    captures_set.insert(u);
                }
            }
            if let Stmt::Local(loc) = stmt {
                collect_pat_idents(&loc.pat, &mut inner_bound);
            }
            server_stmts.push(stmt.clone());
        }
    }

    // If hoisting out of a closure (like `memo`), only hoist if none of the captures are local
    // to the closure (i.e. all captures exist in `outer_vars`).
    let can_hoist = hoist_into.is_some() && captures_set.iter().all(|c| outer_vars.contains(c));

    let index = *next_idx;
    *next_idx += 1;
    let key_str = format!("::{owner}#lift{index}");
    let spec = LiftSpec {
        index,
        owner: owner.to_string(),
        key_str,
        stmts: server_stmts,
        escapes: escapes.clone(),
        captures: captures_set.into_iter().collect(),
    };

    let handle = spec.handle_ident();
    let server_lift_stmt = spec.server_stmt();
    let client_lift_stmt = spec.client_stmt();

    // Build replacement bindings for escape edges at the point where the first tainted stmt lived.
    let first_tainted = *tainted_indices.iter().next().unwrap_or(&0);
    let mut bind_stmts: Vec<Stmt> = Vec::new();
    let mut field_replacements: BTreeMap<(String, String), Expr> = BTreeMap::new();
    let mut method_replacements: BTreeMap<(String, String), Expr> = BTreeMap::new();

    if escapes.len() == 1 {
        match &escapes[0].0 {
            Escape::Var(v) => {
                let id = Ident::new(v, Span::call_site());
                bind_stmts.push(syn::parse_quote!(let #id = #handle.get();));
            }
            Escape::Field(v, f) => {
                field_replacements.insert((v.clone(), f.clone()), syn::parse_quote!(#handle.get()));
            }
            Escape::Method(v, m) => {
                method_replacements
                    .insert((v.clone(), m.clone()), syn::parse_quote!(#handle.get()));
            }
        }
    } else {
        let tmp = format_ident!("__yawn_lift_val_{index}");
        bind_stmts.push(syn::parse_quote!(let #tmp = #handle.get();));
        for (i, (esc, _)) in escapes.iter().enumerate() {
            let idx_lit = syn::Index::from(i);
            match esc {
                Escape::Var(v) => {
                    let id = Ident::new(v, Span::call_site());
                    bind_stmts.push(syn::parse_quote!(let #id = #tmp.#idx_lit;));
                }
                Escape::Field(v, f) => {
                    field_replacements
                        .insert((v.clone(), f.clone()), syn::parse_quote!(#tmp.#idx_lit.clone()));
                }
                Escape::Method(v, m) => {
                    method_replacements
                        .insert((v.clone(), m.clone()), syn::parse_quote!(#tmp.#idx_lit.clone()));
                }
            }
        }
    }

    if can_hoist && let Some((hoist_s, hoist_c)) = hoist_into.as_mut() {
        hoist_s.push(server_lift_stmt);
        hoist_c.push(client_lift_stmt);
    }

    let rebuild = |orig: Vec<Stmt>, lift_stmt: Option<Stmt>| -> Vec<Stmt> {
        let mut out = Vec::with_capacity(orig.len());
        let mut inserted = false;
        for (idx, mut stmt) in orig.into_iter().enumerate() {
            if tainted_indices.contains(&idx) {
                if !inserted && idx == first_tainted {
                    if let Some(ls) = lift_stmt.clone() {
                        out.push(ls);
                    }
                    out.extend(bind_stmts.clone());
                    inserted = true;
                }
                continue;
            }
            if !field_replacements.is_empty() || !method_replacements.is_empty() {
                let mut repl =
                    FieldReplacer { fields: &field_replacements, methods: &method_replacements };
                repl.visit_stmt_mut(&mut stmt);
            }
            out.push(stmt);
        }
        out
    };

    let (s_in, c_in) =
        if can_hoist { (None, None) } else { (Some(spec.server_stmt()), Some(spec.client_stmt())) };
    server_block.stmts = rebuild(std::mem::take(&mut server_block.stmts), s_in);
    client_block.stmts = rebuild(std::mem::take(&mut client_block.stmts), c_in);
    specs.push(spec);
}

const IDENTITY_METHODS: &[&str] = &[
    "clone",
    "to_owned",
    "unwrap",
    "expect",
    "as_ref",
    "as_mut",
    "deref",
    "deref_mut",
    "into",
    "borrow",
    "borrow_mut",
];

/// Scans a client statement for uses of `server_vars`, distinguishing direct field projections
/// (`cfg.name`) and non-identity zero-arg method calls (`cfg.name()`) from bare uses (`cfg`).
fn scan_escapes(
    stmt: &Stmt,
    server_vars: &BTreeSet<String>,
    bare: &mut BTreeSet<String>,
    fields: &mut BTreeMap<String, BTreeSet<String>>,
    methods: &mut BTreeMap<String, BTreeSet<String>>,
) {
    struct EscapeScanner<'a> {
        server_vars: &'a BTreeSet<String>,
        bare: &'a mut BTreeSet<String>,
        fields: &'a mut BTreeMap<String, BTreeSet<String>>,
        methods: &'a mut BTreeMap<String, BTreeSet<String>>,
    }
    impl Visit<'_> for EscapeScanner<'_> {
        fn visit_expr_method_call(&mut self, node: &syn::ExprMethodCall) {
            let method = node.method.to_string();
            if node.args.is_empty()
                && node.turbofish.is_none()
                && !IDENTITY_METHODS.contains(&method.as_str())
                && let Expr::Path(p) = &*node.receiver
                && let Some(id) = p.path.get_ident()
                && self.server_vars.contains(&id.to_string())
            {
                self.methods.entry(id.to_string()).or_default().insert(method);
                return;
            }
            visit::visit_expr_method_call(self, node);
        }

        fn visit_expr_field(&mut self, node: &ExprField) {
            if let Expr::Path(p) = &*node.base
                && let Some(id) = p.path.get_ident()
                && self.server_vars.contains(&id.to_string())
                && let Member::Named(field) = &node.member
            {
                self.fields.entry(id.to_string()).or_default().insert(field.to_string());
                return;
            }
            visit::visit_expr_field(self, node);
        }

        fn visit_expr_path(&mut self, node: &syn::ExprPath) {
            if let Some(id) = node.path.get_ident()
                && self.server_vars.contains(&id.to_string())
            {
                self.bare.insert(id.to_string());
            }
            visit::visit_expr_path(self, node);
        }

        fn visit_macro(&mut self, node: &syn::Macro) {
            // Inside macros like `json!({ "label": date })` or `format!("{}", date)`,
            // scan tokens for any referenced server variable.
            scan_macro_tokens(&node.tokens, self.server_vars, self.bare, self.fields);
        }
    }
    let mut s = EscapeScanner { server_vars, bare, fields, methods };
    s.visit_stmt(stmt);
}

fn scan_macro_tokens(
    ts: &TokenStream,
    server_vars: &BTreeSet<String>,
    bare: &mut BTreeSet<String>,
    fields: &mut BTreeMap<String, BTreeSet<String>>,
) {
    let toks: Vec<TokenTree> = ts.clone().into_iter().collect();
    let mut i = 0;
    while i < toks.len() {
        match &toks[i] {
            TokenTree::Group(g) => scan_macro_tokens(&g.stream(), server_vars, bare, fields),
            TokenTree::Ident(id) => {
                let name = id.to_string();
                let prev_dot =
                    i > 0 && matches!(&toks[i - 1], TokenTree::Punct(p) if p.as_char() == '.');
                if !prev_dot && server_vars.contains(&name) {
                    if let (Some(TokenTree::Punct(p)), Some(TokenTree::Ident(f))) =
                        (toks.get(i + 1), toks.get(i + 2))
                        && p.as_char() == '.'
                    {
                        fields.entry(name).or_default().insert(f.to_string());
                        i += 2;
                    } else {
                        bare.insert(name);
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
}

struct FieldReplacer<'a> {
    fields: &'a BTreeMap<(String, String), Expr>,
    methods: &'a BTreeMap<(String, String), Expr>,
}

impl VisitMut for FieldReplacer<'_> {
    fn visit_expr_mut(&mut self, expr: &mut Expr) {
        if let Expr::MethodCall(mc) = expr
            && mc.args.is_empty()
            && mc.turbofish.is_none()
            && let Expr::Path(p) = &*mc.receiver
            && let Some(id) = p.path.get_ident()
            && let Some(rep) = self.methods.get(&(id.to_string(), mc.method.to_string()))
        {
            *expr = rep.clone();
            return;
        }
        if let Expr::Field(ef) = expr
            && let Expr::Path(p) = &*ef.base
            && let Some(id) = p.path.get_ident()
            && let Member::Named(field) = &ef.member
            && let Some(rep) = self.fields.get(&(id.to_string(), field.to_string()))
        {
            *expr = rep.clone();
            return;
        }
        visit_mut::visit_expr_mut(self, expr);
    }

    fn visit_macro_mut(&mut self, mac: &mut syn::Macro) {
        mac.tokens = replace_macro_fields(&mac.tokens, self.fields);
    }
}

fn replace_macro_fields(ts: &TokenStream, map: &BTreeMap<(String, String), Expr>) -> TokenStream {
    let toks: Vec<TokenTree> = ts.clone().into_iter().collect();
    let mut out = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        match &toks[i] {
            TokenTree::Group(g) => {
                let mut ng =
                    proc_macro2::Group::new(g.delimiter(), replace_macro_fields(&g.stream(), map));
                ng.set_span(g.span());
                out.push(TokenTree::Group(ng));
            }
            TokenTree::Ident(id) => {
                let prev_dot =
                    i > 0 && matches!(&toks[i - 1], TokenTree::Punct(p) if p.as_char() == '.');
                if !prev_dot
                    && let (Some(TokenTree::Punct(p)), Some(TokenTree::Ident(f))) =
                        (toks.get(i + 1), toks.get(i + 2))
                    && p.as_char() == '.'
                    && let Some(rep) = map.get(&(id.to_string(), f.to_string()))
                {
                    out.extend(rep.to_token_stream());
                    i += 3;
                    continue;
                }
                out.push(toks[i].clone());
            }
            other => out.push(other.clone()),
        }
        i += 1;
    }
    out.into_iter().collect()
}

fn collect_pat_idents(pat: &Pat, out: &mut BTreeSet<String>) {
    match pat {
        Pat::Ident(pi) => {
            out.insert(pi.ident.to_string());
            if let Some((_, sub)) = &pi.subpat {
                collect_pat_idents(sub, out);
            }
        }
        Pat::Type(pt) => collect_pat_idents(&pt.pat, out),
        Pat::Tuple(pt) => {
            for e in &pt.elems {
                collect_pat_idents(e, out);
            }
        }
        Pat::Struct(ps) => {
            for f in &ps.fields {
                collect_pat_idents(&f.pat, out);
            }
        }
        Pat::TupleStruct(ps) => {
            for e in &ps.elems {
                collect_pat_idents(e, out);
            }
        }
        Pat::Reference(pr) => collect_pat_idents(&pr.pat, out),
        _ => {}
    }
}

fn pat_type(pat: &Pat) -> Option<Type> {
    match pat {
        Pat::Type(pt) => Some((*pt.ty).clone()),
        _ => None,
    }
}

fn is_scalar_type(ty: &Type) -> bool {
    const SCALARS: &[&str] = &[
        "String", "bool", "char", "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32",
        "u64", "u128", "usize", "f32", "f64",
    ];
    let Type::Path(tp) = ty else { return false };
    let Some(last) = tp.path.segments.last() else { return false };
    let name = last.ident.to_string();
    if SCALARS.contains(&name.as_str()) {
        return true;
    }
    if matches!(name.as_str(), "Option" | "Vec")
        && let syn::PathArguments::AngleBracketed(args) = &last.arguments
        && args.args.len() == 1
        && let Some(syn::GenericArgument::Type(inner)) = args.args.first()
    {
        return is_scalar_type(inner);
    }
    false
}

fn is_projected_from(expr: &Expr, server_vars: &BTreeSet<String>) -> bool {
    match expr {
        Expr::Field(ef) => {
            matches!(&*ef.base, Expr::Path(p) if p.path.get_ident().is_some_and(|i| server_vars.contains(&i.to_string())))
        }
        _ => false,
    }
}

fn infer_expr_type(expr: &Expr) -> Option<Type> {
    match expr {
        Expr::MethodCall(mc) => match mc.method.to_string().as_str() {
            "to_string" | "into_string" => Some(syn::parse_quote!(::std::string::String)),
            _ => None,
        },
        Expr::Macro(m) if m.mac.path.is_ident("format") => {
            Some(syn::parse_quote!(::std::string::String))
        }
        Expr::Lit(l) => match &l.lit {
            syn::Lit::Bool(_) => Some(syn::parse_quote!(bool)),
            _ => None,
        },
        _ => None,
    }
}

fn mentions_any_ident(ts: &TokenStream, names: &BTreeSet<String>) -> bool {
    if names.is_empty() {
        return false;
    }
    let mut found = BTreeSet::new();
    collect_all_idents(ts, &mut found);
    found.iter().any(|n| names.contains(n))
}

fn collect_all_idents(ts: &TokenStream, out: &mut BTreeSet<String>) {
    for tt in ts.clone() {
        match tt {
            TokenTree::Ident(i) => {
                out.insert(i.to_string());
            }
            TokenTree::Group(g) => collect_all_idents(&g.stream(), out),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::rewrite::{Taint, parses, transform};
    use std::collections::BTreeSet;

    fn taint_with(crates: &[&str]) -> Taint {
        Taint {
            crates: crates.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>(),
            ..Default::default()
        }
    }

    #[test]
    fn lifts_chrono_out_of_memo_in_component() {
        let src = r#"
pub struct ReportPreview {}
impl ReportPreview {
    #[doc(hidden)]
    pub fn __yawn_body(self) -> ::yawn::ui::View {
        let badge = "APP";
        let components = memo(move || {
            let date = chrono::Utc::now().format("%d-%m").to_string();
            serde_json::json!({ "label": date, "badge": badge })
        });
        render(components)
    }
}
"#;
        let out = transform(src, &taint_with(&["chrono"])).expect("transform");
        assert!(parses(&out.text), "generated rust must parse:\n{}", out.text);
        assert!(!out.text.contains("taint :: trap"), "must not trap:\n{}", out.text);
        assert!(out.text.contains("lift_server"), "server must call lift_server:\n{}", out.text);
        assert!(out.text.contains("lift_client"), "client must call lift_client:\n{}", out.text);
        assert!(out.text.contains("register_lift"), "server must register lift:\n{}", out.text);
        assert_eq!(out.lifts, vec!["ReportPreview (date) -> server"]);
    }

    #[test]
    fn escape_edge_cut_keeps_config_secret_on_server() {
        let src = r#"
pub struct Banner {}
impl Banner {
    #[doc(hidden)]
    pub fn __yawn_body(self) -> ::yawn::ui::View {
        let cfg = server_cfg::load();
        let name: String = cfg.name;
        render_text(name)
    }
}
"#;
        let out = transform(src, &taint_with(&["server_cfg"])).expect("transform");
        assert!(parses(&out.text), "generated rust must parse:\n{}", out.text);
        assert_eq!(out.lifts, vec!["Banner (name) -> server"]);
        assert!(!out.text.contains("taint :: trap"));
        // The client branch must not mention `server_cfg` or `cfg`.
        let client_part = out.text.split("#[cfg(target_arch = \"wasm32\")]").nth(1).unwrap();
        let client_impl = client_part.split("__YAWN_LIFT_REG_").next().unwrap();
        assert!(!client_impl.contains("server_cfg"), "client leaked server_cfg:\n{client_impl}");
        assert!(!client_impl.contains("let cfg"), "client leaked cfg:\n{client_impl}");
    }

    #[test]
    fn escape_edge_cut_projects_direct_field_access() {
        let src = r#"
pub struct Banner {}
impl Banner {
    #[doc(hidden)]
    pub fn __yawn_body(self) -> ::yawn::ui::View {
        let cfg = server_cfg::load();
        render_text(cfg.name)
    }
}
"#;
        let out = transform(src, &taint_with(&["server_cfg"])).expect("transform");
        assert!(parses(&out.text), "generated rust must parse:\n{}", out.text);
        assert_eq!(out.lifts, vec!["Banner (cfg.name) -> server"]);
        assert!(!out.text.contains("taint :: trap"));
    }

    #[test]
    fn rejects_tainted_expression_inside_for_loop() {
        let src = r#"
pub struct List {}
impl List {
    #[doc(hidden)]
    pub fn __yawn_body(self) -> ::yawn::ui::View {
        for id in [1, 2, 3] {
            let x = sqlx::query(id);
            render(x);
        }
        empty()
    }
}
"#;
        let out = transform(src, &taint_with(&["sqlx"])).expect("transform");
        assert!(parses(&out.text), "generated rust must parse:\n{}", out.text);
        assert!(out.text.contains("compile_error !"), "expected compile_error:\n{}", out.text);
        assert!(out.lifts.is_empty());
    }

    #[test]
    fn lifts_multiple_escape_edges_as_tuple() {
        let src = r#"
pub struct Info {}
impl Info {
    #[doc(hidden)]
    pub fn __yawn_body(self) -> ::yawn::ui::View {
        let cfg = server_cfg::load();
        let title: String = cfg.title;
        let url: String = cfg.url;
        render_pair(title, url)
    }
}
"#;
        let out = transform(src, &taint_with(&["server_cfg"])).expect("transform");
        assert!(parses(&out.text), "generated rust must parse:\n{}", out.text);
        assert_eq!(out.lifts, vec!["Info (title, url) -> server"]);
        assert!(out.text.contains(".CRT$XCU"), "windows registration missing:\n{}", out.text);
    }

    #[test]
    fn escape_edge_cut_lifts_zero_arg_method_without_leaking_receiver() {
        let src = r#"
pub struct Banner {}
impl Banner {
    #[doc(hidden)]
    pub fn __yawn_body(self) -> ::yawn::ui::View {
        let cfg = server_cfg::load();
        render_text(cfg.name())
    }
}
"#;
        let out = transform(src, &taint_with(&["server_cfg"])).expect("transform");
        assert!(parses(&out.text), "generated rust must parse:\n{}", out.text);
        assert_eq!(out.lifts, vec!["Banner (cfg.name()) -> server"]);
        let client_part = out.text.split("#[cfg(target_arch = \"wasm32\")]").nth(1).unwrap();
        let client_impl = client_part.split("# [cfg (").next().unwrap();
        assert!(!client_impl.contains("cfg"), "client leaked cfg:\n{client_impl}");
    }

    #[test]
    fn escape_edge_cut_inside_closure_projects_field_only() {
        let src = r#"
pub struct Banner {}
impl Banner {
    #[doc(hidden)]
    pub fn __yawn_body(self) -> ::yawn::ui::View {
        let cfg = server_cfg::load();
        render_dyn(move || cfg.name)
    }
}
"#;
        let out = transform(src, &taint_with(&["server_cfg"])).expect("transform");
        assert!(parses(&out.text), "generated rust must parse:\n{}", out.text);
        assert_eq!(out.lifts, vec!["Banner (cfg.name) -> server"]);
        let client_part = out.text.split("#[cfg(target_arch = \"wasm32\")]").nth(1).unwrap();
        let client_impl = client_part.split("# [cfg (").next().unwrap();
        assert!(!client_impl.contains("cfg"), "client leaked cfg:\n{client_impl}");
    }

    #[test]
    fn rejects_whole_server_value_passed_by_ref_to_client_fn() {
        let src = r#"
pub struct Banner {}
impl Banner {
    #[doc(hidden)]
    pub fn __yawn_body(self) -> ::yawn::ui::View {
        let cfg = server_cfg::load();
        render_cfg(&cfg)
    }
}
"#;
        let out = transform(src, &taint_with(&["server_cfg"])).expect("transform");
        assert!(parses(&out.text), "generated rust must parse:\n{}", out.text);
        assert!(out.text.contains("compile_error !"), "expected compile_error:\n{}", out.text);
        assert!(
            out.text.contains("whole server value `cfg`"),
            "expected helpful message:\n{}",
            out.text
        );
        assert!(out.lifts.is_empty());
    }

    #[test]
    fn rejects_clone_and_to_owned_of_server_struct() {
        for call in ["cfg.clone()", "cfg.to_owned()"] {
            let src = format!(
                r#"
pub struct Banner {{}}
impl Banner {{
    #[doc(hidden)]
    pub fn __yawn_body(self) -> ::yawn::ui::View {{
        let cfg = server_cfg::load();
        let c = {call};
        render_cfg(&c)
    }}
}}
"#
            );
            let out = transform(&src, &taint_with(&["server_cfg"])).expect("transform");
            assert!(parses(&out.text), "generated rust must parse:\n{}", out.text);
            assert!(
                out.text.contains("compile_error !"),
                "expected compile_error for {call}:\n{}",
                out.text
            );
            assert!(out.lifts.is_empty());
        }
    }
}
