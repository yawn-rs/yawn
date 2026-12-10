use crate::graph::Graph;
use crate::plan::Plan;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use walrus::ir::{self, Visitor};
use walrus::{
    ConstExpr, DataKind, ElementItems, ElementKind, ExportItem, FunctionBuilder, FunctionId,
    FunctionKind, GlobalKind, ImportKind, ImportedFunction, Module, ModuleConfig,
};

pub struct Output {
    pub main: Vec<u8>,
    pub chunks: Vec<Vec<u8>>,
    pub unmatched: usize,
}

const MAIN: &str = "m";

fn sym_name(mut n: usize) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut buf = Vec::with_capacity(4);
    buf.push(b's');
    loop {
        buf.push(DIGITS[n % 62]);
        n /= 62;
        if n == 0 {
            break;
        }
    }
    String::from_utf8(buf).unwrap()
}

fn parse(bytes: &[u8]) -> Result<Module, String> {
    let mut cfg = ModuleConfig::new();
    cfg.generate_producers_section(false);
    cfg.parse(bytes).map_err(|e| e.to_string())
}

fn strip_customs(m: &mut Module) {
    let names: Vec<String> = m.customs.iter().map(|(_, c)| c.name().to_string()).collect();
    for n in names {
        if n.starts_with(".debug") || n.starts_with("reloc.") || n == "linking" {
            m.customs.remove_raw(&n);
        }
    }
}

fn leb(out: &mut Vec<u8>, mut v: usize) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// Where the parts of the bindgened module sit, read once for every chunk
pub struct Scan {
    sections: Vec<(u8, std::ops::Range<usize>)>,
    imported: u32,
    types: Vec<u32>,
    bodies: Vec<std::ops::Range<usize>>,
    /// a global is initialized with `ref.func`, which the renumbering of a chunk does not follow
    keep_all: bool,
}

struct Reader<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Reader<'a> {
    fn leb(&mut self) -> usize {
        let (mut r, mut s) = (0usize, 0);
        loop {
            let x = self.b[self.i];
            self.i += 1;
            r |= ((x & 0x7f) as usize) << s;
            s += 7;
            if x < 0x80 {
                return r;
            }
        }
    }

    fn take(&mut self, n: usize) -> &'a [u8] {
        let s = &self.b[self.i..self.i + n];
        self.i += n;
        s
    }

    fn done(&self) -> bool {
        self.i >= self.b.len()
    }
}

pub fn scan(bytes: &[u8]) -> Result<Scan, String> {
    use wasmparser::{Operator, Parser, Payload, TypeRef};
    let mut sc = Scan {
        sections: Vec::new(),
        imported: 0,
        types: Vec::new(),
        bodies: Vec::new(),
        keep_all: false,
    };
    let mut r = Reader { b: bytes, i: 8 };
    while !r.done() {
        let id = r.b[r.i];
        r.i += 1;
        let size = r.leb();
        sc.sections.push((id, r.i..r.i + size));
        r.i += size;
    }
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.map_err(|e| e.to_string())? {
            Payload::ImportSection(r) => {
                for i in r.into_imports() {
                    if matches!(i.map_err(|e| e.to_string())?.ty, TypeRef::Func(_)) {
                        sc.imported += 1;
                    }
                }
            }
            Payload::FunctionSection(r) => {
                for t in r {
                    sc.types.push(t.map_err(|e| e.to_string())?);
                }
            }
            Payload::GlobalSection(r) => {
                for g in r {
                    let g = g.map_err(|e| e.to_string())?;
                    for op in g.init_expr.get_operators_reader() {
                        if matches!(op.map_err(|e| e.to_string())?, Operator::RefFunc { .. }) {
                            sc.keep_all = true;
                        }
                    }
                }
            }
            Payload::CodeSectionEntry(b) => sc.bodies.push(b.range()),
            _ => {}
        }
    }
    Ok(sc)
}

fn put(out: &mut Vec<u8>, v: usize) {
    leb(out, v);
}

