use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

pub const TRAP: &str = "__yawn_client_only_trap";

pub fn scan(elf: &[u8]) -> Result<crate::scan::Report, String> {
    scan_all(&[elf])
}

pub struct Graph {
    empty: bool,
    callers: HashMap<String, Vec<String>>,
    trap: bool,
}

fn graph(edges: BTreeMap<String, BTreeSet<String>>, trap: bool) -> Graph {
    let mut callers: HashMap<String, Vec<String>> = HashMap::new();
    let empty = edges.is_empty();
    for (from, tos) in edges {
        for to in tos {
            callers.entry(to).or_default().push(from.clone());
        }
    }
    Graph { empty, callers, trap }
}

pub fn read(id: u64, elf: &[u8]) -> Result<Graph, String> {
    let mut edges = BTreeMap::new();
    let trap = add_file(id, elf, &mut edges)?;
    Ok(graph(edges, trap))
}

pub fn scan_all(files: &[&[u8]]) -> Result<crate::scan::Report, String> {
    let graphs = files
        .iter()
        .enumerate()
        .map(|(n, bytes)| read(n as u64, bytes))
        .collect::<Result<Vec<_>, _>>()?;
    scan_graphs(&graphs.iter().collect::<Vec<_>>())
}

pub fn scan_graphs(graphs: &[&Graph]) -> Result<crate::scan::Report, String> {
    if !graphs.iter().any(|g| g.trap) {
        return Ok(crate::scan::Report::default());
    }
    if graphs.iter().all(|g| g.empty) {
        return Err("the binary has no relocations; link it with -Wl,--emit-relocs".into());
    }
    let mut next: HashMap<String, String> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::from([TRAP.to_string()]);
    let mut queue: VecDeque<String> = VecDeque::from([TRAP.to_string()]);
    while let Some(f) = queue.pop_front() {
        if f == "main" {
            break;
        }
        for caller in graphs.iter().filter_map(|g| g.callers.get(&f)).flatten() {
            if seen.insert(caller.clone()) {
                next.insert(caller.clone(), f.clone());
                queue.push_back(caller.clone());
            }
        }
    }
    let mut report = crate::scan::Report::default();
    if seen.contains("main") {
        let label = |raw: &str| format!("{:#}", rustc_demangle::demangle(raw));
        let mut trace = vec![label("main")];
        let mut at = "main".to_string();
        while let Some(n) = next.get(&at) {
            trace.push(label(n));
            at = n.clone();
        }
        let function = trace.get(trace.len().saturating_sub(2)).cloned().unwrap_or_default();
        report.traps.push(crate::scan::Hit { function, trace });
    }
    Ok(report)
}

fn add_file(
    n: u64,
    elf: &[u8],
    edges: &mut BTreeMap<String, BTreeSet<String>>,
) -> Result<bool, String> {
    let file = object::File::parse(elf).map_err(|e| e.to_string())?;
    if file.format() != object::BinaryFormat::Elf {
        return Err(format!("native scan reads ELF only, not {:?}", file.format()));
    }
    let x86 = match file.architecture() {
        object::Architecture::X86_64 => true,
        object::Architecture::Aarch64 | object::Architecture::Riscv64 => false,
        other => return Err(format!("native scan does not support {other:?} yet")),
    };
    let mut table: Vec<(u64, u64, String)> = Vec::new();
    let mut trap = false;
    for sym in file.symbols() {
        let name = sym.name().unwrap_or("");
        trap |= name == TRAP;
        if sym.section_index().is_some() && sym.address() != 0 && !name.is_empty() {
            table.push((sym.address(), sym.size().max(1), name.to_string()));
        }
    }
    table.sort();
    let owner = |addr: u64| -> Option<&String> {
        let i = table.partition_point(|(a, _, _)| *a <= addr).checked_sub(1)?;
        let (start, size, name) = &table[i];
        (addr < start + size).then_some(name)
    };
    let anon = |addr: u64| format!("<anonymous data {n}:{addr:x}>");
    let mut raw: Vec<(u64, Result<String, u64>)> = Vec::new();
    for sec in file.sections() {
        for (offset, rel) in sec.relocations() {
            let RelocationTarget::Symbol(target) = rel.target() else { continue };
            let Ok(sym) = file.symbol_by_index(target) else { continue };
            let to = if sym.kind() == object::SymbolKind::Section {
                let pc = if x86
                    && matches!(
                        rel.kind(),
                        object::RelocationKind::Relative | object::RelocationKind::PltRelative
                    ) {
                    4
                } else {
                    0
                };
                let Ok(addr) = u64::try_from(sym.address() as i64 + rel.addend() + pc) else {
                    continue;
                };
                owner(addr).cloned().ok_or(addr)
            } else {
                Ok(sym.name().unwrap_or("").to_string())
            };
            raw.push((offset, to));
        }
    }
    let mut starts: Vec<u64> =
        raw.iter().filter_map(|(_, to)| to.as_ref().err().copied()).collect();
    starts.sort_unstable();
    starts.dedup();
    for (site, to) in raw {
        let from = owner(site).cloned().or_else(|| {
            let i = starts.partition_point(|a| *a <= site).checked_sub(1)?;
            let start = starts[i];
            let before = table.partition_point(|(a, _, _)| *a <= site).checked_sub(1);
            let blocked = before.is_some_and(|j| table[j].0 + table[j].1 > start);
            (!blocked).then(|| anon(start))
        });
        let (Some(from), to) = (from, to.unwrap_or_else(anon)) else { continue };
        if !to.is_empty() {
            edges.entry(from).or_default().insert(to);
        }
    }
    Ok(trap || edges.contains_key(TRAP))
}

