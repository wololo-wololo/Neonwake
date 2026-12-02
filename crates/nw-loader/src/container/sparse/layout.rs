use super::*;
use nw_memory::GuestVa;

fn placed(address: u64, size: u64, bias: u64) -> Result<Range<u64>, Error> {
    // Check both coordinate systems, even for empty declarations.
    address.checked_add(size).ok_or(Error::Overflow)?;
    let start = address.checked_add(bias).ok_or(Error::Overflow)?;
    let end = start.checked_add(size).ok_or(Error::Overflow)?;
    if size != 0 && (start < LAYOUT_PAGE || end > 1 << 47) {
        return Err(Error::Layout);
    }
    Ok(start..end)
}
fn covered(union: &[Range<u64>], range: &Range<u64>) -> bool {
    if range.is_empty() {
        return true;
    }
    let i = union.partition_point(|p| p.end <= range.start);
    union
        .get(i)
        .is_some_and(|p| p.start <= range.start && range.end <= p.end)
}
fn append(union: &mut Vec<Range<u64>>, range: Range<u64>) {
    if let Some(last) = union.last_mut().filter(|p| range.start <= p.end) {
        last.end = last.end.max(range.end);
    } else {
        union.push(range);
    }
}
pub(super) fn plan(
    source: ProgramPayloads<'_>,
    placement: ModulePlacement,
) -> Result<SparseModulePlan<'_>, Error> {
    let f = source.facts;
    let kind = match placement.role {
        Role::Main => 0xfe10,
        Role::Shared => 0xfe18,
    };
    // Initial profile requires zero EI_PAD; other inspectors retain their scope.
    if f.osabi != 9 || f.abi_version != 2 || f.kind != kind || f.flags != 0 || !f.padding_zero {
        return Err(Error::Profile);
    }
    if !placement.bias.is_multiple_of(LAYOUT_PAGE) {
        return Err(Error::Placement);
    }
    let count = source.programs().len();
    let mut segments = Vec::with_capacity(count);
    let mut pages: Vec<Range<u64>> = Vec::with_capacity(count);
    let mut bytes = Vec::with_capacity(count);
    let mut obligations = Vec::with_capacity(2 * count + 2);
    let mut previous_end = 0;
    for (program, p) in source
        .programs()
        .iter()
        .enumerate()
        .filter(|(_, p)| p.kind == 1)
    {
        let initialized = p.file.end - p.file.start;
        if initialized > p.memory_bytes
            || !matches!(p.flags, 0 | 1 | 4 | 5 | 6)
            || (p.alignment > 1
                && (!p.alignment.is_power_of_two()
                    || p.address % p.alignment != p.file.start % p.alignment
                    || !placement.bias.is_multiple_of(p.alignment)))
            || p.address % LAYOUT_PAGE != p.file.start % LAYOUT_PAGE
        {
            return Err(Error::Layout);
        }
        if !p.is_covered() {
            return Err(Error::MissingSource);
        }
        let range = placed(p.address, p.memory_bytes, placement.bias)?;
        if range.is_empty() {
            continue;
        }
        if range.start < previous_end {
            return Err(Error::Layout);
        }
        previous_end = range.end;
        let page =
            range.start / LAYOUT_PAGE * LAYOUT_PAGE..range.end.div_ceil(LAYOUT_PAGE) * LAYOUT_PAGE;
        if pages.last().is_some_and(|p| p.end > page.start)
            && !obligations.contains(&Obligation::NativePagePermissions)
        {
            obligations.push(Obligation::NativePagePermissions);
        }
        append(&mut pages, page);
        append(&mut bytes, range.clone());
        segments.push(Segment {
            program,
            file: p.file.clone(),
            range: ByteRange::new(GuestVa(range.start), p.memory_bytes)?,
            flags: p.flags,
            alignment: p.alignment,
        });
    }
    if segments.is_empty() {
        return Err(Error::Layout);
    }
    let entry = if f.entry == 0 {
        if placement.role == Role::Main {
            return Err(Error::Entry);
        }
        None
    } else {
        let address = f.entry.checked_add(placement.bias).ok_or(Error::Overflow)?;
        let i = segments.partition_point(|p| p.range.start().0 <= address);
        let p = segments
            .get(i.checked_sub(1).ok_or(Error::Entry)?)
            .ok_or(Error::Entry)?;
        if p.flags & 1 == 0 || address - p.range.start().0 >= p.file.end - p.file.start {
            return Err(Error::Entry);
        }
        Some(address)
    };
    let mut descriptors = Vec::with_capacity(count);
    let first_load = source
        .programs()
        .iter()
        .position(|p| p.kind == 1)
        .ok_or(Error::Layout)?;
    let mut phdr_seen = false;
    for (program, p) in source.programs().iter().enumerate() {
        if matches!(p.kind, 0 | 1) {
            continue;
        }
        // Only PHDR, DYNAMIC and TLS bytes are consumed by this stage. Other kinds
        // retain their availability and unresolved semantics.
        if matches!(p.kind, 2 | 6 | 7) && !p.is_covered() {
            return Err(Error::MissingSource);
        }
        let stack = p.kind == 0x6474_e551;
        let range = if stack {
            0..0
        } else {
            placed(p.address, p.memory_bytes, placement.bias)?
        };
        match p.kind {
            2 | 7 => {} // Checked by the existing metadata inspector before materialization.
            6 => {
                if phdr_seen || program >= first_load {
                    return Err(Error::Descriptor);
                }
                phdr_seen = true;
                if p.file.start != f.phoff
                    || p.file.end - p.file.start != f.phbytes
                    || p.memory_bytes != f.phbytes
                {
                    return Err(Error::Descriptor);
                }
                let i = segments.partition_point(|s| s.range.start().0 <= range.start);
                let s = segments
                    .get(i.checked_sub(1).ok_or(Error::Descriptor)?)
                    .ok_or(Error::Descriptor)?;
                let delta = range.start - s.range.start().0;
                if delta
                    .checked_add(f.phbytes)
                    .is_none_or(|n| n > s.file.end - s.file.start)
                    || s.file.start.checked_add(delta) != Some(p.file.start)
                {
                    return Err(Error::Descriptor);
                }
            }
            0x6474_e552 => {
                if !covered(&pages, &range) {
                    return Err(Error::Descriptor);
                }
                obligations.push(Obligation::RelroAfterLink(program));
            }
            0x6474_e551 => {
                if p.flags & !7 != 0 || p.flags & 1 != 0 {
                    return Err(Error::Descriptor);
                }
                obligations.push(Obligation::StackPolicy(program));
            }
            4 | 0x6474_e550 | 0x6100_0000 | 0x6100_0001 | 0x6100_0002 | 0x6100_0010
            | 0x6fff_ff00 | 0x6fff_ff01 => {
                obligations.push(Obligation::ProgramSemantics(program));
                if !covered(&bytes, &range) {
                    obligations.push(Obligation::MemoryOutsideLoads(program));
                }
            }
            _ => return Err(Error::Descriptor),
        }
        descriptors.push(Descriptor {
            program,
            kind: p.kind,
            available: p.is_covered(),
            declared_flags: p.flags,
            declared_memory_bytes: p.memory_bytes,
            memory: (!stack).then_some(range),
        });
    }
    if !source.sections_absent() {
        obligations.push(Obligation::Sections);
    }
    Ok(SparseModulePlan {
        source,
        placement,
        segments,
        descriptors,
        obligations,
        pages,
        entry,
    })
}
