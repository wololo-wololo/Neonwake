//! Replay-local backing model. It is a deterministic test model, not the runtime
//! memory service (NW-17), and holds no host pointers or Vulkan handles.

use std::collections::BTreeMap;

use crate::{Diagnostic, Reason};

#[derive(Debug)]
pub struct Backing {
    pub bytes: Vec<u8>,
    /// Starts at 1 and advances on every published span.
    pub generation: u64,
    /// Whether this backing is listed in `Memory::published`.
    published: bool,
}

impl Backing {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            generation: 1,
            published: false,
        }
    }
}

#[derive(Debug)]
pub struct Mapping {
    pub size: usize,
    pub backing: usize,
    pub offset: usize,
    pub writable: bool,
}

/// A checked backing range and the generation it was resolved against.
#[derive(Debug)]
pub struct Span {
    backing: usize,
    offset: usize,
    len: usize,
    generation: u64,
}

#[derive(Debug, Default)]
pub struct Memory {
    pub backings: Vec<Backing>,
    /// Non-overlapping mappings, keyed by guest address.
    pub(crate) mappings: BTreeMap<u64, Mapping>,
    /// Each backing published to since the list was last taken or cleared,
    /// once, so it never holds more entries than there are backings.
    published: Vec<usize>,
}

impl Memory {
    /// Returns and clears the published backings, in backing order, with their
    /// current generations. O(k log k) for k backings.
    pub fn take_published(&mut self) -> Vec<(usize, u64)> {
        let mut published = std::mem::take(&mut self.published);
        published.sort_unstable();
        published
            .into_iter()
            .map(|index| {
                let backing = &mut self.backings[index];
                backing.published = false;
                (index, backing.generation)
            })
            .collect()
    }

    /// Clears the published backings in O(k) for k backings.
    pub fn clear_published(&mut self) {
        for index in self.published.drain(..) {
            self.backings[index].published = false;
        }
    }

    /// Checks a non-empty backing range in O(1).
    pub fn span(&self, backing: usize, offset: usize, len: usize) -> Result<Span, Reason> {
        let target = self.backings.get(backing).ok_or(Reason::UnknownReference)?;
        match offset.checked_add(len) {
            Some(end) if len > 0 && end <= target.bytes.len() => Ok(Span {
                backing,
                offset,
                len,
                generation: target.generation,
            }),
            _ => Err(Reason::RangeOutOfBounds),
        }
    }

    /// Adds a mapping in O(log n). As mappings never overlap, only the last one
    /// starting before the new end can collide with it.
    pub fn map(&mut self, va: u64, mapping: Mapping) -> Result<(), Reason> {
        self.span(mapping.backing, mapping.offset, mapping.size)?;
        let end = va
            .checked_add(mapping.size as u64)
            .ok_or(Reason::RangeOutOfBounds)?;
        if let Some((start, previous)) = self.mappings.range(..end).next_back()
            && start + previous.size as u64 > va
        {
            return Err(Reason::OverlappingMapping);
        }
        self.mappings.insert(va, mapping);
        Ok(())
    }

    pub fn mapping_count(&self) -> usize {
        self.mappings.len()
    }

    pub fn unmap_all(&mut self) {
        self.mappings.clear();
    }

    /// Resolves the whole guest range in O(log n + spans), or fails. It never
    /// truncates a range or substitutes bytes.
    pub fn resolve(&self, va: u64, len: usize, write: bool) -> Result<Vec<Span>, Diagnostic> {
        let end = va
            .checked_add(len as u64)
            .ok_or(Diagnostic::with_value(Reason::RangeOutOfBounds, va))?;
        let first = self
            .mappings
            .range(..=va)
            .next_back()
            .map_or(va, |(&start, _)| start);
        let mut spans = Vec::new();
        let mut cursor = va;
        for (&start, mapping) in self.mappings.range(first..end) {
            let mapping_end = start + mapping.size as u64;
            if cursor < start || cursor >= mapping_end {
                break;
            }
            if write && !mapping.writable {
                return Err(Diagnostic::with_value(Reason::AccessDenied, cursor));
            }
            let stop = end.min(mapping_end);
            let offset = mapping.offset + (cursor - start) as usize;
            spans.push(self.span(mapping.backing, offset, (stop - cursor) as usize)?);
            cursor = stop;
        }
        if cursor < end {
            return Err(Diagnostic::with_value(Reason::MissingBacking, cursor));
        }
        Ok(spans)
    }

    pub fn bytes(&self, span: &Span) -> &[u8] {
        &self.backings[span.backing].bytes[span.offset..span.offset + span.len]
    }

