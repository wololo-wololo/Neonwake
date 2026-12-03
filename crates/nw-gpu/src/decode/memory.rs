//! Canonical command hazards in a frozen address table and content snapshot.
use super::{Intervals, Reason, bounds, range};
use nw_memory::{BackingId, ByteRange, CpuLease, GuestVa, MappingSnapshot, Memory, Protection};
use std::collections::BTreeMap;

/// Complete mapping table cap, checked before snapshot enumeration.
pub const MAX_MAPPINGS: usize = 65_536;
/// Cumulative mapping spans translated by fetches and writes in one decode.
pub const MAX_TRANSLATED_SPANS: usize = 65_536;

struct Span {
    mapping: usize,
    backing: BackingId,
    bytes: ByteRange,
    guest: u64,
}

#[cfg(test)]
mod tests;

pub(super) struct CommandMemory<'m> {
    memory: &'m Memory,
    table: MappingSnapshot,
    // One immutable lease per fetched mapping, retained until decode returns.
    // A lease excludes writers through ALL aliases of its backing. Acquiring
    // subsequent leases is nonblocking, so no lock-order wait is possible.
    leases: BTreeMap<usize, CpuLease>,
    fetched: BTreeMap<BackingId, Intervals>,
    written: BTreeMap<BackingId, Intervals>,
    translated: usize,
    /// Reused by every fetch and write, so translating allocates at most
    /// once per decode plus amortized growth.
    spans: Vec<Span>,
}

impl<'m> CommandMemory<'m> {
    pub(super) fn new(memory: &'m Memory) -> Result<Self, Reason> {
        let table = memory.snapshot_mappings(MAX_MAPPINGS).map_err(|error| {
            if error == nw_memory::Error::Capacity {
                Reason::Budget
            } else {
                Reason::Memory { address: 0, error }
            }
        })?;
        Ok(Self {
            memory,
            table,
            leases: BTreeMap::new(),
            fetched: BTreeMap::new(),
            written: BTreeMap::new(),
            translated: 0,
            spans: Vec::new(),
        })
    }

    /// Translates `r` into `self.spans`, replacing its contents.
    fn spans(&mut self, r: ByteRange, write: bool) -> Result<(), Reason> {
        let (mut guest, end) = bounds(r);
        let entries = self.table.entries();
        let mut index = entries.partition_point(|e| bounds(e.mapping.range()).1 <= guest);
        let spans = &mut self.spans;
        spans.clear();
        while guest < end {
            // Charge before inspecting or allocating each span, including on
            // failure. Large repeated DMA ranges cannot multiply D by M.
            if self.translated == MAX_TRANSLATED_SPANS {
                return Err(Reason::Budget);
            }
            self.translated += 1;
            let fail = |error| Reason::Memory {
                address: guest,
                error,
            };
            let info = entries
                .get(index)
                .ok_or_else(|| fail(nw_memory::Error::OutOfBounds))?;
            let (start, stop) = bounds(info.mapping.range());
            if guest < start {
                return Err(fail(nw_memory::Error::OutOfBounds));
            }
            if info.protection == Protection::None
                || (write && info.protection != Protection::ReadWrite)
            {
                return Err(fail(nw_memory::Error::Permission));
            }
            let len = end.min(stop) - guest;
            // Mapping construction already validates its full backing range;
            // retain checked arithmetic at this untrusted translation boundary.
            let offset = (info.offset as u64)
                .checked_add(guest - start)
                .ok_or(Reason::AddressOverflow)?;
            spans.push(Span {
                mapping: index,
                backing: info.backing,
                bytes: range(offset, len)?,
                guest,
            });
            guest += len;
            index += 1;
        }
        Ok(())
    }

    pub(super) fn fetch(&mut self, range: ByteRange, bytes: &mut [u8]) -> Result<(), Reason> {
        self.spans(range, false)?;
        for span in &self.spans {
            if let Some(offset) = self
                .written
                .get(&span.backing)
                .and_then(|set| set.overlap(span.bytes))
            {
                return Err(Reason::GpuProducedCommands {
                    address: span.guest + (offset - span.bytes.start().0),
                });
            }
            if let std::collections::btree_map::Entry::Vacant(entry) =
                self.leases.entry(span.mapping)
            {
                let lease = self
                    .memory
                    .try_lease_read(self.table.entries()[span.mapping].mapping)
                    .map_err(|error| Reason::Memory {
                        address: span.guest,
                        error,
                    })?;
                entry.insert(lease);
            }
        }
        // All fetched backing leases remain pinned, including earlier buffers.
        // Thus every copied command byte coexists at the last lease acquisition.
        for span in &self.spans {
            let start = (span.guest - range.start().0) as usize;
            let end = start + span.bytes.len() as usize;
            self.leases[&span.mapping]
                .read(GuestVa(span.guest), &mut bytes[start..end])
                .map_err(|error| Reason::Memory {
                    address: span.guest,
                    error,
                })?;
            self.fetched
                .entry(span.backing)
                .or_default()
                .insert(span.bytes);
        }
        Ok(())
    }

    pub(super) fn record(&mut self, range: ByteRange) -> Result<(), Reason> {
        self.spans(range, true)?;
        for span in &self.spans {
            if let Some(offset) = self
                .fetched
                .get(&span.backing)
                .and_then(|set| set.overlap(span.bytes))
            {
                return Err(Reason::WritesCommands {
                    address: span.guest + (offset - span.bytes.start().0),
                });
            }
            self.written
                .entry(span.backing)
                .or_default()
                .insert(span.bytes);
        }
        Ok(())
    }
}
