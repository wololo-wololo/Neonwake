//! Runtime evidence that a delegated shared preinit span was consumed by its
//! owning `DT_INIT` (docs/PREINIT_OWNERSHIP.md).

use nw_memory::{ByteRange, GuestVa};

/// Slots of one delegated span that guest instruction loads have read during
/// the owning call. Only a successful 8-byte load exactly at a slot counts.
/// Storage is one bit per slot, at most `MAX_ARRAY_ENTRIES` bits.
#[derive(Debug)]
pub(crate) struct SlotWatch {
    start: u64,
    slots: u64,
    seen: Box<[u64]>,
    remaining: u64,
}

impl SlotWatch {
    /// A span is nonempty (as every `ByteRange` is), 8-byte aligned and a
    /// whole number of slots; the lifecycle established this when it recorded
    /// the delegation. O(S/64).
    pub(crate) fn new(span: ByteRange) -> Option<Self> {
        let (start, len) = (span.start().0, span.len());
        if start % 8 != 0 || len % 8 != 0 {
            return None;
        }
        let slots = len / 8;
        if slots > super::MAX_ARRAY_ENTRIES as u64 {
            return None;
        }
        let words = usize::try_from(slots.div_ceil(64)).ok()?;
        Some(Self {
            start,
            slots,
            seen: vec![0; words].into_boxed_slice(),
            remaining: slots,
        })
    }

    /// Records one successful guest instruction load. O(1).
    #[inline]
    pub(crate) fn note(&mut self, address: GuestVa, width: usize) {
        if width != 8 {
            return;
        }
        let Some(offset) = address.0.checked_sub(self.start) else {
            return;
        };
        if offset % 8 != 0 || offset / 8 >= self.slots {
            return;
        }
        let slot = offset / 8;
        let (word, bit) = ((slot / 64) as usize, 1u64 << (slot % 64));
        if self.seen[word] & bit == 0 {
            self.seen[word] |= bit;
            self.remaining -= 1;
        }
    }

    /// Every slot was read at least once. O(1).
    pub(crate) fn complete(&self) -> bool {
        self.remaining == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(start: u64, len: u64) -> ByteRange {
        ByteRange::new(GuestVa(start), len).unwrap()
    }

    #[test]
    fn only_exact_aligned_eight_byte_slot_loads_count() {
        let mut w = SlotWatch::new(span(0x1000, 24)).unwrap();
        assert!(!w.complete());
        // Outside, partial, unaligned and wrong-width loads do not count.
        w.note(GuestVa(0xff8), 8);
        w.note(GuestVa(0x1018), 8);
        w.note(GuestVa(0x1004), 8);
        w.note(GuestVa(0x1000), 4);
        w.note(GuestVa(0x1008), 1);
        assert_eq!(w.remaining, 3);
        w.note(GuestVa(0x1000), 8);
        w.note(GuestVa(0x1000), 8);
        assert_eq!(w.remaining, 2);
        w.note(GuestVa(0x1010), 8);
        assert!(!w.complete());
        w.note(GuestVa(0x1008), 8);
        assert!(w.complete());
    }

    #[test]
    fn bitmap_spans_more_than_one_word() {
        let mut w = SlotWatch::new(span(0x2000, 65 * 8)).unwrap();
        assert_eq!(w.seen.len(), 2);
        for slot in 0..65 {
            assert!(!w.complete());
            w.note(GuestVa(0x2000 + slot * 8), 8);
        }
        assert!(w.complete());
    }

    #[test]
    fn rejects_misaligned_or_oversized_spans() {
        assert!(SlotWatch::new(span(0x1004, 8)).is_none());
        assert!(SlotWatch::new(span(0x1000, 12)).is_none());
        let cap = super::super::MAX_ARRAY_ENTRIES as u64;
        assert!(SlotWatch::new(span(0x1000, cap * 8)).is_some());
        assert!(SlotWatch::new(span(0x1000, (cap + 1) * 8)).is_none());
    }
}
