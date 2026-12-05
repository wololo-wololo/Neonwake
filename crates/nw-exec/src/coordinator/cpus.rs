//! Explicit logical CPUs for canonical instruction execution. No host affinity.
#[cfg(test)]
mod tests;
use super::{Error, MemoryPort, Participant};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// Available logical CPUs, numbered contiguously from zero. Every canonical
/// instruction holds one of these CPUs; imports and parked threads hold none.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CpuTopology(u8);

impl CpuTopology {
    /// Accepts 1 through 64 CPUs, otherwise returns [`Error::Limit`].
    pub fn new(count: u8) -> Result<Self, Error> {
        (1..=64)
            .contains(&count)
            .then_some(Self(count))
            .ok_or(Error::Limit)
    }
    pub fn count(self) -> u8 {
        self.0
    }
    /// All available CPUs. No per-thread affinity setter is admitted.
    pub fn mask(self) -> u64 {
        u64::MAX >> (64 - self.0)
    }
}

pub(super) struct Cpus {
    pub(super) topology: CpuTopology,
    occupied: AtomicU64,
    #[cfg(test)]
    failed_attempts: AtomicU64,
}
impl Cpus {
    pub(super) fn new(topology: CpuTopology) -> Self {
        Self {
            topology,
            occupied: AtomicU64::new(0),
            #[cfg(test)]
            failed_attempts: AtomicU64::new(0),
        }
    }
    // One bounded attempt; contention returns to the participant safepoint.
    fn acquire(self: &Arc<Self>) -> Option<CpuPermit> {
        let occupied = self.occupied.load(Ordering::Relaxed);
        let free = self.topology.mask() & !occupied;
        if free == 0 {
            return None;
        }
        let bit = 1u64 << free.trailing_zeros();
        self.occupied
            .compare_exchange(
                occupied,
                occupied | bit,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .ok()
            .map(|_| CpuPermit {
                cpus: Arc::clone(self),
                bit,
            })
    }
}

pub(crate) struct CpuPermit {
    cpus: Arc<Cpus>,
    bit: u64,
}
impl Drop for CpuPermit {
    fn drop(&mut self) {
        // Release the instruction's effects before this CPU can be reused.
        self.cpus.occupied.fetch_and(!self.bit, Ordering::Release);
    }
}

impl<P: MemoryPort> Participant<P> {
    pub(crate) fn cpu_topology(&self) -> Option<CpuTopology> {
        self.inner.cpus.as_ref().map(|cpus| cpus.topology)
    }
    /// Never held across a coordinator park: Machine owns this only while
    /// decoding/executing one instruction, whose memory operations do not park.
    pub(crate) fn instruction_cpu(&mut self) -> Result<Option<CpuPermit>, Error> {
        if self.inner.cpus.is_none() {
            return Ok(None);
        }
        loop {
            self.safepoint()?;
            if let Some(permit) = self.inner.cpus.as_ref().and_then(Cpus::acquire) {
                return Ok(Some(permit));
            }
            #[cfg(test)]
            self.inner
                .cpus
                .as_ref()
                .unwrap()
                .failed_attempts
                .fetch_add(1, Ordering::Relaxed);
            std::thread::yield_now();
        }
    }
}
