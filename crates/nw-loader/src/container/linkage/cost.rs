//! Fallible allocation and comparison work. Reuse the inspector's lifetime ledger.
use super::{Error, Limits, Usage};
use crate::container::dynamic::budget::{Budget, InspectionLimits, Reservation};
use std::{
    cmp::Ordering,
    ops::{Deref, DerefMut, Range},
};

pub(super) struct Work {
    pub budget: Budget,
    pub usage: Usage,
    pub limits: Limits,
}
impl Work {
    pub fn new(limits: Limits) -> Self {
        Self {
            budget: Budget::new(InspectionLimits {
                workspace: limits.workspace,
                ..Default::default()
            }),
            usage: Usage::default(),
            limits,
        }
    }
    pub fn bytes(&mut self, n: usize) -> Result<(), Error> {
        charge(&mut self.usage.name_bytes, n, self.limits.name_bytes)
    }
    pub fn compare(&mut self, a: &[u8], b: &[u8]) -> Result<Ordering, Error> {
        self.usage.string_comparisons += 1;
        for (a, b) in a.iter().zip(b) {
            self.bytes(2)?;
            let order = (*a).cmp(b);
            if order != Ordering::Equal {
                return Ok(order);
            }
        }
        Ok(a.len().cmp(&b.len()))
    }
}
pub(super) fn charge(used: &mut usize, n: usize, limit: usize) -> Result<(), Error> {
    let total = used.checked_add(n).ok_or(Error::Limit)?;
    if total > limit {
        return Err(Error::Limit);
    }
    *used = total;
    Ok(())
}
pub(super) struct Owned<T> {
    data: Vec<T>,
    // Drop storage before releasing its reservation.
    _reservation: Reservation,
}
impl<T> Owned<T> {
    pub fn new(n: usize, w: &mut Work) -> Result<Self, Error> {
        let bytes = n.checked_mul(size_of::<T>()).ok_or(Error::Limit)?;
        let reservation = w.budget.reserve(bytes).map_err(|_| Error::Limit)?;
        let mut data = Vec::new();
        data.try_reserve_exact(n).map_err(|_| Error::Allocation)?;
        // Account requested capacities, not allocator overhead/RSS. No later growth.
        w.usage.allocations += usize::from(n != 0);
        Ok(Self {
            data,
            _reservation: reservation,
        })
    }
    pub fn push(&mut self, item: T) {
        assert!(self.data.len() < self.data.capacity());
        self.data.push(item);
    }
}
impl<T> Deref for Owned<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.data
    }
}
impl<T> DerefMut for Owned<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.data
    }
}

/// Iterative heapsort: O(n log n), no allocation, and errors stop comparisons immediately.
pub(super) fn sort<T>(
    items: &mut [T],
    mut cmp: impl FnMut(&T, &T) -> Result<Ordering, Error>,
) -> Result<(), Error> {
    fn sift<T>(
        a: &mut [T],
        mut root: usize,
        cmp: &mut impl FnMut(&T, &T) -> Result<Ordering, Error>,
    ) -> Result<(), Error> {
        while root < a.len() / 2 {
            let mut child = root * 2 + 1;
            if child + 1 < a.len() && cmp(&a[child], &a[child + 1])?.is_lt() {
                child += 1;
            }
            if !cmp(&a[root], &a[child])?.is_lt() {
                break;
            }
            a.swap(root, child);
            root = child;
        }
        Ok(())
    }
    for root in (0..items.len() / 2).rev() {
        sift(items, root, &mut cmp)?;
    }
    for end in (1..items.len()).rev() {
        items.swap(0, end);
        sift(&mut items[..end], 0, &mut cmp)?;
    }
    Ok(())
}
pub(super) fn equal_range<T>(
    a: &[T],
    mut cmp: impl FnMut(&T) -> Result<Ordering, Error>,
) -> Result<Range<usize>, Error> {
    let mut bounds = [0; 2];
    for (side, bound) in bounds.iter_mut().enumerate() {
        let (mut lo, mut hi) = (0, a.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let order = cmp(&a[mid])?;
            if order.is_lt() || (side == 1 && order.is_eq()) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        *bound = lo;
    }
    Ok(bounds[0]..bounds[1])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fallible_sort_and_prefix_ranges_match_an_independent_oracle() {
        let mut state = 7u32;
        for n in 0..200 {
            let mut values: Vec<_> = (0..n)
                .map(|_| {
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    state % 23
                })
                .collect();
            let mut expected = values.clone();
            expected.sort_unstable();
            sort(&mut values, |a, b| Ok(a.cmp(b))).unwrap();
            assert_eq!(values, expected);
            for key in 0..25 {
                let range = equal_range(&values, |a| Ok(a.cmp(&key))).unwrap();
                assert_eq!(range.len(), expected.iter().filter(|&&a| a == key).count());
                assert!(values[range].iter().all(|&a| a == key));
            }
        }
    }
    #[test]
    fn denial_stops_comparisons_and_failed_allocations_refund_without_resetting_work() {
        let mut w = Work::new(Limits {
            workspace: 64,
            name_bytes: 5,
            ..Default::default()
        });
        let storage = Owned::<u64>::new(8, &mut w).unwrap();
        assert!(Owned::<u8>::new(1, &mut w).is_err());
        assert_eq!(w.usage.allocations, 1);
        assert_eq!(w.compare(b"abc", b"abc"), Err(Error::Limit));
        assert_eq!(w.usage.name_bytes, 4);
        drop(storage);
        let storage = Owned::<u64>::new(8, &mut w).unwrap();
        assert_eq!(w.usage.name_bytes, 4);
        drop(storage);
        let mut count = 0;
        assert_eq!(
            sort(&mut [3, 2, 1], |a, b| {
                count += 1;
                if count == 2 {
                    Err(Error::Limit)
                } else {
                    Ok(a.cmp(b))
                }
            }),
            Err(Error::Limit)
        );
        assert_eq!(count, 2);
        // An impossible Vec request fails before allocation and releases admission.
        let mut wide = Work::new(Limits {
            workspace: usize::MAX,
            ..Default::default()
        });
        assert!(matches!(
            Owned::<u8>::new(usize::MAX, &mut wide),
            Err(Error::Allocation)
        ));
        assert!(wide.budget.reserve(usize::MAX).is_ok());
    }
}