/// `body` with the function every `call`, `return_call` and `ref.func` names given its new index
fn renumber(
    bytes: &[u8],
    range: &std::ops::Range<usize>,
    new_of: &dyn Fn(u32) -> u32,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    use wasmparser::{BinaryReader, FunctionBody, Operator};
    let body = FunctionBody::new(BinaryReader::new(&bytes[range.clone()], range.start));
    let ops = body.get_operators_reader().map_err(|e| e.to_string())?;
    let mut items: Vec<(Option<u32>, usize)> = Vec::new();
    for item in ops.into_iter_with_offsets() {
        let (op, off) = item.map_err(|e| e.to_string())?;
        let target = match op {
            Operator::Call { function_index }
            | Operator::ReturnCall { function_index }
            | Operator::RefFunc { function_index } => Some(function_index),
            _ => None,
        };
        items.push((target, off));
    }
    let mut at = range.start;
    for (k, (target, off)) in items.iter().enumerate() {
        let Some(target) = target else { continue };
        let end = items.get(k + 1).map_or(range.end, |n| n.1);
        out.extend_from_slice(&bytes[at..off + 1]);
        put(out, new_of(*target) as usize);
        at = end;
    }
    out.extend_from_slice(&bytes[at..range.end]);
    Ok(())
}

/// The names of the functions that stay, under their new indices
fn rename(body: &[u8], new_of: &dyn Fn(u32) -> Option<u32>, out: &mut Vec<u8>) {
    let mut r = Reader { b: body, i: 0 };
    while !r.done() {
        let id = r.b[r.i];
        r.i += 1;
        let size = r.leb();
        let content = r.take(size);
        let mut sub: Vec<u8> = Vec::new();
        match id {
            1 => {
                let mut c = Reader { b: content, i: 0 };
                let mut kept: Vec<(u32, &[u8])> = Vec::new();
                for _ in 0..c.leb() {
                    let idx = c.leb() as u32;
                    let from = c.i;
                    let len = c.leb();
                    c.take(len);
                    if let Some(n) = new_of(idx) {
                        kept.push((n, &content[from..c.i]));
                    }
                }
                put(&mut sub, kept.len());
                for (n, name) in kept {
                    put(&mut sub, n as usize);
                    sub.extend_from_slice(name);
                }
            }
            2 => {
                let mut c = Reader { b: content, i: 0 };
                let mut kept: Vec<(u32, &[u8])> = Vec::new();
                for _ in 0..c.leb() {
                    let idx = c.leb() as u32;
                    let from = c.i;
                    for _ in 0..c.leb() {
                        c.leb();
                        let len = c.leb();
                        c.take(len);
                    }
                    if let Some(n) = new_of(idx) {
                        kept.push((n, &content[from..c.i]));
                    }
                }
                put(&mut sub, kept.len());
                for (n, locals) in kept {
                    put(&mut sub, n as usize);
                    sub.extend_from_slice(locals);
                }
            }
            _ => sub.extend_from_slice(content),
        }
        out.push(id);
        put(out, sub.len());
        out.extend_from_slice(&sub);
    }
}

/// The module cut down to what a chunk needs: the functions in `keep` with their bodies, the ones in
/// `needs` as empty stubs the chunk turns into imports, the imports, and nothing else of the code.
/// Parsing is what a chunk costs, and it is proportional to the functions the module has. The second
/// value gives the index each function had in the original module, by its new index
fn hollow(
    bytes: &[u8],
    sc: &Scan,
    keep: &BTreeSet<u32>,
    needs: &BTreeSet<u32>,
) -> Result<(Vec<u8>, Vec<u32>), String> {
    let defined = sc.imported..sc.imported + sc.bodies.len() as u32;
    let retained: Vec<u32> = if sc.keep_all {
        defined.clone().collect()
    } else {
        keep.union(needs).copied().filter(|o| defined.contains(o)).collect()
    };
    let new_of_defined: HashMap<u32, u32> =
        retained.iter().enumerate().map(|(j, o)| (*o, sc.imported + j as u32)).collect();
    let new_of = |o: u32| if o < sc.imported { o } else { new_of_defined[&o] };
    let old_of_new: Vec<u32> = (0..sc.imported).chain(retained.iter().copied()).collect();

    let mut out = bytes[..8].to_vec();
    for (id, range) in &sc.sections {
        let body = &bytes[range.clone()];
        let mut section = Vec::new();
        match id {
            0 => {
                let mut r = Reader { b: body, i: 0 };
                let len = r.leb();
                let name = r.take(len);
                if name.starts_with(b".debug") || name.starts_with(b"reloc.") || name == b"linking"
                {
                    continue;
                }
                if name == b"name" {
                    section.extend_from_slice(&body[..r.i]);
                    let map = |o: u32| {
                        if o < sc.imported { Some(o) } else { new_of_defined.get(&o).copied() }
                    };
                    rename(&body[r.i..], &map, &mut section);
                } else {
                    section.extend_from_slice(body);
                }
            }
            3 => {
                put(&mut section, retained.len());
                for o in &retained {
                    put(&mut section, sc.types[(o - sc.imported) as usize] as usize);
                }
            }
            7..=9 => continue,
            10 => {
                put(&mut section, retained.len());
                for o in &retained {
                    if keep.contains(o) {
                        let range = &sc.bodies[(o - sc.imported) as usize];
                        let mut b = Vec::new();
                        renumber(bytes, range, &new_of, &mut b)?;
                        put(&mut section, b.len());
                        section.extend_from_slice(&b);
                    } else {
                        section.extend_from_slice(&[3, 0, 0, 0x0b]);
                    }
                }
            }
            _ => section.extend_from_slice(body),
        }
        out.push(*id);
        put(&mut out, section.len());
        out.extend_from_slice(&section);
    }
    Ok((out, old_of_new))
}

