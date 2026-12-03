//! Thread-specific data keys (#67 slice 6), with FreeBSD libthr semantics
//! (`lib/libthr/thread/thr_spec.c`), written from that behaviour.
//!
//! One process-wide table of [`KEYS_MAX`] keys; each guest thread holds its
//! own values ([`Values`]). A key is its 1-based table index. Deleting a key
//! frees its index for reuse, and a per-key sequence number makes every
//! value set under the old key invisible to the new one. Destructors are
//! recorded per key and run, in key order and for at most
//! [`DESTRUCTOR_ITERATIONS`] passes, only through [`Keys::exit`]'s callback.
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

    /// Clears a thread's values at its exit, as libthr's
    /// `_thread_cleanupspecific`: up to [`DESTRUCTOR_ITERATIONS`] passes in
    /// key order while values remain. Each non-null value is cleared; if its
    /// key is still allocated with the same sequence number and has a
    /// destructor, `destroy(destructor, value)` is called after the clear.
    /// A value under a deleted key is cleared without a call. The first
    /// `Err` from `destroy` stops and is returned. O(ITERATIONS x KEYS_MAX)
    /// plus the calls.
    pub(super) fn exit<E>(
        &self,
        values: &mut Values,
        mut destroy: impl FnMut(u64, u64) -> Result<(), E>,
    ) -> Result<(), E> {
        let Some(slots) = values.slots.as_mut() else {
            return Ok(());
        };
        for _ in 0..DESTRUCTOR_ITERATIONS {
            if values.count == 0 {
                break;
            }
            for index in 0..KEYS_MAX {
                if values.count == 0 {
                    break;
                }
                let (value, seqno) = slots[index];
                if value == 0 {
                    continue;
                }
                slots[index].0 = 0;
                values.count -= 1;
                let live = self.is_allocated(index) && seqno == self.seqno[index];
                let destructor = self.destructor[index];
                if live && destructor != 0 {
                    destroy(destructor, value)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calls(keys: &Keys, values: &mut Values) -> Vec<(u64, u64)> {
        let mut seen = Vec::new();
        keys.exit(values, |destructor, value| {
            seen.push((destructor, value));
            Ok::<(), ()>(())
        })
        .unwrap();
        seen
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
    fn a_refused_destructor_stops_the_exit() {
        let mut keys = Keys::new();
        let a = keys.create(0xa).unwrap();
        let b = keys.create(0xb).unwrap();
        let mut values = Values::default();
        keys.set(&mut values, a, 1).unwrap();
        keys.set(&mut values, b, 2).unwrap();
        let mut seen = Vec::new();
        let result = keys.exit(&mut values, |d, v| {
            seen.push((d, v));
            Err("no callbacks")
        });
        assert_eq!(result, Err("no callbacks"));
        assert_eq!(seen, [(0xa, 1)]);
    }
}
