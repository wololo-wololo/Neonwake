use super::budget::charge;
use super::{read::*, *};

fn admit_symbols(r: &mut Reader<'_, '_>, count: u64) -> Result<u64, Error> {
    if count == 0 {
        return Err(Error::Symbols);
    }
    if count > MAX_SYMBOLS as u64 {
        return Err(Error::Limit);
    }
    charge(
        &mut r.budget.usage.symbols,
        count as usize,
        r.budget.limits.symbols,
    )?;
    Ok(count)
}

pub(super) fn symbols(
    r: &mut Reader<'_, '_>,
    tags: &Tags,
    strings: &Strings,
    tls: &[Tls],
) -> Result<Vec<Symbol>, Error> {
    let has_symbols = group(tags, &[6, 11])?;
    if !has_symbols {
        if tags.contains_key(&4)
            || tags.contains_key(&0x6100_003f)
            || tags.contains_key(&0x6100_003d)
        {
            return Err(Error::Symbols);
        }
        return Ok(Vec::new());
    }
    if one(tags, 11) != Some(24) || strings.bytes.is_empty() {
        return Err(Error::Symbols);
    }
    let explicit = one(tags, 0x6100_003f)
        .map(|size| {
            if !size.is_multiple_of(24) {
                Err(Error::Symbols)
            } else {
                Ok(size / 24)
            }
        })
        .transpose()?;
    let count = if let Some(address) = one(tags, 4) {
        let header = r.va(address, 8)?;
        let buckets = u64::from(u32_at(&header, 0));
        let count = u64::from(u32_at(&header, 4));
        if buckets == 0 || count == 0 {
            return Err(Error::Symbols);
        }
        if buckets > MAX_SYMBOLS as u64 || count > MAX_SYMBOLS as u64 {
            return Err(Error::Limit);
        }
        if explicit.is_some_and(|n| n != count) {
            return Err(Error::Symbols);
        }
        admit_symbols(r, count)?;
        let size = (2 + buckets + count) * 4;
        if one(tags, 0x6100_003d).is_some_and(|n| n != size) {
            return Err(Error::Symbols);
        }
        let hash = r.va(address, size)?;
        if hash[8..]
            .as_chunks::<4>()
            .0
            .iter()
            .any(|b| u64::from(u32_at(b, 0)) >= count)
        {
            return Err(Error::Symbols);
        }
        count
    } else {
        if tags.contains_key(&0x6100_003d) {
            return Err(Error::Symbols);
        }
        admit_symbols(r, explicit.ok_or(Error::Symbols)?)?
    };
    let bytes = r.va(one(tags, 6).ok_or(Error::Symbols)?, count * 24)?;
    if bytes[..24].iter().any(|&b| b != 0) {
        return Err(Error::Symbols);
    }
    let mut result = r.output(count as usize)?;
    for (i, b) in bytes.as_chunks::<24>().0.iter().enumerate() {
        let name = strings.name(u64::from(u32_at(b, 0)))?;
        let binding = b[4] >> 4;
        let kind = b[4] & 15;
        let visibility = b[5];
        let section = u16::from_le_bytes([b[6], b[7]]);
        let value = u64_at(b, 8);
        let size = u64_at(b, 16);
        if binding > 2 || !matches!(kind, 0 | 1 | 2 | 6) || visibility > 3 {
            return Err(Error::UnsupportedSymbol);
        }
        if i != 0 && section != 0 {
            if section >= 0xff00 && (section != 0xfff1 || kind == 6) {
                return Err(Error::UnsupportedSymbol);
            }
            if kind == 6 {
                let tls = tls.first().ok_or(Error::Tls)?;
                if value.checked_add(size).ok_or(Error::Overflow)? > tls.memory_bytes {
                    return Err(Error::Tls);
                }
            } else if section == 0xfff1 {
                // SHN_ABS is a value, not a dereferenceable guest address.
            } else {
                let owner = r.owner(value, size.max(1), kind == 2)?;
                if kind == 2 && owner.flags & 1 == 0 {
                    return Err(Error::Symbols);
                }
            }
        }
        result.push(Symbol {
            name,
            binding,
            kind,
            visibility,
            section,
            value,
            size,
        });
    }
    Ok(result)
}

pub(super) fn relocations(
    r: &mut Reader<'_, '_>,
    tags: &Tags,
    symbols: &[Symbol],
) -> Result<Vec<Relocation>, Error> {
    let normal = group(tags, &[7, 8, 9])?;
    let plt = group(tags, &[23, 2, 20])?;
    if normal && one(tags, 9) != Some(24) || plt && one(tags, 20) != Some(7) {
        return Err(Error::Relocations);
    }
    let size = one(tags, 8).unwrap_or(0);
    let plt_size = one(tags, 2).unwrap_or(0);
    if !size.is_multiple_of(24) || !plt_size.is_multiple_of(24) {
        return Err(Error::Relocations);
    }
    let total = (size / 24)
        .checked_add(plt_size / 24)
        .ok_or(Error::Overflow)?;
    if total > MAX_RELOCATIONS as u64 {
        return Err(Error::Limit);
    }
    let prefix = one(tags, 0x6fff_fff9).unwrap_or(0);
    if prefix > size / 24 || tags.contains_key(&0x6fff_fff9) && !normal {
        return Err(Error::Relocations);
    }
    charge(
        &mut r.budget.usage.relocations,
        total as usize,
        r.budget.limits.relocations,
    )?;
    let mut result = r.output(total as usize)?;
    let _targets = r.budget.reserve(total as usize * size_of::<u64>())?;
    let mut targets = Vec::new();
    targets
        .try_reserve_exact(total as usize)
        .map_err(|_| Error::Limit)?;
    for (is_plt, address, length) in [
        (false, one(tags, 7).unwrap_or(0), size),
        (true, one(tags, 23).unwrap_or(0), plt_size),
    ] {
        let bytes = r.va(address, length)?;
        for (i, b) in bytes.as_chunks::<24>().0.iter().enumerate() {
            let target = u64_at(b, 0);
            let info = u64_at(b, 8);
            let kind = info as u32;
            let symbol = (info >> 32) as u32;
            let addend = i64::from_le_bytes(b[16..24].try_into().expect("fixed record"));
            if !matches!(kind, 0 | 1 | 6 | 7 | 8 | 16) {
                return Err(Error::UnsupportedRelocation);
            }
            if is_plt && !matches!(kind, 0 | 7) {
                return Err(Error::Relocations);
            }
            if !is_plt && (i as u64) < prefix && (kind != 8 || symbol != 0) {
                return Err(Error::Relocations);
            }
            match kind {
                0 if target != 0 || symbol != 0 || addend != 0 => return Err(Error::Relocations),
                8 if symbol != 0 => return Err(Error::Relocations),
                1 | 6 | 7 if symbol == 0 => return Err(Error::Relocations),
                _ => {}
            }
            if symbol != 0 {
                let s = symbols.get(symbol as usize).ok_or(Error::Relocations)?;
                if kind == 16 && s.kind != 6 || kind != 16 && s.kind == 6 {
                    return Err(Error::Relocations);
                }
            }
            if kind != 0 {
                if r.owner(target, 8, false)?.flags & 2 == 0 {
                    return Err(Error::Relocations);
                }
                targets.push(target);
            }
            result.push(Relocation {
                target,
                kind,
                symbol,
                addend,
                plt: is_plt,
            });
        }
    }
    targets.sort_unstable();
    if targets
        .windows(2)
        .any(|p| p[0].checked_add(8).is_none_or(|end| end > p[1]))
    {
        return Err(Error::Relocations);
    }
    Ok(result)
}
