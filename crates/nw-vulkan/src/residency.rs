//! Complete bounded address-table materialization for unknown pointer reachability.
//! The table ABI is shared by the authored hardware consumer and future lowering.
#![forbid(unsafe_code)]
use crate::schedule::{Binding, Error, MAX_BINDINGS, Operation, Plan};
use nw_memory::{ByteRange, GuestVa, MappingSnapshot, Memory, Protection};

/// Vulkan allocations owned by this scheduler, including requirements padding.
/// Resident bytes are unavailable through the portable Vulkan API; never infer
/// them from allocation sizes. Uploads include tables and source staging.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocationUsage {
    pub allocated_bytes: u64,
    pub device_local_bytes: u64,
    pub allocations: u32,
    pub peak_allocated_bytes: u64,
    pub uploaded_bytes: u64,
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
    for &range in required {
        let mut address = range.start().0;
        let end = address + range.len();
        while address < end {
            let i = snapshot
                .entries()
                .partition_point(|e| e.mapping.range().start().0 <= address);
            let e = i
                .checked_sub(1)
                .and_then(|i| snapshot.entries().get(i))
                .ok_or(Error::InvalidGuestAddress)?;
            let r = e.mapping.range();
            let stop = r.start().0 + r.len();
            if address >= stop {
                return Err(Error::InvalidGuestAddress);
            }
            if e.protection == Protection::None {
                return Err(Error::GuestPermission);
            }
            address = end.min(stop);
        }
    }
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

/// Sorted, immutable table. Every row encodes start/end u64, arena word offset,
/// readable flag and mapping generation u64 as eight little-endian u32 words.
pub(crate) struct AddressTable {
    pub words: Vec<u32>,
    pub arena_bytes: usize,
}
impl AddressTable {
    pub fn encoded(&self) -> Vec<u8> {
        self.words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
    pub fn build(snapshot: &MappingSnapshot, plan: &Plan) -> Result<Self, Error> {
        let mut bases = Vec::new();
        let mut size = 0;
        for bytes in plan.inputs() {
            bases.push(size);
            size += bytes.len();
        }
        let mut words = Vec::with_capacity(snapshot.entries().len() * 8);
        let mut readable = 0;
        for e in snapshot.entries() {
            let range = e.mapping.range();
            let start = range.start().0;
            let end = start + range.len();
            let offset = if e.protection != Protection::None {
                let s = plan.slices().get(readable).ok_or(Error::Invalid)?;
                readable += 1;
                bases[s.group] + s.offset
            } else {
                0
            };
            let generation = e.mapping.generation().diagnostic_value();
            words.extend([
                start as u32,
                (start >> 32) as u32,
                end as u32,
                (end >> 32) as u32,
                (offset / 4) as u32,
                u32::from(e.protection != Protection::None),
                generation as u32,
                (generation >> 32) as u32,
            ]);
        }
        Ok(Self {
            words,
            arena_bytes: size,
        })
    }
}
