//! Bounded sectionless linking, written from the public ELF/AMD64 contracts.
use std::collections::BTreeMap;

use super::*;

pub const MAX_MODULES: usize = 64;
const MAX_DYNAMIC: usize = 64;
const MAX_SYMBOLS: usize = 4096;
const MAX_RELOCATIONS: usize = 4096;
const MAX_STRINGS: u64 = 65536;
const MAX_NAME: usize = 128;

pub(super) struct Link<'a> {
    bias: u64,
    symbols: Vec<Symbol<'a>>,
    relocations: Vec<Relocation>,
    symbol_records: usize,
    relocation_records: usize,
}

impl Link<'_> {
    pub(super) fn empty(bias: u64) -> Self {
        Self {
            bias,
            symbols: Vec::new(),
            relocations: Vec::new(),
            symbol_records: 0,
            relocation_records: 0,
        }
    }
}

struct Symbol<'a> {
    name: &'a [u8],
    kind: u8,
    address: Option<u64>,
}

struct Relocation {
    target: GuestVa,
    kind: u32,
    symbol: usize,
    addend: i64,
}

/// Binary search over the parser's sorted, disjoint load ranges. Reject a range
/// crossing a segment boundary even if the following segment is adjacent.
fn containing<'i>(image: &'i Image<'_>, address: u64, size: u64) -> Result<&'i Segment, Error> {
    let index = image
        .segments
        .partition_point(|s| s.range.start().0 <= address);
    let segment = index
        .checked_sub(1)
        .and_then(|i| image.segments.get(i))
        .ok_or(Error::InvalidSegment)?;
    let offset = address - segment.range.start().0;
    if size == 0 || offset.checked_add(size).ok_or(Error::Overflow)? > segment.range.len() {
        return Err(Error::InvalidSegment);
    }
    Ok(segment)
}

fn view<'a>(image: &Image<'a>, bias: u64, address: u64, size: u64) -> Result<&'a [u8], Error> {
    let address = address.checked_add(bias).ok_or(Error::Overflow)?;
    let segment = containing(image, address, size)?;
    let offset = address - segment.range.start().0;
    let end = offset.checked_add(size).ok_or(Error::Overflow)?;
    if end > segment.file.len() as u64 {
        return Err(Error::InvalidDynamic);
    }
    Ok(&image.bytes[segment.file.start + offset as usize..segment.file.start + end as usize])
}

