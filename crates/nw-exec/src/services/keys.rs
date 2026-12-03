//! Thread-specific data keys (#67 slice 6), with FreeBSD libthr semantics
//! (`lib/libthr/thread/thr_spec.c`), written from that behaviour.
//!
//! One process-wide table of [`KEYS_MAX`] keys; each guest thread holds its
//! own values ([`Values`]). A key is its 1-based table index. Deleting a key
//! frees its index for reuse, and a per-key sequence number makes every
//! value set under the old key invisible to the new one. Destructors are
//! recorded per key and run, in key order and for at most
//! [`DESTRUCTOR_ITERATIONS`] passes, one call at a time through [`Keys::next`],
//! so each can run as a guest callback on the exiting thread.
use super::errno::Errno;

/// FreeBSD `PTHREAD_KEYS_MAX`.
pub const KEYS_MAX: usize = 256;
/// FreeBSD `PTHREAD_DESTRUCTOR_ITERATIONS`.
pub const DESTRUCTOR_ITERATIONS: usize = 4;
const WORDS: usize = KEYS_MAX / 64;

/// The key table, shared by every thread of the process.
pub(super) struct Keys {
    /// One bit per allocated key index.
    allocated: [u64; WORDS],
    destructor: [u64; KEYS_MAX],
    /// Bumped by every create of the index, so values set under a deleted
    /// key never show through a later key at the same index.
    seqno: [u64; KEYS_MAX],
}

/// One thread's values: `(value, seqno)` per key index, allocated at the
/// first set (as libthr does), and the count of non-null values.
#[derive(Default)]
pub(super) struct Values {
    slots: Option<Box<[(u64, u64)]>>,
    count: usize,
}

/// The key index of a guest key, if it is in range. libthr computes
/// `key - 1` as unsigned, so 0 and negative keys are out of range too.
fn index(key: i64) -> Option<usize> {
    let index = key.checked_sub(1)?;
    usize::try_from(index).ok().filter(|&i| i < KEYS_MAX)
}

impl Keys {
    pub(super) fn new() -> Self {
        Self {
            allocated: [0; WORDS],
            destructor: [0; KEYS_MAX],
            seqno: [0; KEYS_MAX],
        }
    }
    fn is_allocated(&self, index: usize) -> bool {
        self.allocated[index / 64] & 1 << (index % 64) != 0
    }

    /// Allocates the lowest free key with `destructor` (0 for none).
    /// EAGAIN when all [`KEYS_MAX`] are allocated. O(KEYS_MAX / 64).
    pub(super) fn create(&mut self, destructor: u64) -> Result<i64, Errno> {
        let (word, bits) = self
            .allocated
            .iter()
            .enumerate()
            .find(|(_, bits)| **bits != u64::MAX)
            .ok_or(Errno::EAGAIN)?;
        let index = word * 64 + bits.trailing_ones() as usize;
        self.allocated[word] |= 1 << (index % 64);
        self.destructor[index] = destructor;
        self.seqno[index] = self.seqno[index].wrapping_add(1);
        Ok(index as i64 + 1)
    }
    /// Frees `key`. No destructor runs, and values still set in threads
    /// become invisible (POSIX `pthread_key_delete`). EINVAL for a key out
    /// of range or not allocated. O(1).
    pub(super) fn delete(&mut self, key: i64) -> Result<(), Errno> {
        let index = index(key).ok_or(Errno::EINVAL)?;
        if !self.is_allocated(index) {
            return Err(Errno::EINVAL);
        }
        self.allocated[index / 64] &= !(1 << (index % 64));
        Ok(())
    }
    /// Sets the calling thread's value of `key`. EINVAL for a key out of
    /// range or not allocated; ENOMEM if the thread's value table cannot
    /// be allocated (its first set). O(1), or O(KEYS_MAX) for that first
    /// allocation.
    pub(super) fn set(&self, values: &mut Values, key: i64, value: u64) -> Result<(), Errno> {
        let index = index(key).ok_or(Errno::EINVAL)?;
        if !self.is_allocated(index) {
            return Err(Errno::EINVAL);
        }
        let slots = match &mut values.slots {
            Some(slots) => slots,
            slots @ None => {
                let mut table = Vec::new();
                table
                    .try_reserve_exact(KEYS_MAX)
                    .map_err(|_| Errno::ENOMEM)?;
                table.resize(KEYS_MAX, (0, 0));
                slots.insert(table.into_boxed_slice())
            }
        };
        let slot = &mut slots[index];
        match (slot.0 != 0, value != 0) {
            (false, true) => values.count += 1,
            (true, false) => values.count -= 1,
            _ => {}
        }
        *slot = (value, self.seqno[index]);
        Ok(())
    }
    /// The calling thread's value of `key`: 0 for a key out of range, not
    /// allocated, never set by this thread, or set under a deleted key at
    /// the same index. O(1).
    pub(super) fn get(&self, values: &Values, key: i64) -> u64 {
        let Some(index) = index(key) else {
            return 0;
        };
        match &values.slots {
            Some(slots) if self.is_allocated(index) && slots[index].1 == self.seqno[index] => {
                slots[index].0
            }
            _ => 0,
        }
    }