    pub fn read(&self, spans: &[Span]) -> Vec<u8> {
        let mut out = Vec::with_capacity(spans.iter().map(|span| span.len).sum());
        for span in spans {
            out.extend_from_slice(self.bytes(span));
        }
        out
    }

    /// Writes every span, or nothing if a backing changed after it was resolved.
    pub fn publish(&mut self, spans: &[Span], bytes: &[u8]) -> Result<(), Reason> {
        let stale = |span: &Span| self.backings[span.backing].generation != span.generation;
        let len: usize = spans.iter().map(|span| span.len).sum();
        if len != bytes.len() || spans.iter().any(stale) {
            return Err(Reason::PublicationFailure);
        }
        let mut rest = bytes;
        for span in spans {
            let (part, tail) = rest.split_at(span.len);
            let backing = &mut self.backings[span.backing];
            backing.bytes[span.offset..span.offset + span.len].copy_from_slice(part);
            backing.generation += 1;
            if !backing.published {
                backing.published = true;
                self.published.push(span.backing);
            }
            rest = tail;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two backings; 0x100..0x104 and 0x104..0x108 are adjacent, 0x110 is alone.
    fn memory() -> Memory {
        let mut memory = Memory::default();
        for fill in [1, 2] {
            memory.backings.push(Backing::new(vec![fill; 4]));
        }
        for (va, backing, writable) in [(0x104, 1, true), (0x100, 0, true), (0x110, 0, false)] {
            memory.map(va, mapping(4, backing, writable)).unwrap();
        }
        memory
    }

    fn mapping(size: usize, backing: usize, writable: bool) -> Mapping {
        Mapping {
            size,
            backing,
            offset: 0,
            writable,
        }
    }

    #[test]
    fn resolves_across_adjacent_mappings() {
        let memory = memory();
        let spans = memory.resolve(0x102, 4, true).unwrap();
        assert_eq!(memory.read(&spans), [1, 1, 2, 2]);
    }

    #[test]
    fn rejects_gaps_at_the_first_missing_address() {
        let memory = memory();
        for (va, len, missing) in [(0xfe, 4, 0xfe), (0x106, 12, 0x108), (0x200, 4, 0x200)] {
            let error = memory.resolve(va, len, false).unwrap_err();
            let expected = Diagnostic::with_value(Reason::MissingBacking, missing);
            assert_eq!(error, expected);
        }
    }

    #[test]
    fn rejects_writes_to_read_only_mappings_and_address_overflow() {
        let memory = memory();
        let reason = |va, len| memory.resolve(va, len, true).unwrap_err().reason;
        assert_eq!(reason(0x110, 4), Reason::AccessDenied);
        assert_eq!(reason(u64::MAX, 4), Reason::RangeOutOfBounds);
    }

    #[test]
    fn rejects_overlaps_on_either_side_but_allows_adjacency() {
        let mut memory = memory();
        for (va, size) in [(0xfe, 4), (0x107, 2), (0x10e, 4), (0x111, 1), (0x100, 4)] {
            let result = memory.map(va, mapping(size, 0, true));
            assert_eq!(result, Err(Reason::OverlappingMapping), "{va:#x}");
        }
        assert_eq!(memory.map(0x108, mapping(4, 0, true)), Ok(()));
    }

    #[test]
    fn published_backings_are_listed_once_until_taken() {
        let mut memory = memory();
        for _ in 0..100 {
            let spans = memory.resolve(0x100, 8, true).unwrap();
            memory.publish(&spans, &[3; 8]).unwrap();
        }
        assert_eq!(memory.published.len(), 2);
        assert_eq!(memory.take_published(), [(0, 101), (1, 101)]);
        assert_eq!(memory.take_published(), []);

        // Taking or clearing resets the flags, so a backing can be listed again.
        let spans = memory.resolve(0x104, 4, true).unwrap();
        memory.publish(&spans, &[4; 4]).unwrap();
        memory.clear_published();
        let spans = memory.resolve(0x104, 4, true).unwrap();
        memory.publish(&spans, &[5; 4]).unwrap();
        assert_eq!(memory.take_published(), [(1, 103)]);
    }

    #[test]
    fn stale_publication_writes_nothing() {
        let mut memory = memory();
        let stale = memory.resolve(0x100, 8, true).unwrap();
        let newer = memory.resolve(0x104, 4, true).unwrap();
        memory.publish(&newer, &[9; 4]).unwrap();

        let result = memory.publish(&stale, &[7; 8]);

        assert_eq!(result, Err(Reason::PublicationFailure));
        assert_eq!(memory.backings[0].bytes, [1; 4]);
        assert_eq!(memory.backings[1].bytes, [9; 4]);
    }
}