pub(super) fn parse<'a>(image: &Image<'a>, program: &[u8], bias: u64) -> Result<Link<'a>, Error> {
    let size = u64_at(program, 32)?;
    if size / 16 > MAX_DYNAMIC as u64 {
        return Err(Error::LimitExceeded);
    }
    if size == 0 || !size.is_multiple_of(16) || u64_at(program, 40)? != size {
        return Err(Error::InvalidDynamic);
    }
    let file = file_range(image.bytes, u64_at(program, 8)?, size)?;
    let records = view(image, bias, u64_at(program, 16)?, size)?;
    // Equal bytes at different offsets are insufficient: both views must name
    // precisely the same initialized file region.
    if records.as_ptr() != image.bytes[file].as_ptr() {
        return Err(Error::InvalidDynamic);
    }
    let mut tags = BTreeMap::new();
    let mut terminated = false;
    for record in records.as_chunks::<16>().0 {
        let tag = u64_at(record, 0)?;
        let value = u64_at(record, 8)?;
        if terminated {
            if tag != 0 || value != 0 {
                return Err(Error::InvalidDynamic);
            }
            continue;
        }
        if tag == 0 {
            if value != 0 {
                return Err(Error::InvalidDynamic);
            }
            terminated = true;
        } else {
            if !matches!(tag, 4..=11) {
                return Err(Error::UnsupportedDynamic);
            }
            if tags.insert(tag, value).is_some() {
                return Err(Error::InvalidDynamic);
            }
        }
    }
    if !terminated {
        return Err(Error::InvalidDynamic);
    }
    let mut link = Link::empty(bias);
    let symbol_tags = [4, 5, 6, 10, 11];
    if symbol_tags.iter().any(|tag| tags.contains_key(tag)) {
        if !symbol_tags.iter().all(|tag| tags.contains_key(tag)) || tags[&11] != 24 {
            return Err(Error::InvalidDynamic);
        }
        if tags[&10] > MAX_STRINGS {
            return Err(Error::LimitExceeded);
        }
        let strings = view(image, bias, tags[&5], tags[&10])?;
        if strings.first() != Some(&0) || strings.last() != Some(&0) {
            return Err(Error::InvalidSymbol);
        }
        let header = view(image, bias, tags[&4], 8)?;
        let buckets = u32_at(header, 0)? as usize;
        let count = u32_at(header, 4)? as usize;
        if count > MAX_SYMBOLS || buckets > MAX_SYMBOLS {
            return Err(Error::LimitExceeded);
        }
        if count == 0 || buckets == 0 {
            return Err(Error::InvalidSymbol);
        }
        link.symbol_records = count;
        let hash = view(image, bias, tags[&4], ((2 + buckets + count) * 4) as u64)?;
        // The guest hash chains are never traversed. We only use nchain as the
        // symbol count and build our own ordered index of bounded names.
        for word in hash[8..].as_chunks::<4>().0 {
            if u32::from_le_bytes(*word) as usize >= count {
                return Err(Error::InvalidSymbol);
            }
        }
        let symbols = view(image, bias, tags[&6], (count * 24) as u64)?;
        if symbols[..24].iter().any(|byte| *byte != 0) {
            return Err(Error::InvalidSymbol);
        }
        for symbol in symbols[24..].as_chunks::<24>().0 {
            let start = u32_at(symbol, 0)? as usize;
            let tail = strings.get(start..).ok_or(Error::InvalidSymbol)?;
            let len = tail
                .iter()
                .take(MAX_NAME + 1)
                .position(|byte| *byte == 0)
                .ok_or(Error::InvalidSymbol)?;
            let kind = symbol[4] & 15;
            if len == 0 || symbol[4] >> 4 != 1 || !matches!(kind, 1 | 2) || symbol[5] != 0 {
                return Err(Error::InvalidSymbol);
            }
            let section = u16_at(symbol, 6)?;
            let value = u64_at(symbol, 8)?;
            let size = u64_at(symbol, 16)?;
            let address = if section == 0 {
                if value != 0 || size != 0 {
                    return Err(Error::InvalidSymbol);
                }
                None
            } else {
                if section >= 0xff00 {
                    return Err(Error::InvalidSymbol);
                }
                let address = value.checked_add(bias).ok_or(Error::Overflow)?;
                let segment = containing(image, address, size.max(1))?;
                if kind == 2
                    && (!segment.executable()
                        || address - segment.range.start().0 + size.max(1)
                            > segment.file.len() as u64)
                {
                    return Err(Error::InvalidSymbol);
                }
                Some(address)
            };
            link.symbols.push(Symbol {
                name: &tail[..len],
                kind,
                address,
            });
        }
    }
    let rela_tags = [7, 8, 9];
    if rela_tags.iter().any(|tag| tags.contains_key(tag)) {
        if !rela_tags.iter().all(|tag| tags.contains_key(tag))
            || tags[&9] != 24
            || !tags[&8].is_multiple_of(24)
        {
            return Err(Error::InvalidDynamic);
        }
        if tags[&8] / 24 > MAX_RELOCATIONS as u64 {
            return Err(Error::LimitExceeded);
        }
        link.relocation_records = (tags[&8] / 24) as usize;
        // Empty RELA groups are permitted without dereferencing their pointer.
        if tags[&8] != 0 {
            let records = view(image, bias, tags[&7], tags[&8])?;
            for record in records.as_chunks::<24>().0 {
                let offset = u64_at(record, 0)?;
                let info = u64_at(record, 8)?;
                let kind = info as u32;
                let symbol = (info >> 32) as usize;
                let addend = i64::from_le_bytes(field(record, 16)?);
                if kind == 0 {
                    // This fixture profile permits only a canonical all-zero NOP.
                    if offset != 0 || symbol != 0 || addend != 0 {
                        return Err(Error::InvalidRelocation);
                    }
                    continue;
                }
                match kind {
                    8 if symbol == 0 => {}
                    1 | 6 if symbol != 0 && symbol <= link.symbols.len() => {}
                    1 | 6 | 8 => return Err(Error::InvalidRelocation),
                    _ => return Err(Error::UnsupportedRelocation),
                }
                let target = offset.checked_add(bias).ok_or(Error::Overflow)?;
                if !containing(image, target, 8)?.writable() {
                    return Err(Error::InvalidRelocation);
                }
                link.relocations.push(Relocation {
                    target: GuestVa(target),
                    kind,
                    symbol,
                    addend,
                });
            }
        }
        link.relocations.sort_unstable_by_key(|r| r.target.0);
        if link
            .relocations
            .windows(2)
            .any(|pair| pair[0].target.0 + 8 > pair[1].target.0)
        {
            return Err(Error::InvalidRelocation);
        }
    }
    Ok(link)
}

/// An initialized module in a program's single canonical address space.
pub struct LoadedModule {
    pub(super) entry: GuestVa,
    pub(super) segments: Vec<LoadedSegment>,
}

impl LoadedModule {
    pub fn entry(&self) -> GuestVa {
        self.entry
    }
    pub fn segments(&self) -> &[LoadedSegment] {
        &self.segments
    }
}

/// Only published after all modules, patches and protections succeed. No input
/// bytes, symbol names or native execution capabilities are retained.
pub struct LoadedProgram {
    pub(super) memory: Memory,
    pub(super) modules: Vec<LoadedModule>,
}

impl LoadedProgram {
    pub fn memory(&self) -> &Memory {
        &self.memory
    }
    pub fn modules(&self) -> &[LoadedModule] {
        &self.modules
    }
}

/// Link explicitly supplied modules and publish a fresh process image atomically.
/// See docs/GUEST_LOADING.md for bounds and cost analysis. This does not mutate a
/// running address space and does not search for dependencies on the filesystem.
pub fn load_program(
    images: Vec<Image<'_>>,
    backend: Backend,
    budget: usize,
) -> Result<LoadedProgram, Error> {
    load_program_with_imports(images, &[], backend, budget)
}