struct Used(std::collections::HashSet<FunctionId>);

impl<'i> Visitor<'i> for Used {
    fn visit_function_id(&mut self, f: &FunctionId) {
        self.0.insert(*f);
    }
}

struct UsedTypes(std::collections::HashSet<walrus::TypeId>);

impl<'i> Visitor<'i> for UsedTypes {
    fn visit_type_id(&mut self, t: &walrus::TypeId) {
        self.0.insert(*t);
    }
}

struct Callees<'a> {
    ids: &'a HashMap<FunctionId, u32>,
    out: BTreeSet<u32>,
}

impl<'a, 'i> Visitor<'i> for Callees<'a> {
    fn visit_function_id(&mut self, f: &FunctionId) {
        if let Some(o) = self.ids.get(f) {
            self.out.insert(*o);
        }
    }
}

fn callees(m: &Module, ids: &HashMap<FunctionId, u32>, f: FunctionId) -> BTreeSet<u32> {
    let mut v = Callees { ids, out: BTreeSet::new() };
    if let FunctionKind::Local(l) = &m.funcs.get(f).kind {
        ir::dfs_in_order(&mut v, l, l.entry_block());
    }
    v.out
}

fn i32_expr(v: u32) -> ConstExpr {
    ConstExpr::Value(ir::Value::I32(v as i32))
}

