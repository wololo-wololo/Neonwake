//! Accounted allocation, not allocator overhead or RSS. Reservations outlive reads
//! and results and refund on drop. Record counts and reads are cumulative work.
use super::Error;
use std::{
    ops::Deref,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

#[derive(Clone, Copy, Debug)]
pub struct InspectionLimits {
    pub records: usize,
    pub symbols: usize,
    pub relocations: usize,
    pub strings: usize,
    pub arrays: usize,
    pub reads: usize,
    pub workspace: usize,
}
impl Default for InspectionLimits {
    fn default() -> Self {
        Self {
            records: 16_384,
            symbols: 262_144,
            relocations: 1_000_000,
            strings: 16 << 20,
            arrays: super::MAX_PROCESS_ARRAY_ENTRIES,
            reads: 256 << 20,
            workspace: 256 << 20,
        }
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct InspectionUsage {
    pub records: usize,
    pub symbols: usize,
    pub relocations: usize,
    pub strings: usize,
    pub arrays: usize,
    pub reads: usize,
    pub workspace_peak: usize,
}
pub(in crate::container) struct Budget {
    pub limits: InspectionLimits,
    pub usage: InspectionUsage,
    live: Arc<AtomicUsize>,
}
impl Budget {
    pub fn new(limits: InspectionLimits) -> Self {
        Self {
            limits,
            usage: InspectionUsage::default(),
            live: Arc::new(AtomicUsize::new(0)),
        }
    }
    pub fn reserve(&mut self, bytes: usize) -> Result<Reservation, Error> {
        let old = self
            .live
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_add(bytes).filter(|&n| n <= self.limits.workspace)
            })
            .map_err(|_| Error::Limit)?;
        self.usage.workspace_peak = self.usage.workspace_peak.max(old + bytes);
        Ok(Reservation {
            live: self.live.clone(),
            bytes,
        })
    }
    /// Admits `count` items of `T`. Callers allocate exactly that capacity and map
    /// allocation failure to their own error, keeping the reservation alive longer.
    pub fn reserve_items<T>(&mut self, count: usize) -> Result<Reservation, Error> {
        self.reserve(count.checked_mul(size_of::<T>()).ok_or(Error::Limit)?)
    }
}
pub(in crate::container) fn charge(
    used: &mut usize,
    amount: usize,
    limit: usize,
) -> Result<(), Error> {
    let total = used.checked_add(amount).ok_or(Error::Limit)?;
    if total > limit {
        return Err(Error::Limit);
    }
    *used = total;
    Ok(())
}
pub(in crate::container) struct Reservation {
    live: Arc<AtomicUsize>,
    bytes: usize,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        self.live.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}
pub(in crate::container) struct Bytes {
    pub data: Vec<u8>,
    pub reservation: Reservation,
}
impl Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.data
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reservations_refund_on_drop_and_failure_without_resetting_work() {
        let mut b = Budget::new(InspectionLimits {
            workspace: 100,
            ..Default::default()
        });
        let a = b.reserve(60).unwrap();
        assert!(b.reserve(41).is_err());
        let c = b.reserve(40).unwrap();
        assert_eq!(b.live.load(Ordering::Relaxed), 100);
        drop(a);
        assert_eq!(b.live.load(Ordering::Relaxed), 40);
        drop(c);
        assert_eq!(b.live.load(Ordering::Relaxed), 0);
        assert_eq!(b.usage.workspace_peak, 100);
        charge(&mut b.usage.reads, 5, 5).unwrap();
        assert_eq!(charge(&mut b.usage.reads, 1, 5), Err(Error::Limit));
        assert_eq!(b.usage.reads, 5);
    }
}