/// Explicit function import token. This is a guest address, never a native
/// pointer. An execution engine must bind it to a real, audited implementation.
pub struct Import<'a> {
    pub name: &'a [u8],
    pub address: GuestVa,
}

pub fn load_program_with_imports(
    images: Vec<Image<'_>>,
    imports: &[Import<'_>],
    backend: Backend,
    budget: usize,
) -> Result<LoadedProgram, Error> {
    if imports.len() > MAX_SYMBOLS {
        return Err(Error::LimitExceeded);
    }
    if images.is_empty() || images.len() > MAX_MODULES {
        return Err(Error::LimitExceeded);
    }
    let mut totals = [0usize; 4];
    totals[2] = imports.len();
    for image in &images {
        for (total, (amount, limit)) in totals.iter_mut().zip([
            (image.memory_bytes, budget.min(MAX_MEMORY_BYTES)),
            (image.bytes.len(), MAX_FILE_BYTES),
            (image.link.symbol_records, MAX_SYMBOLS),
            (image.link.relocation_records, MAX_RELOCATIONS),
        ]) {
            *total = total.checked_add(amount).ok_or(Error::Overflow)?;
            if *total > limit {
                return Err(Error::LimitExceeded);
            }
        }
    }
    let mut ranges: Vec<_> = images
        .iter()
        .flat_map(|i| i.segments.iter().map(|s| s.range))
        .collect();
    ranges.sort_unstable_by_key(|range| range.start().0);
    if ranges
        .windows(2)
        .any(|pair| pair[0].start().0 + pair[0].len() > pair[1].start().0)
    {
        return Err(Error::OverlappingModules);
    }
    let mut exports = BTreeMap::new();
    let mut import_addresses = std::collections::BTreeSet::new();
    for import in imports {
        if import.name.is_empty()
            || import.name.len() > MAX_NAME
            || import.name.contains(&0)
            || import.address.0 < PAGE_BYTES
            || import.address.0 >= USER_END
        {
            return Err(Error::InvalidSymbol);
        }
        let index = ranges.partition_point(|r| r.start().0 <= import.address.0);
        if index != 0 && import.address.0 - ranges[index - 1].start().0 < ranges[index - 1].len() {
            return Err(Error::OverlappingModules);
        }
        if exports.insert(import.name, (2, import.address.0)).is_some()
            || !import_addresses.insert(import.address.0)
        {
            return Err(Error::AmbiguousSymbol);
        }
    }
    for symbol in images.iter().flat_map(|i| &i.link.symbols) {
        if let Some(address) = symbol.address
            && exports
                .insert(symbol.name, (symbol.kind, address))
                .is_some()
        {
            return Err(Error::AmbiguousSymbol);
        }
    }
    let mut patches = Vec::new();
    for image in &images {
        let mut resolved = Vec::with_capacity(image.link.symbols.len());
        // Resolve even unused undefined symbols; this profile has no lazy imports.
        for symbol in &image.link.symbols {
            let &(kind, address) = exports.get(symbol.name).ok_or(Error::MissingSymbol)?;
            if kind != symbol.kind {
                return Err(Error::SymbolTypeMismatch);
            }
            resolved.push(address);
        }
        for relocation in &image.link.relocations {
            let value = match relocation.kind {
                8 => image
                    .link
                    .bias
                    .checked_add_signed(relocation.addend)
                    .ok_or(Error::Overflow)?,
                1 => resolved[relocation.symbol - 1]
                    .checked_add_signed(relocation.addend)
                    .ok_or(Error::Overflow)?,
                6 => resolved[relocation.symbol - 1], // GLOB_DAT ignores its addend.
                _ => return Err(Error::UnsupportedRelocation),
            };
            patches.push((relocation.target, value.to_le_bytes()));
        }
    }
    // Everything above is a read-only plan. Everything below has private owners
    // until the final return, including on OS allocation/protection failure.
    let memory = Memory::with_backend(budget.min(MAX_MEMORY_BYTES), backend);
    let mut modules = Vec::with_capacity(images.len());
    for image in images {
        let mut segments = Vec::with_capacity(image.segments.len());
        for segment in image.segments {
            let backing = memory.allocate(segment.range.len() as usize)?;
            let mapping = memory.map(segment.range, backing, 0, Protection::ReadWrite)?;
            if !segment.file.is_empty() {
                memory.write_exact(segment.range.start(), &image.bytes[segment.file.clone()])?;
            }
            segments.push(LoadedSegment {
                segment,
                backing,
                mapping,
            });
        }
        modules.push(LoadedModule {
            entry: image.entry,
            segments,
        });
    }
    for (target, bytes) in patches {
        memory.write_exact(target, &bytes)?;
    }
    for segment in modules.iter().flat_map(|module| &module.segments) {
        if !segment.segment.writable() {
            memory.protect(segment.mapping, Protection::Read)?;
        }
    }
    Ok(LoadedProgram { memory, modules })
}