pub fn split(bindgened: &[u8], g: &Graph, plan: &Plan) -> Result<Output, String> {
    let scanned = scan(bindgened)?;
    let mut base = parse(bindgened)?;
    strip_customs(&mut base);
    let order: Vec<FunctionId> = base.funcs.iter().map(|f| f.id()).collect();
    let ord_of: HashMap<FunctionId, u32> =
        order.iter().enumerate().map(|(i, f)| (*f, i as u32)).collect();

    let mut by_name: HashMap<&str, Vec<u32>> = HashMap::new();
    for (i, f) in base.funcs.iter().enumerate() {
        if let Some(n) = &f.name {
            by_name.entry(n.as_str()).or_default().push(i as u32);
        }
    }

    let mut owner: HashMap<u32, usize> = HashMap::new();
    let mut unmatched = 0usize;
    let mut chunk_funcs: Vec<BTreeSet<u32>> = vec![BTreeSet::new(); plan.chunks.len()];
    for c in &plan.chunks {
        for idx in &c.funcs {
            let hit = g.func_name.get(idx).and_then(|n| by_name.get(n.as_str()));
            match hit {
                Some(v) if v.len() == 1 => {
                    let o = v[0];
                    if matches!(base.funcs.get(order[o as usize]).kind, FunctionKind::Local(_)) {
                        owner.insert(o, c.id);
                        chunk_funcs[c.id].insert(o);
                    }
                }
                _ => unmatched += 1,
            }
        }
    }
    // a route's entry must stay addressable from the router, so it is always a stub in main
    let mut entry_ords: BTreeSet<u32> = BTreeSet::new();
    for r in &plan.routes {
        if let Some(v) = g.func_name.get(&r.entry).and_then(|n| by_name.get(n.as_str()))
            && v.len() == 1
        {
            entry_ords.insert(v[0]);
        }
    }

    // who calls what, in terms of the bindgened module
    let mut callee_sets: HashMap<u32, BTreeSet<u32>> = HashMap::new();
    for (o, f) in order.iter().enumerate() {
        callee_sets.insert(o as u32, callees(&base, &ord_of, *f));
    }

    // functions that something outside their own chunk calls or takes the address of
    let mut stubbed: BTreeSet<u32> =
        entry_ords.iter().copied().filter(|o| owner.contains_key(o)).collect();
    for (caller, set) in &callee_sets {
        let cc = owner.get(caller).copied();
        for callee in set {
            if let Some(oc) = owner.get(callee)
                && Some(*oc) != cc
            {
                stubbed.insert(*callee);
            }
        }
    }
    for e in base.exports.iter() {
        if let ExportItem::Function(f) = e.item {
            let o = ord_of[&f];
            if owner.contains_key(&o) {
                stubbed.insert(o);
            }
        }
    }

    // the function table and where each stub gets its slot
    let table_id = base
        .tables
        .iter()
        .find(|t| t.element_ty == walrus::RefType::FUNCREF && !t.elem_segments.is_empty())
        .or_else(|| base.tables.iter().find(|t| t.element_ty == walrus::RefType::FUNCREF))
        .map(|t| t.id())
        .ok_or("the module has no function table")?;
    let table_base = base.tables.get(table_id).initial as u32;
    let slot_of: BTreeMap<u32, u32> =
        stubbed.iter().enumerate().map(|(i, o)| (*o, table_base + i as u32)).collect();

    // the slots the module's own element segments give to moved functions
    let mut elem_slots: Vec<(u32, u32)> = Vec::new();
    for e in base.elements.iter() {
        if let ElementKind::Active { table, offset: ConstExpr::Value(ir::Value::I32(off)) } =
            &e.kind
        {
            if *table != table_id {
                continue;
            }
            if let ElementItems::Functions(fs) = &e.items {
                for (i, f) in fs.iter().enumerate() {
                    let o = ord_of[f];
                    if owner.contains_key(&o) {
                        elem_slots.push((*off as u32 + i as u32, o));
                    }
                }
            }
        }
    }

    // what every chunk needs from main: callees it does not hold itself
    let mut imports_of: Vec<BTreeSet<u32>> = vec![BTreeSet::new(); plan.chunks.len()];
    for c in &plan.chunks {
        for f in &chunk_funcs[c.id] {
            for callee in &callee_sets[f] {
                if !chunk_funcs[c.id].contains(callee) {
                    imports_of[c.id].insert(*callee);
                }
            }
        }
    }
    let mut main_exports: BTreeSet<u32> = BTreeSet::new();
    for s in &imports_of {
        main_exports.extend(s.iter().copied());
    }
    let export_names: HashMap<u32, String> =
        main_exports.iter().enumerate().map(|(rank, o)| (*o, sym_name(rank))).collect();

    let width = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).min(4);
    let mut chunks: Vec<Vec<u8>> = Vec::with_capacity(plan.chunks.len());
    for batch in plan.chunks.chunks(width) {
        let done: Vec<Result<Vec<u8>, String>> = std::thread::scope(|scope| {
            let jobs: Vec<_> = batch
                .iter()
                .map(|c| {
                    let (funcs, needs, data) =
                        (&chunk_funcs[c.id], &imports_of[c.id], &plan.chunks[c.id].data);
                    let (elem_slots, slot_of, owner, scanned, export_names) =
                        (&elem_slots, &slot_of, &owner, &scanned, &export_names);
                    scope.spawn(move || {
                        emit_chunk(
                            bindgened,
                            scanned,
                            c.id,
                            funcs,
                            needs,
                            data,
                            elem_slots,
                            slot_of,
                            owner,
                            export_names,
                        )
                    })
                })
                .collect();
            jobs.into_iter()
                .map(|j| j.join().unwrap_or_else(|_| Err("a chunk thread panicked".into())))
                .collect()
        });
        for r in done {
            chunks.push(r?);
        }
    }

    let mut main = base;
    let main_order = order;
    for (o, f) in main_order.iter().enumerate() {
        let o = o as u32;
        if !owner.contains_key(&o) {
            continue;
        }
        let ty = main.funcs.get(*f).ty();
        let (params, results) = {
            let t = main.types.get(ty);
            (t.params().to_vec(), t.results().to_vec())
        };
        let mut b = FunctionBuilder::new(&mut main.types, &params, &results);
        let args: Vec<_> = params.iter().map(|p| main.locals.add(*p)).collect();
        if let Some(slot) = slot_of.get(&o) {
            let mut body = b.func_body();
            for a in &args {
                body.local_get(*a);
            }
            body.i32_const(*slot as i32).call_indirect(ty, table_id);
        } else {
            b.func_body().unreachable();
        }
        main.funcs.get_mut(*f).kind = FunctionKind::Local(b.local_func(args));
    }

    // moved data is zeroed here; the chunk writes it back when it loads
    let mut ranges: Vec<(u32, u32)> =
        plan.chunks.iter().flat_map(|c| c.data.iter().copied()).collect();
    ranges.sort();
    let data_ids: Vec<_> = main.data.iter().map(|d| d.id()).collect();
    for did in data_ids {
        let d = main.data.get_mut(did);
        let DataKind::Active { offset: ConstExpr::Value(ir::Value::I32(off)), .. } = &d.kind else {
            continue;
        };
        let (start, end) = (*off as u32, *off as u32 + d.value.len() as u32);
        let first = ranges.partition_point(|(a, s)| a + s <= start);
        for (a, s) in &ranges[first..] {
            if *a >= end {
                break;
            }
            let from = a.max(&start) - start;
            let to = (a + s).min(end) - start;
            d.value[from as usize..to as usize].fill(0);
        }
    }

    {
        let t = main.tables.get_mut(table_id);
        t.initial += slot_of.len() as u64;
        if let Some(m) = &mut t.maximum {
            *m += slot_of.len() as u64;
        }
    }

    for o in &main_exports {
        main.exports.add(&export_names[o], main_order[*o as usize]);
    }
    let mem = main.memories.iter().next().map(|m| m.id());
    if let Some(m) = mem {
        main.exports.add("_m", m);
    }
    let tables: Vec<_> = main.tables.iter().map(|t| t.id()).collect();
    for (i, t) in tables.iter().enumerate() {
        main.exports.add(&format!("_t{i}"), *t);
    }
    let globals: Vec<_> = main.globals.iter().map(|g| g.id()).collect();
    for (i, gl) in globals.iter().enumerate() {
        main.exports.add(&format!("_g{i}"), *gl);
    }

    Ok(Output { main: main.emit_wasm(), chunks, unmatched })
}

