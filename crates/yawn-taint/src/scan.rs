use std::collections::{BTreeMap, BTreeSet, VecDeque};
use wasmparser::{Name, NameSectionReader, Operator, Parser, Payload, TypeRef};

pub const MODULE: &str = "__yawn_server_only";

#[derive(Debug, Default)]
pub struct Report {
    pub traps: Vec<Hit>,
}

#[derive(Debug)]
pub struct Hit {
    pub function: String,
    pub trace: Vec<String>,
}

pub fn scan(wasm: &[u8]) -> Result<Report, String> {
    let mut imports_funcs = 0u32;
    let mut trap_index: Option<u32> = None;
    let mut names: BTreeMap<u32, String> = BTreeMap::new();
    let mut exports: BTreeMap<u32, String> = BTreeMap::new();
    let mut bodies: Vec<(u32, BTreeSet<u32>, bool)> = Vec::new();
    let mut table: BTreeSet<u32> = BTreeSet::new();
    let mut defined = 0u32;
    for payload in Parser::new(0).parse_all(wasm) {
        match payload.map_err(|e| e.to_string())? {
            Payload::ImportSection(r) => {
                for imp in r.into_imports() {
                    let imp = imp.map_err(|e| e.to_string())?;
                    if let TypeRef::Func(_) | TypeRef::FuncExact(_) = imp.ty {
                        if imp.module == MODULE {
                            trap_index = Some(imports_funcs);
                        }
                        names
                            .entry(imports_funcs)
                            .or_insert_with(|| format!("{}::{}", imp.module, imp.name));
                        imports_funcs += 1;
                    }
                }
            }
            Payload::FunctionSection(r) => defined = r.count(),
            Payload::ExportSection(r) => {
                for e in r {
                    let e = e.map_err(|e| e.to_string())?;
                    if let wasmparser::ExternalKind::Func | wasmparser::ExternalKind::FuncExact =
                        e.kind
                    {
                        exports.insert(e.index, e.name.to_string());
                    }
                }
            }
            Payload::ElementSection(r) => {
                for e in r {
                    let e = e.map_err(|e| e.to_string())?;
                    if let wasmparser::ElementItems::Functions(f) = e.items {
                        for i in f {
                            table.insert(i.map_err(|e| e.to_string())?);
                        }
                    }
                }
            }
            Payload::CodeSectionEntry(body) => {
                let index = imports_funcs + bodies.len() as u32;
                let mut calls = BTreeSet::new();
                let mut indirect = false;
                let mut ops = body.get_operators_reader().map_err(|e| e.to_string())?;
                while !ops.eof() {
                    match ops.read().map_err(|e| e.to_string())? {
                        Operator::Call { function_index } => {
                            calls.insert(function_index);
                        }
                        Operator::ReturnCall { function_index } => {
                            calls.insert(function_index);
                        }
                        Operator::CallIndirect { .. } | Operator::ReturnCallIndirect { .. } => {
                            indirect = true;
                        }
                        Operator::RefFunc { function_index } => {
                            table.insert(function_index);
                        }
                        _ => {}
                    }
                }
                bodies.push((index, calls, indirect));
            }
            Payload::CustomSection(c) => {
                if let wasmparser::KnownCustom::Name(r) = c.as_known() {
                    collect_names(r, &mut names);
                }
            }
            _ => {}
        }
    }
    let _ = defined;
    let Some(trap) = trap_index else { return Ok(Report::default()) };
    let calls: BTreeMap<u32, &BTreeSet<u32>> = bodies.iter().map(|(i, c, _)| (*i, c)).collect();
    let indirect: BTreeSet<u32> =
        bodies.iter().filter(|(_, _, i)| *i).map(|(i, _, _)| *i).collect();
    let mut parent: BTreeMap<u32, u32> = BTreeMap::new();
    let mut seen: BTreeSet<u32> = BTreeSet::new();
    let mut queue: VecDeque<u32> = VecDeque::new();
    let plain: Vec<u32> = exports
        .iter()
        .filter(|(_, n)| !n.starts_with("_ZN") && !n.starts_with("_R"))
        .map(|(i, _)| *i)
        .collect();
    let start: Vec<u32> =
        exports.iter().filter(|(_, n)| n.starts_with("__yawn_start")).map(|(i, _)| *i).collect();
    let roots: Vec<u32> = if !start.is_empty() {
        start
    } else if plain.is_empty() {
        exports.keys().copied().collect()
    } else {
        plain
    };
    for e in roots {
        seen.insert(e);
        queue.push_back(e);
    }
    while let Some(f) = queue.pop_front() {
        let mut next: Vec<u32> =
            calls.get(&f).map(|c| c.iter().copied().collect()).unwrap_or_default();
        if indirect.contains(&f) {
            next.extend(table.iter().copied());
        }
        for n in next {
            if seen.insert(n) {
                parent.insert(n, f);
                queue.push_back(n);
            }
        }
    }
    let label = |i: u32| -> String {
        let raw = names
            .get(&i)
            .cloned()
            .or_else(|| exports.get(&i).cloned())
            .unwrap_or_else(|| format!("func[{i}]"));
        format!("{:#}", rustc_demangle::demangle(&raw))
    };
    let mut report = Report::default();
    for (f, c) in &calls {
        if c.contains(&trap) && seen.contains(f) {
            let mut trace = vec![label(*f)];
            let mut at = *f;
            while let Some(p) = parent.get(&at) {
                trace.push(label(*p));
                at = *p;
            }
            trace.reverse();
            report.traps.push(Hit { function: label(*f), trace });
        }
    }
    Ok(report)
}

fn collect_names(r: NameSectionReader<'_>, out: &mut BTreeMap<u32, String>) {
    for n in r.flatten() {
        if let Name::Function(map) = n {
            for naming in map.into_iter().flatten() {
                out.insert(naming.index, naming.name.to_string());
            }
        }
    }
}
