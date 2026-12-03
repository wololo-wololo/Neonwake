//! Complete bounded address-table materialization for unknown pointer reachability.
//! The table ABI is shared by the authored hardware consumer and future lowering.
#![forbid(unsafe_code)]
use crate::schedule::{Binding, Error, MAX_BINDINGS, Operation, Plan};
use nw_memory::{ByteRange, GuestVa, MappingInfo, MappingSnapshot, Memory, Protection};

/// Vulkan allocations owned by this scheduler, including requirements padding.
/// Resident bytes are unavailable through the portable Vulkan API; never infer
/// them from allocation sizes. Uploads include tables and source staging.
/// Imported bytes count host windows imported with `VK_EXT_external_memory_host`,
/// cumulatively like `uploaded_bytes`; while live they are also in
/// `allocated_bytes`. Only the #111 measurement imports, so the scheduler's
/// count is a tripwire that stays zero until an import path is wired in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocationUsage {
    pub allocated_bytes: u64,
    pub device_local_bytes: u64,
    pub allocations: u32,
    pub peak_allocated_bytes: u64,
    pub uploaded_bytes: u64,
    pub imported_bytes: u64,
    pub resident_bytes: Option<u64>,
}

/// Authored 48-byte BVH node: two little-endian u64 child addresses, three u32
/// minimum coordinates, three maximum coordinates, u32 payload and u32 tag
/// (0 branch, 1 leaf). A point query uses (selector, selector, selector).
/// This is a bounded BVH memory test, not a console format or ray-tracing implementation.
#[derive(Clone, Copy, Debug)]
pub struct Walk {
    pub root: GuestVa,
    pub selector: u32,
    pub max_steps: u32,
}

pub(crate) fn admit(
    memory: &Memory,
    required: &[ByteRange],
    walk: Walk,
    output: Binding,
) -> Result<(MappingSnapshot, Vec<Binding>, Operation), Error> {
    if required.len() > MAX_BINDINGS
        || walk.max_steps == 0
        || walk.max_steps > 1024
        || !output.write
        || output.range.len() != 8
    {
        return Err(Error::Invalid);
    }
    // Reserve one binding for the result/atomic pair. All mapped ranges, not
    // caller-selected hints, define the conservative reachable set.
    let snapshot = memory.snapshot_mappings(MAX_BINDINGS - 1)?;
    check_coverage(snapshot.entries(), required)?;
    let mut bindings: Vec<_> = snapshot
        .entries()
        .iter()
        .filter(|e| e.protection != Protection::None)
        .map(|e| Binding {
            mapping: e.mapping,
            range: e.mapping.range(),
            write: false,
        })
        .collect();
    let index = bindings.len();
    bindings.push(output);
    Ok((
        snapshot,
        bindings,
        Operation::Walk {
            root: walk.root.0,
            selector: walk.selector,
            max_steps: walk.max_steps,
            output: index,
        },
    ))
}

/// Checks that every byte of `required` lies in a readable mapping of
/// `entries`, which are sorted by guest address and disjoint, and reports the
/// lowest address that does not: `InvalidGuestAddress` for a hole,
/// `GuestPermission` for a protected mapping.
///
/// O(R log R + M) time and O(R) memory for R ranges and M mappings: the ranges
/// are sorted once, then one sweep visits each range and mapping in order.
/// Skipping bytes an earlier range already checked merges overlapping ranges.
fn check_coverage(entries: &[MappingInfo], required: &[ByteRange]) -> Result<(), Error> {
    let mut ranges: Vec<_> = required
        .iter()
        .map(|r| (r.start().0, r.start().0 + r.len()))
        .collect();
    ranges.sort_unstable();
    let mut entries = entries
        .iter()
        .map(|e| {
            let r = e.mapping.range();
            (r.start().0 + r.len(), r.start().0, e.protection)
        })
        .peekable();
    // Every byte below `checked` is known to be covered.
    let mut checked = 0;
    for (start, end) in ranges {
        let mut address = start.max(checked);
        while address < end {
            // Mappings ending at or before `address` cannot cover later bytes.
            while entries.next_if(|&(stop, _, _)| stop <= address).is_some() {}
            let &(stop, first, protection) = entries.peek().ok_or(Error::InvalidGuestAddress)?;
            if first > address {
                return Err(Error::InvalidGuestAddress);
            }
            if protection == Protection::None {
                return Err(Error::GuestPermission);
            }
            address = end.min(stop);
        }
        checked = checked.max(end);
    }
    Ok(())
}

/// Words per table row.
pub(crate) const ROW_WORDS: usize = 6;