    /// The first destructor [`Self::exit`] would call for these values (a
    /// non-null value under a live key with a destructor), without changing
    /// anything. O(KEYS_MAX).
    pub(super) fn due(&self, values: &Values) -> Option<u64> {
        let slots = values.slots.as_ref()?;
        slots
            .iter()
            .enumerate()
            .find_map(|(index, &(value, seqno))| {
                let live = self.is_allocated(index) && seqno == self.seqno[index];
                let destructor = self.destructor[index];
                (value != 0 && live && destructor != 0).then_some(destructor)
            })
    }

    /// Whether setting `key` to `value` can make a destructor due at exit:
    /// a nonzero value under an allocated key with a destructor. O(1).
    pub(super) fn destroys(&self, key: i64, value: u64) -> bool {
        index(key).is_some_and(|i| value != 0 && self.is_allocated(i) && self.destructor[i] != 0)
    }

    /// The next destructor call of a thread's exit, as libthr's
    /// `_thread_cleanupspecific` with the call cut out, so the caller can
    /// run it as a guest callback and resume: up to
    /// [`DESTRUCTOR_ITERATIONS`] passes in key order while values remain.
    /// Each non-null value is cleared before anything else; if its key is
    /// still allocated with the same sequence number and has a destructor,
    /// `(destructor, value)` is returned and `cleanup` points past it. A
    /// value under a deleted key is cleared without a call. Values set
    /// between calls (by a destructor) count: a key after the cursor is
    /// seen in this pass, one before it in the next. `None` when done; any
    /// values still set after the last pass are dropped, as libthr frees
    /// its table. O(KEYS_MAX) per call, O(ITERATIONS x KEYS_MAX) per exit
    /// beyond the calls.
    pub(super) fn next(&self, values: &mut Values, cleanup: &mut Cleanup) -> Option<(u64, u64)> {
        let slots = values.slots.as_mut()?;
        while cleanup.pass < DESTRUCTOR_ITERATIONS && values.count > 0 {
            while cleanup.key < KEYS_MAX && values.count > 0 {
                let index = cleanup.key;
                cleanup.key += 1;
                let (value, seqno) = slots[index];
                if value == 0 {
                    continue;
                }
                slots[index].0 = 0;
                values.count -= 1;
                let live = self.is_allocated(index) && seqno == self.seqno[index];
                let destructor = self.destructor[index];
                if live && destructor != 0 {
                    return Some((destructor, value));
                }
            }
            cleanup.pass += 1;
            cleanup.key = 0;
        }
        *values = Values::default();
        None
    }
}