#[allow(clippy::too_many_arguments)]
fn emit_chunk(
    bindgened: &[u8],
    scanned: &Scan,
    id: usize,
    funcs: &BTreeSet<u32>,
    needs: &BTreeSet<u32>,
    data: &[(u32, u32)],
    elem_slots: &[(u32, u32)],
    slot_of: &BTreeMap<u32, u32>,
    owner: &HashMap<u32, usize>,
    export_names: &HashMap<u32, String>,
) -> Result<Vec<u8>, String> {
    let (hollow, old_of_new) = hollow(bindgened, scanned, funcs, needs)?;
    let new_of: HashMap<u32, u32> =
        old_of_new.iter().enumerate().map(|(n, o)| (*o, n as u32)).collect();
    let mut m = parse(&hollow)?;
    strip_customs(&mut m);
    let order: Vec<FunctionId> = m.funcs.iter().map(|f| f.id()).collect();

    // the bytes of the data this chunk owns, read before the segments go
    let mut pieces: Vec<(u32, Vec<u8>)> = Vec::new();
    for (addr, size) in data {
        let mut bytes = vec![0u8; *size as usize];
        for d in m.data.iter() {
            if let DataKind::Active { offset: ConstExpr::Value(ir::Value::I32(off)), .. } = &d.kind
            {
                let (s, e) = (*off as u32, *off as u32 + d.value.len() as u32);
                let (a, b) = ((*addr).max(s), (addr + size).min(e));
                if a < b {
                    bytes[(a - addr) as usize..(b - addr) as usize]
                        .copy_from_slice(&d.value[(a - s) as usize..(b - s) as usize]);
                }
            }
        }
        pieces.push((*addr, bytes));
    }

    let datas: Vec<_> = m.data.iter().map(|d| d.id()).collect();
    for d in datas {
        m.data.delete(d);
    }
    let elems: Vec<_> = m.elements.iter().map(|e| e.id()).collect();
    for e in elems {
        m.elements.delete(e);
    }
    let exports: Vec<_> = m.exports.iter().map(|e| e.id()).collect();
    for e in exports {
        m.exports.delete(e);
    }
    m.start = None;

    let table_id = m
        .tables
        .iter()
        .find(|t| t.element_ty == walrus::RefType::FUNCREF)
        .map(|t| t.id())
        .ok_or("no function table")?;
    let mem = m.memories.iter().next().map(|x| x.id());

    for (n, f) in order.iter().enumerate() {
        let o = old_of_new[n];
        if funcs.contains(&o) {
            continue;
        }
        let is_local = matches!(m.funcs.get(*f).kind, FunctionKind::Local(_));
        if !is_local {
            continue;
        }
        if needs.contains(&o) {
            let ty = m.funcs.get(*f).ty();
            let imp = m.imports.add(MAIN, &export_names[&o], ImportKind::Function(*f));
            m.funcs.get_mut(*f).kind = FunctionKind::Import(ImportedFunction { import: imp, ty });
        } else {
            m.funcs.delete(*f);
        }
    }

    if let Some(mem) = mem {
        let imp = m.imports.add(MAIN, "_m", ImportKind::Memory(mem));
        m.memories.get_mut(mem).import = Some(imp);
        pieces.sort_by_key(|p| p.0);
        let mut merged: Vec<(u32, Vec<u8>)> = Vec::new();
        for (addr, bytes) in pieces {
            match merged.last_mut() {
                Some((start, run)) if *start + run.len() as u32 == addr => run.extend(bytes),
                _ => merged.push((addr, bytes)),
            }
        }
        for (addr, bytes) in merged {
            m.data.add(DataKind::Active { memory: mem, offset: i32_expr(addr) }, bytes);
        }
    }
    let tables: Vec<_> = m.tables.iter().map(|t| t.id()).collect();
    for (i, t) in tables.iter().enumerate() {
        let imp = m.imports.add(MAIN, &format!("_t{i}"), ImportKind::Table(*t));
        let tb = m.tables.get_mut(*t);
        tb.import = Some(imp);
        if *t == table_id {
            tb.initial += slot_of.len() as u64;
            if let Some(max) = &mut tb.maximum {
                *max += slot_of.len() as u64;
            }
        }
    }
    let globals: Vec<_> = m.globals.iter().map(|g| g.id()).collect();
    for (i, gl) in globals.iter().enumerate() {
        let imp = m.imports.add(MAIN, &format!("_g{i}"), ImportKind::Global(*gl));
        m.globals.get_mut(*gl).kind = GlobalKind::Import(imp);
    }

    // an import nothing left in the chunk calls is dead weight in every chunk
    let mut used = Used(std::collections::HashSet::new());
    for f in m.funcs.iter() {
        if let FunctionKind::Local(l) = &f.kind {
            ir::dfs_in_order(&mut used, l, l.entry_block());
        }
    }
    for (_, f) in elem_slots {
        if owner.get(f) == Some(&id) {
            used.0.insert(order[new_of[f] as usize]);
        }
    }
    for o in funcs {
        used.0.insert(order[new_of[o] as usize]);
    }
    let dead: Vec<(FunctionId, walrus::ImportId)> = m
        .funcs
        .iter()
        .filter_map(|f| match &f.kind {
            FunctionKind::Import(i) if !used.0.contains(&f.id()) => Some((f.id(), i.import)),
            _ => None,
        })
        .collect();
    for (f, import) in dead {
        m.funcs.delete(f);
        m.imports.delete(import);
    }

    // the same for types: a chunk keeps the signatures of its own functions and imports only
    let mut types = UsedTypes(std::collections::HashSet::new());
    for f in m.funcs.iter() {
        types.0.insert(f.ty());
        if let FunctionKind::Local(l) = &f.kind {
            ir::dfs_in_order(&mut types, l, l.entry_block());
        }
    }
    let unused: Vec<walrus::TypeId> =
        m.types.iter().map(|t| t.id()).filter(|t| !types.0.contains(t)).collect();
    for t in unused {
        m.types.delete(t);
    }

    let mut entries: Vec<(u32, FunctionId)> = Vec::new();
    for (slot, o) in elem_slots {
        if owner.get(o) == Some(&id) {
            entries.push((*slot, order[new_of[o] as usize]));
        }
    }
    for o in funcs {
        if let Some(slot) = slot_of.get(o) {
            entries.push((*slot, order[new_of[o] as usize]));
        }
    }
    entries.sort_by_key(|e| e.0);
    let mut i = 0;
    while i < entries.len() {
        let mut j = i + 1;
        while j < entries.len() && entries[j].0 == entries[j - 1].0 + 1 {
            j += 1;
        }
        let items: Vec<FunctionId> = entries[i..j].iter().map(|e| e.1).collect();
        m.elements.add(
            ElementKind::Active { table: table_id, offset: i32_expr(entries[i].0) },
            ElementItems::Functions(items),
        );
        i = j;
    }
    Ok(m.emit_wasm())
}
