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

fn skip_section(sec: &object::Section<'_, '_>) -> bool {
    matches!(
        sec.kind(),
        object::SectionKind::Metadata
            | object::SectionKind::Debug
            | object::SectionKind::DebugString
            | object::SectionKind::Linker
            | object::SectionKind::Note
            | object::SectionKind::OtherString
    ) || matches!(sec.name(), Ok(".eh_frame" | ".eh_frame_hdr" | ".gcc_except_table"))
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
    let owner = |addr: u64| -> Option<&(u64, u64, String)> {
        let i = table.partition_point(|(a, _, _)| *a <= addr).checked_sub(1)?;
        let entry = &table[i];
        (addr < entry.0 + entry.1).then_some(entry)
    };
    let anon = |addr: u64| format!("<anonymous data {n}:{addr:x}>");
    enum Target {
        Named(String),
        Anon(u64),
        // PC-relative relocation in a non-text section targeting a section symbol
        // (e.g. PIC jump tables and LLVM relative lookup tables in .rodata).
        // Each entry encodes `target - table_base` via `S + A - site`, so
        // `S + A = target + (site - table_base)`. Resolve once `table_base` is known.
        RelData(i64),
    }
    let mut raw: Vec<(u64, Target)> = Vec::new();
    for sec in file.sections() {
        if skip_section(&sec) {
            continue;
        }
        let is_text = sec.kind() == object::SectionKind::Text;
        for (offset, rel) in sec.relocations() {
            let RelocationTarget::Symbol(target) = rel.target() else { continue };
            let Ok(sym) = file.symbol_by_index(target) else { continue };
            let to = if sym.kind() == object::SymbolKind::Section {
                let is_rel = matches!(
                    rel.kind(),
                    object::RelocationKind::Relative | object::RelocationKind::PltRelative
                );
                if !is_text && is_rel {
                    Target::RelData(sym.address() as i64 + rel.addend())
                } else {
                    let pc = if x86 && is_text && is_rel { 4 } else { 0 };
                    let Ok(addr) = u64::try_from(sym.address() as i64 + rel.addend() + pc) else {
                        continue;
                    };
                    match owner(addr) {
                        Some((_, _, name)) => Target::Named(name.clone()),
                        None => Target::Anon(addr),
                    }
                }
            } else {
                Target::Named(sym.name().unwrap_or("").to_string())
            };
            raw.push((offset, to));
        }
    }
    let mut starts: Vec<u64> = raw
        .iter()
        .filter_map(|(_, to)| match to {
            Target::Anon(addr) => Some(*addr),
            _ => None,
        })
        .collect();
    starts.sort_unstable();
    starts.dedup();
    let owner_with_base = |site: u64| -> Option<(String, u64)> {
        if let Some((start, _, name)) = owner(site) {
            return Some((name.clone(), *start));
        }
        let i = starts.partition_point(|a| *a <= site).checked_sub(1)?;
        let start = starts[i];
        let before = table.partition_point(|(a, _, _)| *a <= site).checked_sub(1);
        let blocked = before.is_some_and(|j| table[j].0 + table[j].1 > start);
        (!blocked).then(|| (anon(start), start))
    };
    for (site, to) in raw {
        let Some((from, base)) = owner_with_base(site) else { continue };
        let to = match to {
            Target::Named(name) => name,
            Target::Anon(addr) => anon(addr),
            Target::RelData(sa) => {
                let Ok(addr) = u64::try_from(sa - (site - base) as i64) else { continue };
                owner(addr).map(|(_, _, name)| name.clone()).unwrap_or_else(|| anon(addr))
            }
        };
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
    let inside = |index: usize, addr: u64| -> Option<(u64, String)> {
        let list = per_section.get(&index)?;
        let i = list.partition_point(|(a, _, _)| *a <= addr).checked_sub(1)?;
        Some((list[i].0, list[i].2.clone()))
    };
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for sec in file.sections() {
        if skip_section(&sec) {
            continue;
        }
        let is_text = sec.kind() == object::SectionKind::Text;
        for (offset, rel) in sec.relocations() {
            let site = sec.address() + offset;
            let (base, from) = inside(sec.index().0, site)
                .unwrap_or_else(|| (sec.address(), section_node(sec.index().0)));
            let mut targets: Vec<String> = Vec::new();
            match rel.target() {
                RelocationTarget::Symbol(t) => {
                    let Ok(sym) = file.symbol_by_index(t) else { continue };
                    if sym.kind() == object::SymbolKind::Section
                        || sym.name().unwrap_or("").is_empty()
                    {
                        let Some(index) = sym.section_index() else { continue };
                        let is_rel = matches!(
                            rel.kind(),
                            object::RelocationKind::Relative | object::RelocationKind::PltRelative
                        );
                        let adjust = if is_text {
                            if x86 && is_rel { 4 } else { 0 }
                        } else if is_rel {
                            -((site - base) as i64)
                        } else {
                            0
                        };
                        let exact = !macho && !rel.has_implicit_addend();
                        let hit = exact
                            .then(|| {
                                u64::try_from(sym.address() as i64 + rel.addend() + adjust).ok()
                            })
                            .flatten()
                            .and_then(|a| inside(index.0, a).map(|(_, name)| name));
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
        if skip_section(&sec) {
            continue;
        }
        let node = section_node(sec.index().0);
        if let Some(list) = per_section.get(&sec.index().0) {
            for (_, _, n) in list {
                edges.entry(node.clone()).or_default().insert(n.clone());
            }
        }
    }
    Ok(graph(edges, trap))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a minimal x86_64 ELF64 with `.text` (at 0x2000), `.rodata` (at 0x1000),
    /// `.symtab`, `.strtab`, `.shstrtab`, `.rela.text`, and `.rela.rodata`.
    fn build_elf(
        syms: &[(&str, u16, u64, u64, u8)], // (name, shndx, value, size, info)
        rela_text: &[(u64, u32, u32, i64)], // (offset, sym_idx, r_type, addend)
        rela_rodata: &[(u64, u32, u32, i64)],
    ) -> Vec<u8> {
        const ET_DYN: u16 = 3;
        const EM_X86_64: u16 = 62;
        const SHT_PROGBITS: u32 = 1;
        const SHT_SYMTAB: u32 = 2;
        const SHT_STRTAB: u32 = 3;
        const SHT_RELA: u32 = 4;
        const SHF_ALLOC: u64 = 2;
        const SHF_EXECINSTR: u64 = 4;

        let mut shstrtab = vec![0u8];
        let mut add_shstr = |s: &str| -> u32 {
            let off = shstrtab.len() as u32;
            shstrtab.extend_from_slice(s.as_bytes());
            shstrtab.push(0);
            off
        };
        let sh_rodata = add_shstr(".rodata");
        let sh_text = add_shstr(".text");
        let sh_symtab = add_shstr(".symtab");
        let sh_strtab = add_shstr(".strtab");
        let sh_rela_text = add_shstr(".rela.text");
        let sh_rela_rodata = add_shstr(".rela.rodata");
        let sh_shstrtab = add_shstr(".shstrtab");

        let mut strtab = vec![0u8];
        let mut symtab = vec![0u8; 24]; // null symbol
        for (name, shndx, value, size, info) in syms {
            let name_off = if name.is_empty() {
                0u32
            } else {
                let off = strtab.len() as u32;
                strtab.extend_from_slice(name.as_bytes());
                strtab.push(0);
                off
            };
            symtab.extend_from_slice(&name_off.to_le_bytes());
            symtab.push(*info);
            symtab.push(0); // st_other
            symtab.extend_from_slice(&shndx.to_le_bytes());
            symtab.extend_from_slice(&value.to_le_bytes());
            symtab.extend_from_slice(&size.to_le_bytes());
        }

        let encode_rela = |entries: &[(u64, u32, u32, i64)]| -> Vec<u8> {
            let mut out = Vec::with_capacity(entries.len() * 24);
            for &(offset, sym_idx, r_type, addend) in entries {
                let r_info = ((sym_idx as u64) << 32) | (r_type as u64);
                out.extend_from_slice(&offset.to_le_bytes());
                out.extend_from_slice(&r_info.to_le_bytes());
                out.extend_from_slice(&addend.to_le_bytes());
            }
            out
        };
        let rela_text_bytes = encode_rela(rela_text);
        let rela_rodata_bytes = encode_rela(rela_rodata);
        let rodata_bytes = vec![0u8; 0x400];
        let text_bytes = vec![0u8; 0x400];

        let mut buf = vec![0u8; 64]; // ELF header placeholder
        let mut append = |data: &[u8]| -> (u64, u64) {
            while !buf.len().is_multiple_of(8) {
                buf.push(0);
            }
            let off = buf.len() as u64;
            buf.extend_from_slice(data);
            (off, data.len() as u64)
        };
        let (off_rodata, sz_rodata) = append(&rodata_bytes);
        let (off_text, sz_text) = append(&text_bytes);
        let (off_symtab, sz_symtab) = append(&symtab);
        let (off_strtab, sz_strtab) = append(&strtab);
        let (off_rela_text, sz_rela_text) = append(&rela_text_bytes);
        let (off_rela_rodata, sz_rela_rodata) = append(&rela_rodata_bytes);
        let (off_shstrtab, sz_shstrtab) = append(&shstrtab);

        while !buf.len().is_multiple_of(8) {
            buf.push(0);
        }
        let shoff = buf.len() as u64;

        let push_shdr = |buf: &mut Vec<u8>,
                         name: u32,
                         kind: u32,
                         flags: u64,
                         addr: u64,
                         off: u64,
                         size: u64,
                         link: u32,
                         info: u32,
                         entsize: u64| {
            buf.extend_from_slice(&name.to_le_bytes());
            buf.extend_from_slice(&kind.to_le_bytes());
            buf.extend_from_slice(&flags.to_le_bytes());
            buf.extend_from_slice(&addr.to_le_bytes());
            buf.extend_from_slice(&off.to_le_bytes());
            buf.extend_from_slice(&size.to_le_bytes());
            buf.extend_from_slice(&link.to_le_bytes());
            buf.extend_from_slice(&info.to_le_bytes());
            buf.extend_from_slice(&8u64.to_le_bytes()); // addralign
            buf.extend_from_slice(&entsize.to_le_bytes());
        };

        // 0: NULL
        push_shdr(&mut buf, 0, 0, 0, 0, 0, 0, 0, 0, 0);
        // 1: .rodata
        push_shdr(
            &mut buf,
            sh_rodata,
            SHT_PROGBITS,
            SHF_ALLOC,
            0x1000,
            off_rodata,
            sz_rodata,
            0,
            0,
            0,
        );
        // 2: .text
        push_shdr(
            &mut buf,
            sh_text,
            SHT_PROGBITS,
            SHF_ALLOC | SHF_EXECINSTR,
            0x2000,
            off_text,
            sz_text,
            0,
            0,
            0,
        );
        // 3: .symtab (link = 4 (.strtab))
        push_shdr(&mut buf, sh_symtab, SHT_SYMTAB, 0, 0, off_symtab, sz_symtab, 4, 1, 24);
        // 4: .strtab
        push_shdr(&mut buf, sh_strtab, SHT_STRTAB, 0, 0, off_strtab, sz_strtab, 0, 0, 0);
        // 5: .rela.text (link = 3 (.symtab), info = 2 (.text))
        push_shdr(&mut buf, sh_rela_text, SHT_RELA, 0, 0, off_rela_text, sz_rela_text, 3, 2, 24);
        // 6: .rela.rodata (link = 3 (.symtab), info = 1 (.rodata))
        push_shdr(
            &mut buf,
            sh_rela_rodata,
            SHT_RELA,
            0,
            0,
            off_rela_rodata,
            sz_rela_rodata,
            3,
            1,
            24,
        );
        // 7: .shstrtab
        push_shdr(&mut buf, sh_shstrtab, SHT_STRTAB, 0, 0, off_shstrtab, sz_shstrtab, 0, 0, 0);

        // Fill ELF64 header
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 2; // ELFCLASS64
        buf[5] = 1; // ELFDATA2LSB
        buf[6] = 1; // EV_CURRENT
        buf[16..18].copy_from_slice(&ET_DYN.to_le_bytes());
        buf[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        buf[20..24].copy_from_slice(&1u32.to_le_bytes());
        buf[40..48].copy_from_slice(&shoff.to_le_bytes());
        buf[52..54].copy_from_slice(&64u16.to_le_bytes()); // ehsize
        buf[58..60].copy_from_slice(&64u16.to_le_bytes()); // shentsize
        buf[60..62].copy_from_slice(&8u16.to_le_bytes()); // shnum
        buf[62..64].copy_from_slice(&7u16.to_le_bytes()); // shstrndx
        buf
    }

    #[test]
    fn pic_jump_table_does_not_bleed_into_adjacent_trap() {
        const R_X86_64_PC32: u32 = 2;
        const STT_SECTION: u8 = 3;
        const STT_FUNC_GLOBAL: u8 = (1 << 4) | 2;

        // .rodata = section 1 (addr 0x1000)
        // .text   = section 2 (addr 0x2000)
        // Sym 1: section .rodata (0x1000)
        // Sym 2: section .text   (0x2000)
        // Sym 3: main            (0x2000, size 0x40)
        // Sym 4: decode          (0x2040, size 0x80) -> ends at 0x20c0
        // Sym 5: __yawn_client_only_trap (0x2100, size 0x40)
        let syms = [
            ("", 1, 0x1000, 0, STT_SECTION),
            ("", 2, 0x2000, 0, STT_SECTION),
            ("main", 2, 0x2000, 0x40, STT_FUNC_GLOBAL),
            ("decode", 2, 0x2040, 0x80, STT_FUNC_GLOBAL),
            (TRAP, 2, 0x2100, 0x40, STT_FUNC_GLOBAL),
        ];

        // main calls decode; decode references jump table at .rodata + 0x100 (0x1100)
        let rela_text = [(0x2010, 4, R_X86_64_PC32, -4), (0x2050, 1, R_X86_64_PC32, 0x100 - 4)];

        // Jump table at 0x1100. Entry at 0x1100 + 0xa0 = 0x11a0 jumps to 0x2070 (inside decode).
        // Because R_X86_64_PC32 computes S + A - P = target - table_base:
        // S + A = 0x2070 + 0xa0 = 0x2110, which falls inside __yawn_client_only_trap (0x2100..0x2140)
        // if (site - table_base) is not subtracted!
        let rela_rodata = [
            (0x1100, 2, R_X86_64_PC32, 0x60), // entry 0 -> 0x2060 (inside decode)
            (0x11a0, 2, R_X86_64_PC32, 0x70 + 0xa0), // entry 40 -> 0x2070 (inside decode)
        ];

        let elf = build_elf(&syms, &rela_text, &rela_rodata);
        let report = scan(&elf).expect("scan succeeds");
        assert!(report.traps.is_empty(), "false positive trap: {:?}", report.traps);
    }

    #[test]
    fn direct_call_to_trap_is_reported() {
        const R_X86_64_PC32: u32 = 2;
        const STT_FUNC_GLOBAL: u8 = (1 << 4) | 2;

        let syms =
            [("main", 2, 0x2000, 0x40, STT_FUNC_GLOBAL), (TRAP, 2, 0x2100, 0x40, STT_FUNC_GLOBAL)];
        let rela_text = [(0x2010, 2, R_X86_64_PC32, -4)];

        let elf = build_elf(&syms, &rela_text, &[]);
        let report = scan(&elf).expect("scan succeeds");
        assert_eq!(report.traps.len(), 1);
        assert_eq!(report.traps[0].trace, vec!["main", TRAP]);
    }

    #[test]
    fn relative_lookup_table_pointing_to_trap_is_reported() {
        const R_X86_64_PC32: u32 = 2;
        const STT_SECTION: u8 = 3;
        const STT_FUNC_GLOBAL: u8 = (1 << 4) | 2;

        let syms = [
            ("", 1, 0x1000, 0, STT_SECTION),
            ("", 2, 0x2000, 0, STT_SECTION),
            ("main", 2, 0x2000, 0x40, STT_FUNC_GLOBAL),
            (TRAP, 2, 0x2100, 0x40, STT_FUNC_GLOBAL),
        ];
        // main references relative lookup table at 0x1100
        let rela_text = [(0x2010, 1, R_X86_64_PC32, 0x100 - 4)];
        // Entry at 0x1100 + 0x10 genuinely targets TRAP (0x2100 = .text + 0x100)
        // S + A = 0x2100 + 0x10 -> addend = 0x100 + 0x10
        let rela_rodata = [(0x1110, 2, R_X86_64_PC32, 0x100 + 0x10)];

        let elf = build_elf(&syms, &rela_text, &rela_rodata);
        let report = scan(&elf).expect("scan succeeds");
        assert_eq!(report.traps.len(), 1);
    }
}
