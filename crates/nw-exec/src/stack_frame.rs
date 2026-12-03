//! Canonical ownership of the native adapter's 16-byte import frame.
use crate::Error;
use nw_memory::BackingId;
use std::{collections::BTreeMap, sync::Mutex};

// BackingId is process-unique and never reused. Sharing this registry across
// runtimes also covers a parked run while a different coordinator owns bytes.
static FRAMES: Mutex<BTreeMap<(BackingId, u64), u64>> = Mutex::new(BTreeMap::new());

/// A claim on canonical import-frame bytes. It grants no byte access: the
/// participant still needs its current memory-port epoch for every copy.
/// Released on drop, including failure before native entry.
pub struct StackFrameClaim {
    key: (BackingId, u64),
}

impl StackFrameClaim {
    pub(crate) fn new(backing: BackingId, start: u64) -> Result<Self, Error> {
        let end = start.checked_add(16).ok_or(Error::Stack)?;
        let key = (backing, start);
        let mut frames = FRAMES.lock().unwrap_or_else(|p| p.into_inner());
        if overlaps(&frames, key, end) {
            return Err(Error::Stack);
        }
        frames.insert(key, end);
        Ok(Self { key })
    }
}

// Stored intervals never overlap. Only the predecessor and successor can
// conflict: O(log R) time, at most two interval comparisons, no temporary heap.
fn overlaps(frames: &BTreeMap<(BackingId, u64), u64>, key: (BackingId, u64), end: u64) -> bool {
    frames
        .range(..=key)
        .next_back()
        .is_some_and(|(&(backing, _), &prior_end)| backing == key.0 && prior_end > key.1)
        || frames
            .range(key..)
            .next()
            .is_some_and(|(&(backing, start), _)| backing == key.0 && start < end)
}

impl Drop for StackFrameClaim {
    fn drop(&mut self) {
        FRAMES
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_memory::{Backend, Memory};

    #[test]
    fn canonical_intervals_reject_both_overlap_directions_and_release() {
        let memory = Memory::with_backend(4096, Backend::Model);
        let backing = memory.allocate(4096).unwrap();
        let first = StackFrameClaim::new(backing, 32).unwrap();
        for start in [17, 24, 32, 40, 47] {
            assert!(matches!(
                StackFrameClaim::new(backing, start),
                Err(Error::Stack)
            ));
        }
        let before = StackFrameClaim::new(backing, 16).unwrap();
        let after = StackFrameClaim::new(backing, 48).unwrap();
        drop(first);
        drop(StackFrameClaim::new(backing, 32).unwrap());
        drop((before, after));
    }

    #[test]
    fn bounded_interval_queries_at_increasing_live_counts() {
        for count in [1, 8, 64] {
            let memory = Memory::with_backend(4096, Backend::Model);
            let backing = memory.allocate(4096).unwrap();
            let mut frames = BTreeMap::new();
            for index in 0..count {
                frames.insert((backing, index * 32), index * 32 + 16);
            }
            for index in 0..count {
                assert!(overlaps(
                    &frames,
                    (backing, index * 32 + 8),
                    index * 32 + 24
                ));
                assert!(!overlaps(
                    &frames,
                    (backing, index * 32 + 16),
                    index * 32 + 32
                ));
            }
            assert_eq!(frames.len(), count as usize);
        }
    }
}
