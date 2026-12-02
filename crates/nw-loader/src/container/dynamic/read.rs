use super::budget::{Budget, Bytes, Reservation, charge};
use super::*;
use crate::dynamic_checks::walk_records;
use std::collections::BTreeMap;

pub(super) struct Reader<'v, 'a> {
    view: &'v ProgramPayloads<'a>,
    loads: Vec<&'v ProgramRange>,
    pub bytes: usize,
    pub budget: &'v mut Budget,
    pub retained: Vec<Reservation>,
    _loads: Reservation,
}
impl<'v, 'a> Reader<'v, 'a> {
    pub fn new(view: &'v ProgramPayloads<'a>, budget: &'v mut Budget) -> Result<Self, Error> {
        let reservation = budget.reserve(view.programs().len() * size_of::<&ProgramRange>())?;
        let bookkeeping = budget.reserve(32 * size_of::<Reservation>())?;
        let mut retained = Vec::with_capacity(32);
        retained.push(bookkeeping);
        let mut loads = Vec::new();
        loads
            .try_reserve_exact(view.programs().len())
            .map_err(|_| Error::Limit)?;
        loads.extend(view.programs().iter().filter(|p| p.kind == 1));
        loads.sort_unstable_by_key(|p| p.address);
        let mut end = 0;
        for p in &loads {
            let size = p.file.end - p.file.start;
            let stop = p
                .address
                .checked_add(p.memory_bytes)
                .ok_or(Error::Overflow)?;
            if size > p.memory_bytes
                || p.flags & !7 != 0
                || (p.memory_bytes != 0 && p.address < end)
                || (p.alignment > 1
                    && (!p.alignment.is_power_of_two()
                        || p.address % p.alignment != p.file.start % p.alignment))
            {
                return Err(Error::Program);
            }
            if p.memory_bytes != 0 {
                end = stop;
            }
        }
        // Empty loads own no addresses and must not hide a preceding interval.
        loads.retain(|p| p.memory_bytes != 0);
        Ok(Self {
            view,
            loads,
            bytes: 0,
            budget,
            retained,
            _loads: reservation,
        })
    }
    pub fn output<T>(&mut self, count: usize) -> Result<Vec<T>, Error> {
        let reservation = self
            .budget
            .reserve(count.checked_mul(size_of::<T>()).ok_or(Error::Limit)?)?;
        let mut output = Vec::new();
        output.try_reserve_exact(count).map_err(|_| Error::Limit)?;
        self.retained.push(reservation);
        Ok(output)
    }
    pub fn owner(
        &self,
        address: u64,
        size: u64,
        initialized: bool,
    ) -> Result<&'v ProgramRange, Error> {
        let i = self.loads.partition_point(|p| p.address <= address);
        let p = self
            .loads
            .get(i.checked_sub(1).ok_or(Error::Address)?)
            .ok_or(Error::Address)?;
        let stop = address.checked_add(size).ok_or(Error::Overflow)?;
        let limit = if initialized {
            p.file.end - p.file.start
        } else {
            p.memory_bytes
        };
        if size == 0 || stop > p.address.checked_add(limit).ok_or(Error::Overflow)? {
            return Err(Error::Address);
        }
        Ok(p)
    }
    pub fn file_address(&self, address: u64, size: u64) -> Result<u64, Error> {
        let p = self.owner(address, size, true)?;
        p.file
            .start
            .checked_add(address - p.address)
            .ok_or(Error::Overflow)
    }
    pub fn file(&mut self, offset: u64, size: u64) -> Result<Bytes, Error> {
        let size = usize::try_from(size).map_err(|_| Error::Limit)?;
        let total = self.bytes.checked_add(size).ok_or(Error::Limit)?;
        if total > MAX_READ_BYTES {
            return Err(Error::Limit);
        }
        charge(&mut self.budget.usage.reads, size, self.budget.limits.reads)?;
        let reservation = self.budget.reserve(size)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(|_| Error::Limit)?;
        bytes.resize(size, 0);
        self.view.read_exact(offset, &mut bytes)?;
        self.bytes = total;
        Ok(Bytes {
            data: bytes,
            reservation,
        })
    }
    pub fn va(&mut self, address: u64, size: u64) -> Result<Bytes, Error> {
        if size == 0 {
            return self.file(0, 0);
        }
        self.file(self.file_address(address, size)?, size)
    }
    pub fn executable(&mut self, address: u64) -> Result<(), Error> {
        if self.owner(address, 1, true)?.flags & 1 == 0 {
            return Err(Error::Address);
        }
        self.va(address, 1)?;
        Ok(())
    }
}

