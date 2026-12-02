use super::budget::{Budget, InspectionLimits, charge};
use super::{read::*, *};
use std::collections::BTreeSet;

pub(in crate::container) fn inspect(view: &ProgramPayloads<'_>) -> Result<Metadata, Error> {
    inspect_budgeted(view, &mut Budget::new(InspectionLimits::default()))
}
pub(in crate::container) fn inspect_budgeted(
    view: &ProgramPayloads<'_>,
    budget: &mut Budget,
) -> Result<Metadata, Error> {
    let mut r = Reader::new(view, budget)?;
    let mut dynamic = view.programs().iter().filter(|p| p.kind == 2);
    let p = dynamic.next().ok_or(Error::Absent)?;
    if dynamic.next().is_some() {
        return Err(Error::Program);
    }
    let size = p.file.end - p.file.start;
    if size / 16 > MAX_DYNAMIC_RECORDS as u64 {
        return Err(Error::Limit);
    }
    if size == 0 || !size.is_multiple_of(16) || p.memory_bytes != size {
        return Err(Error::Dynamic);
    }
    if r.file_address(p.address, size)? != p.file.start {
        return Err(Error::Program);
    }
    let bytes = r.va(p.address, size)?;
    // Conservative bounded BTree nodes, tag vectors and identity-set workspace.
    // At most one node per record, including minimum Vec capacity and allocator slack.
    let _tag_workspace = r.budget.reserve((size as usize / 16) * 512)?;
    let (tags, dynamic_records) = tags(&bytes, r.budget)?;
    let has_strings = group(&tags, &[5, 10])?;
    let string_bytes = one(&tags, 10).unwrap_or(0);
    if string_bytes > MAX_STRING_BYTES as u64 {
        return Err(Error::Limit);
    }
    if has_strings && string_bytes == 0 {
        return Err(Error::Strings);
    }
    charge(
        &mut r.budget.usage.strings,
        string_bytes as usize,
        r.budget.limits.strings,
    )?;
    let strings = Strings::new(r.va(one(&tags, 5).unwrap_or(0), string_bytes)?, r.budget)?;
    let mut names = r.output(dynamic_records)?;
    let mut attributes = r.output(dynamic_records)?;
    let mut identities = BTreeSet::new();
    for (&tag, values) in &tags {
        for &raw in values {
            if named(tag) {
                let offset = if tag < 0x6000_0000 {
                    raw
                } else {
                    raw & 0xffff_ffff
                };
                let name = strings.name(offset)?;
                if name.is_empty() {
                    return Err(Error::Strings);
                }
                if !matches!(tag, 1 | 14 | 0x6100_0009 | 0x6100_0041)
                    && !identities.insert((tag, raw >> 48))
                {
                    return Err(Error::Dynamic);
                }
                names.push(NamedRecord { name, tag, raw });
            } else if attribute(tag) {
                if matches!(tag, 16 | 24) && raw != 0 {
                    return Err(Error::Dynamic);
                }
                attributes.push(Attribute { tag, value: raw });
            }
        }
    }
    let mut tls = r.output(1)?;
    for p in view.programs().iter().filter(|p| p.kind == 7) {
        let size = p.file.end - p.file.start;
        if !tls.is_empty()
            || size > p.memory_bytes
            || p.address.checked_add(p.memory_bytes).is_none()
            || (p.alignment > 1
                && (!p.alignment.is_power_of_two()
                    || p.address % p.alignment != p.file.start % p.alignment))
        {
            return Err(Error::Tls);
        }
        if size != 0 {
            if r.file_address(p.address, size)? != p.file.start {
                return Err(Error::Tls);
            }
            r.va(p.address, size)?;
        }
        tls.push(Tls {
            address: p.address,
            initialized_bytes: size,
            memory_bytes: p.memory_bytes,
            alignment: p.alignment,
        });
    }
    let symbols = tables::symbols(&mut r, &tags, &strings, &tls)?;
    let relocations = tables::relocations(&mut r, &tags, &symbols)?;
    let mut initialization = r.output(5)?;
    for tag in [12, 13] {
        if let Some(address) = one(&tags, tag) {
            if address != 0 {
                r.executable(address)?;
            }
            initialization.push(Initialization {
                tag,
                address,
                values: Vec::new(),
            });
        }
    }
    for (tag, size_tag) in [(25, 27), (26, 28), (32, 33)] {
        if !group(&tags, &[tag, size_tag])? {
            continue;
        }
        let size = one(&tags, size_tag).ok_or(Error::Dynamic)?;
        if !size.is_multiple_of(8) {
            return Err(Error::Dynamic);
        }
        if size / 8 > MAX_ARRAY_ENTRIES as u64 {
            return Err(Error::Limit);
        }
        let address = one(&tags, tag).ok_or(Error::Dynamic)?;
        charge(
            &mut r.budget.usage.arrays,
            (size / 8) as usize,
            r.budget.limits.arrays,
        )?;
        let bytes = r.va(address, size)?;
        let mut values = r.output((size / 8) as usize)?;
        values.extend(bytes.as_chunks::<8>().0.iter().map(|b| u64_at(b, 0)));
        initialization.push(Initialization {
            tag,
            address,
            values,
        });
    }
    let got = one(&tags, 3);
    if let Some(address) = got {
        r.va(address, 8)?;
    }
    let entry = (view.facts.entry != 0).then_some(view.facts.entry);
    if let Some(address) = entry {
        r.executable(address)?;
    }
    r.retained.push(strings.bytes.reservation);
    Ok(Metadata {
        _reservations: r.retained,
        strings: strings.bytes.data,
        symbols,
        names,
        attributes,
        relocations,
        tls,
        initialization,
        dynamic_records,
        read_bytes: r.bytes,
        unresolved_programs: view
            .programs()
            .iter()
            .filter(|p| !matches!(p.kind, 0 | 1 | 2 | 7))
            .count(),
        got,
        entry,
    })
}