/// Sorted, immutable table. Every row encodes start/end u64, arena word offset
/// and readable flag as six little-endian u32 words.
///
/// The table needs no generations: the snapshot it is built from pins every
/// row, holes and protected rows included, until the batch completes, and
/// [`Self::build`] checks that each readable row is the mapping, generation
/// included, whose read lease supplies its bytes.
pub(crate) struct AddressTable {
    pub words: Vec<u32>,
    pub arena_bytes: usize,
}
impl AddressTable {
    pub fn encoded(&self) -> Vec<u8> {
        self.words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
    /// Builds the table for `plan`, whose leading `bindings` must be the
    /// readable snapshot entries in order, each covering its whole mapping.
    ///
    /// # Errors
    ///
    /// `Invalid` if a readable entry has no binding of exactly its range.
    pub fn build(
        snapshot: &MappingSnapshot,
        plan: &Plan,
        bindings: &[Binding],
    ) -> Result<Self, Error> {
        let mut bases = Vec::with_capacity(plan.inputs().len());
        let mut size = 0;
        for bytes in plan.inputs() {
            bases.push(size);
            size += bytes.len();
        }
        let mut words = Vec::with_capacity(snapshot.entries().len() * ROW_WORDS);
        let mut readable = 0;
        for e in snapshot.entries() {
            let range = e.mapping.range();
            let start = range.start().0;
            let end = start + range.len();
            let offset = if e.protection != Protection::None {
                // This is the generation check. The read lease on the binding
                // proved its mapping, generation included, live, and the
                // snapshot keeps every entry live, so a binding of the same
                // range is this entry's mapping and generation.
                if bindings.get(readable).map(|b| b.range) != Some(range) {
                    return Err(Error::Invalid);
                }
                let s = plan.slices().get(readable).ok_or(Error::Invalid)?;
                readable += 1;
                bases[s.group] + s.offset
            } else {
                0
            };
            words.extend([
                start as u32,
                (start >> 32) as u32,
                end as u32,
                (end >> 32) as u32,
                (offset / 4) as u32,
                u32::from(e.protection != Protection::None),
            ]);
        }
        Ok(Self {
            words,
            arena_bytes: size,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_memory::Backend;

    /// The error for the lowest uncovered byte of `required`, found byte by byte.
    fn oracle(entries: &[MappingInfo], required: &[ByteRange]) -> Result<(), Error> {
        let lowest = required
            .iter()
            .flat_map(|r| r.start().0..r.start().0 + r.len())
            .filter_map(|a| {
                let e = entries.iter().find(|e| {
                    let r = e.mapping.range();
                    r.start().0 <= a && a < r.start().0 + r.len()
                });
                match e {
                    None => Some((a, Error::InvalidGuestAddress)),
                    Some(e) if e.protection == Protection::None => {
                        Some((a, Error::GuestPermission))
                    }
                    Some(_) => None,
                }
            })
            .min_by_key(|&(a, _)| a);
        lowest.map_or(Ok(()), |(_, e)| Err(e))
    }

    #[test]
    fn coverage_matches_a_byte_by_byte_check() {
        // Random layouts with adjacent mappings, holes and protected views,
        // against ranges that overlap, repeat, span many mappings or are absent.
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..5000 {
            let m = Memory::with_backend(512, Backend::Model);
            let b = m.allocate(512).unwrap();
            let mut address = next(3) * 8;
            for _ in 0..next(64) {
                let len = 1 + next(64);
                let protection =
                    [Protection::None, Protection::Read, Protection::ReadWrite][next(3) as usize];
                let r = ByteRange::new(GuestVa(address), len).unwrap();
                m.map(r, b, 0, protection).unwrap();
                // Zero gaps make adjacent mappings.
                address += len + [0, 0, 1, 8, 40][next(5) as usize];
            }
            let required: Vec<_> = (0..next(7))
                .map(|_| ByteRange::new(GuestVa(next(address + 16)), 1 + next(300)).unwrap())
                .collect();
            let snapshot = m.snapshot_mappings(MAX_BINDINGS - 1).unwrap();
            let entries = snapshot.entries();
            assert_eq!(
                check_coverage(entries, &required),
                oracle(entries, &required),
                "{required:?}"
            );
        }
    }

    #[test]
    fn coverage_edge_cases() {
        let m = Memory::with_backend(64, Backend::Model);
        let b = m.allocate(64).unwrap();
        let r = |a, n| ByteRange::new(GuestVa(a), n).unwrap();
        // [0, 16) and [16, 32) are adjacent, [40, 48) follows a hole and
        // [48, 56) is protected.
        m.map(r(0, 16), b, 0, Protection::Read).unwrap();
        m.map(r(16, 16), b, 16, Protection::ReadWrite).unwrap();
        m.map(r(40, 8), b, 0, Protection::Read).unwrap();
        m.map(r(48, 8), b, 0, Protection::None).unwrap();
        let snapshot = m.snapshot_mappings(MAX_BINDINGS - 1).unwrap();
        let entries = snapshot.entries();
        let check = |required: &[ByteRange]| check_coverage(entries, required);
        assert_eq!(check(&[]), Ok(()));
        assert_eq!(check(&[r(0, 32)]), Ok(()));
        // Overlapping ranges, in reverse order, reuse already passed mappings.
        assert_eq!(check(&[r(20, 4), r(8, 20), r(0, 32), r(4, 1)]), Ok(()));
        assert_eq!(check(&[r(0, 33)]), Err(Error::InvalidGuestAddress));
        assert_eq!(check(&[r(40, 9)]), Err(Error::GuestPermission));
        // The lowest failing byte decides, whatever the order of the ranges.
        assert_eq!(
            check(&[r(48, 1), r(32, 1)]),
            Err(Error::InvalidGuestAddress)
        );
        assert_eq!(check(&[r(56, 1), r(40, 16)]), Err(Error::GuestPermission));
    }
}