/// Where a thread's exit stands in [`Keys::next`]: the pass and the next
/// key index.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Cleanup {
    pass: usize,
    key: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calls(keys: &Keys, values: &mut Values) -> Vec<(u64, u64)> {
        let mut cleanup = Cleanup::default();
        std::iter::from_fn(|| keys.next(values, &mut cleanup)).collect()
    }

    #[test]
    fn keys_are_lowest_free_one_based_and_capped_at_keys_max() {
        let mut keys = Keys::new();
        for expected in 1..=KEYS_MAX as i64 {
            assert_eq!(keys.create(0), Ok(expected));
        }
        assert_eq!(keys.create(0), Err(Errno::EAGAIN));
        // Deleting frees the index; the lowest free index is reused.
        assert_eq!(keys.delete(130), Ok(()));
        assert_eq!(keys.delete(7), Ok(()));
        assert_eq!(keys.create(0), Ok(7));
        assert_eq!(keys.create(0), Ok(130));
        assert_eq!(keys.create(0), Err(Errno::EAGAIN));
        for bad in [0, -1, KEYS_MAX as i64 + 1, i64::MIN, i64::MAX] {
            assert_eq!(keys.delete(bad), Err(Errno::EINVAL), "{bad}");
        }
        assert_eq!(keys.delete(KEYS_MAX as i64), Ok(()));
        assert_eq!(keys.delete(KEYS_MAX as i64), Err(Errno::EINVAL));
    }

    #[test]
    fn values_are_per_thread_and_deleted_keys_hide_old_values() {
        let mut keys = Keys::new();
        let (mut a, mut b) = (Values::default(), Values::default());
        let key = keys.create(0).unwrap();
        assert_eq!(keys.get(&a, key), 0);
        keys.set(&mut a, key, 11).unwrap();
        keys.set(&mut b, key, 22).unwrap();
        assert_eq!((keys.get(&a, key), keys.get(&b, key)), (11, 22));
        assert_eq!(a.count, 1);
        keys.set(&mut a, key, 0).unwrap();
        assert_eq!((keys.get(&a, key), a.count), (0, 0));
        // Bad keys: set is EINVAL, get is 0.
        for bad in [0, -5, 2, KEYS_MAX as i64 + 1] {
            assert_eq!(keys.set(&mut a, bad, 1), Err(Errno::EINVAL));
            assert_eq!(keys.get(&a, bad), 0);
        }
        // Delete and recreate at the same index: b's old value is gone.
        keys.delete(key).unwrap();
        assert_eq!(keys.get(&b, key), 0);
        assert_eq!(keys.set(&mut b, key, 3), Err(Errno::EINVAL));
        assert_eq!(keys.create(0), Ok(key));
        assert_eq!(keys.get(&b, key), 0);
        keys.set(&mut b, key, 33).unwrap();
        assert_eq!(keys.get(&b, key), 33);
    }

    #[test]
    fn a_value_under_a_recreated_key_has_no_destructor_due() {
        let mut keys = Keys::new();
        let key = keys.create(0xaa).unwrap();
        let mut values = Values::default();
        keys.set(&mut values, key, 1).unwrap();
        assert_eq!(keys.due(&values), Some(0xaa));
        // The same index again, with a destructor: the old value is stale.
        keys.delete(key).unwrap();
        assert_eq!(keys.create(0xbb), Ok(key));
        assert_eq!(keys.due(&values), None);
        assert_eq!(calls(&keys, &mut values), []);
    }

    #[test]
    fn exit_calls_live_destructors_in_key_order_and_clears_everything() {
        let mut keys = Keys::new();
        let plain = keys.create(0).unwrap();
        let first = keys.create(0xd1).unwrap();
        let stale = keys.create(0xd2).unwrap();
        let unset = keys.create(0xd3).unwrap();
        let last = keys.create(0xd4).unwrap();
        let mut values = Values::default();
        for (key, value) in [(plain, 1), (first, 2), (stale, 3), (last, 5)] {
            keys.set(&mut values, key, value).unwrap();
        }
        keys.set(&mut values, unset, 0).unwrap();
        // A deleted key's value is cleared without its destructor, even
        // after the index is reused with another destructor.
        keys.delete(stale).unwrap();
        assert_eq!(keys.create(0xee), Ok(stale));
        assert_eq!(values.count, 4);
        // `due` names the first call and changes nothing.
        assert_eq!(keys.due(&values), Some(0xd1));
        assert_eq!(keys.due(&values), Some(0xd1));
        assert_eq!(values.count, 4);
        assert_eq!(calls(&keys, &mut values), [(0xd1, 2), (0xd4, 5)]);
        assert_eq!(keys.due(&values), None);
        assert_eq!(values.count, 0);
        for key in [plain, first, stale, unset, last] {
            assert_eq!(keys.get(&values, key), 0);
        }
        // A second exit has nothing left, and a thread that never set a
        // value calls nothing.
        assert!(calls(&keys, &mut values).is_empty());
        assert!(calls(&keys, &mut Values::default()).is_empty());
    }

    #[test]
    fn values_set_by_destructors_follow_libthr_passes() {
        let mut keys = Keys::new();
        let (a, b, c) = (
            keys.create(0xa).unwrap(),
            keys.create(0xb).unwrap(),
            keys.create(0xc).unwrap(),
        );
        assert!(keys.destroys(a, 1) && !keys.destroys(a, 0) && !keys.destroys(99, 1));
        let mut values = Values::default();
        keys.set(&mut values, b, 2).unwrap();
        let mut cleanup = Cleanup::default();
        // Pass 1 at b: the value is cleared before the call.
        assert_eq!(keys.next(&mut values, &mut cleanup), Some((0xb, 2)));
        assert_eq!(keys.get(&values, b), 0);
        // The destructor sets a (before the cursor) and c (after it): c is
        // seen in this pass, a only in the next.
        keys.set(&mut values, a, 10).unwrap();
        keys.set(&mut values, c, 30).unwrap();
        assert_eq!(keys.next(&mut values, &mut cleanup), Some((0xc, 30)));
        assert_eq!(keys.next(&mut values, &mut cleanup), Some((0xa, 10)));
        // A destructor that sets its own key every time runs once per pass:
        // passes 2 (above), 3 and 4, then the leftover value is dropped.
        for value in [11, 12] {
            keys.set(&mut values, a, value).unwrap();
            assert_eq!(keys.next(&mut values, &mut cleanup), Some((0xa, value)));
        }
        keys.set(&mut values, a, 13).unwrap();
        assert_eq!(keys.next(&mut values, &mut cleanup), None);
        assert_eq!((keys.get(&values, a), values.count), (0, 0));
        assert!(values.slots.is_none(), "the table is freed, as libthr does");
        assert_eq!(keys.next(&mut values, &mut cleanup), None);
        // A deleted key's value is cleared without a call, mid-exit too.
        let mut values = Values::default();
        keys.set(&mut values, a, 1).unwrap();
        keys.set(&mut values, b, 2).unwrap();
        let mut cleanup = Cleanup::default();
        assert_eq!(keys.next(&mut values, &mut cleanup), Some((0xa, 1)));
        keys.delete(b).unwrap();
        assert_eq!(keys.next(&mut values, &mut cleanup), None);
        assert_eq!(values.count, 0);
    }
}