pub(super) type Tags = BTreeMap<u64, Vec<u64>>;
pub(super) fn one(tags: &Tags, tag: u64) -> Option<u64> {
    tags.get(&tag).map(|values| values[0])
}
pub(super) fn group(tags: &Tags, keys: &[u64]) -> Result<bool, Error> {
    let count = keys.iter().filter(|k| tags.contains_key(k)).count();
    if count != 0 && count != keys.len() {
        return Err(Error::Dynamic);
    }
    Ok(count != 0)
}
pub(super) fn named(tag: u64) -> bool {
    matches!(
        tag,
        1 | 14
            | 0x6100_0009
            | 0x6100_000d
            | 0x6100_000f
            | 0x6100_0013
            | 0x6100_0015
            | 0x6100_0041
            | 0x6100_0043
            | 0x6100_0045
            | 0x6100_0047
            | 0x6100_0049
    )
}
pub(super) fn attribute(tag: u64) -> bool {
    matches!(
        tag,
        16 | 24 | 30 | 0x6fff_fffb | 0x6100_0011 | 0x6100_0017 | 0x6100_0019
    )
}
fn repeated(tag: u64) -> bool {
    matches!(
        tag,
        1 | 0x6100_000f
            | 0x6100_0013
            | 0x6100_0015
            | 0x6100_0017
            | 0x6100_0019
            | 0x6100_0045
            | 0x6100_0047
            | 0x6100_0049
    )
}
pub(super) fn tags(bytes: &[u8], budget: &mut Budget) -> Result<(Tags, usize), Error> {
    let mut tags = Tags::new();
    let mut count = 0;
    // The terminator is a counted, charged record.
    walk_records(bytes, Error::Dynamic, |tag, value| {
        count += 1;
        charge(&mut budget.usage.records, 1, budget.limits.records)?;
        if tag == 0 {
            return Ok(());
        }
        if !named(tag)
            && !attribute(tag)
            && !matches!(tag, 2..=13 | 20 | 23 | 25..=28 | 32 | 33
                | 0x6fff_fff9 | 0x6100_003d | 0x6100_003f)
        {
            return Err(Error::UnsupportedTag);
        }
        let values = tags.entry(tag).or_default();
        if !values.is_empty() && !repeated(tag) {
            return Err(Error::Dynamic);
        }
        values.push(value);
        Ok(())
    })?;
    // Two encodings of one namespace group cannot silently override each other.
    for (old, new) in [
        (0x6100_0009, 0x6100_0041),
        (0x6100_000d, 0x6100_0043),
        (0x6100_000f, 0x6100_0045),
        (0x6100_0013, 0x6100_0047),
        (0x6100_0015, 0x6100_0049),
    ] {
        if tags.contains_key(&old) && tags.contains_key(&new) {
            return Err(Error::Dynamic);
        }
    }
    Ok((tags, count))
}

pub(super) struct Strings {
    pub bytes: Bytes,
    ends: Vec<u32>,
    _ends: Reservation,
}
impl Strings {
    pub fn new(bytes: Bytes, budget: &mut Budget) -> Result<Self, Error> {
        if !bytes.is_empty() && (bytes.first() != Some(&0) || bytes.last() != Some(&0)) {
            return Err(Error::Strings);
        }
        // A terminator index and binary searches prevent repeated unbounded suffix
        // scans. Counting first reserves and charges only terminator positions.
        let count = bytes.iter().filter(|&&b| b == 0).count();
        let reservation = budget.reserve(count.checked_mul(4).ok_or(Error::Limit)?)?;
        let mut ends = Vec::new();
        ends.try_reserve_exact(count).map_err(|_| Error::Limit)?;
        ends.extend(
            bytes
                .iter()
                .enumerate()
                .filter_map(|(i, b)| (*b == 0).then_some(i as u32)),
        );
        Ok(Self {
            bytes,
            ends,
            _ends: reservation,
        })
    }
    pub fn name(&self, offset: u64) -> Result<Range<usize>, Error> {
        let start = usize::try_from(offset).map_err(|_| Error::Strings)?;
        if start >= self.bytes.len() {
            return Err(Error::Strings);
        }
        let i = self.ends.partition_point(|&end| (end as usize) < start);
        let end = *self.ends.get(i).ok_or(Error::Strings)? as usize;
        if end - start > MAX_NAME_BYTES {
            return Err(Error::Limit);
        }
        Ok(start..end)
    }
}

#[cfg(test)]
mod tests {
    use super::super::budget::InspectionLimits;
    use super::*;

    #[test]
    fn string_index_reserves_one_word_per_terminator() {
        let data = b"\0name\0longer name\0".to_vec();
        let exact = data.len() + 3 * 4;
        for (workspace, ok) in [(exact, true), (exact - 1, false)] {
            let mut budget = Budget::new(InspectionLimits {
                workspace,
                ..Default::default()
            });
            let reservation = budget.reserve(data.len()).unwrap();
            let bytes = Bytes {
                data: data.clone(),
                reservation,
            };
            let strings = Strings::new(bytes, &mut budget);
            assert_eq!(strings.is_ok(), ok, "workspace {workspace}");
            if let Ok(strings) = strings {
                assert_eq!(strings.name(1).unwrap(), 1..5);
                assert_eq!(strings.name(6).unwrap(), 6..17);
            }
        }
    }
}