pub fn read_object(id: u64, bytes: &[u8]) -> Result<Graph, String> {
    let file = object::File::parse(bytes).map_err(|e| e.to_string())?;
    let macho = file.format() == object::BinaryFormat::MachO;
    let x86 = matches!(file.architecture(), object::Architecture::X86_64);
    let norm = |name: &str| -> String {
        if macho { name.strip_prefix('_').unwrap_or(name).to_string() } else { name.to_string() }
    };
    let mut per_section: BTreeMap<usize, Vec<(u64, u64, String)>> = BTreeMap::new();
    let mut trap = false;
    for sym in file.symbols() {
        let name = norm(sym.name().unwrap_or(""));
        trap |= name == TRAP;
        if let Some(sec) = sym.section_index()
            && !name.is_empty()
            && sym.kind() != object::SymbolKind::Section
        {
            per_section.entry(sec.0).or_default().push((sym.address(), sym.size().max(1), name));
        }
    }
    for list in per_section.values_mut() {
        list.sort();
    }
    let section_node = |index: usize| format!("<section {id}:{index}>");
    let inside = |index: usize, addr: u64| -> Option<String> {
        let list = per_section.get(&index)?;
        let i = list.partition_point(|(a, _, _)| *a <= addr).checked_sub(1)?;
        Some(list[i].2.clone())
    };
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for sec in file.sections() {
        for (offset, rel) in sec.relocations() {
            let from = inside(sec.index().0, sec.address() + offset)
                .unwrap_or_else(|| section_node(sec.index().0));
            let mut targets: Vec<String> = Vec::new();
            match rel.target() {
                RelocationTarget::Symbol(t) => {
                    let Ok(sym) = file.symbol_by_index(t) else { continue };
                    if sym.kind() == object::SymbolKind::Section
                        || sym.name().unwrap_or("").is_empty()
                    {
                        let Some(index) = sym.section_index() else { continue };
                        let pc = if x86
                            && matches!(
                                rel.kind(),
                                object::RelocationKind::Relative
                                    | object::RelocationKind::PltRelative
                            ) {
                            4
                        } else {
                            0
                        };
                        let exact = !macho && !rel.has_implicit_addend();
                        let hit = exact
                            .then(|| u64::try_from(sym.address() as i64 + rel.addend() + pc).ok())
                            .flatten()
                            .and_then(|a| inside(index.0, a));
                        match hit {
                            Some(name) => targets.push(name),
                            None => {
                                targets.push(section_node(index.0));
                                targets.extend(
                                    per_section
                                        .get(&index.0)
                                        .into_iter()
                                        .flatten()
                                        .map(|(_, _, n)| n.clone()),
                                );
                            }
                        }
                    } else {
                        targets.push(norm(sym.name().unwrap_or("")));
                    }
                }
                RelocationTarget::Section(index) => {
                    targets.push(section_node(index.0));
                    targets.extend(
                        per_section.get(&index.0).into_iter().flatten().map(|(_, _, n)| n.clone()),
                    );
                }
                _ => continue,
            }
            edges.entry(from).or_default().extend(targets);
        }
    }
    for sec in file.sections() {
        let node = section_node(sec.index().0);
        if let Some(list) = per_section.get(&sec.index().0) {
            for (_, _, n) in list {
                edges.entry(node.clone()).or_default().insert(n.clone());
            }
        }
    }
    Ok(graph(edges, trap))
}
