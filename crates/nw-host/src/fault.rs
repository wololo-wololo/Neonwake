//! Bounded nonblocking transport; installing/resuming a native handler is #17.
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub address: u64,
    pub thread: u64,
    pub generation: u64,
    pub access: u8,
}

#[derive(Default)]
pub struct Mailbox {
    state: AtomicU8,
    address: AtomicU64,
    thread: AtomicU64,
    generation: AtomicU64,
    access: AtomicU8,
    overflow: AtomicBool,
}

impl Mailbox {
    /// One slot by design: overflow is sticky and must invalidate recovery.
    pub fn record(&self, fault: Fault) -> bool {
        if self
            .state
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.overflow.store(true, Ordering::Release);
            return false;
        }
        self.address.store(fault.address, Ordering::Relaxed);
        self.thread.store(fault.thread, Ordering::Relaxed);
        self.generation.store(fault.generation, Ordering::Relaxed);
        self.access.store(fault.access, Ordering::Relaxed);
        self.state.store(2, Ordering::Release);
        true
    }
    pub fn take(&self) -> Option<Fault> {
        if self
            .state
            .compare_exchange(2, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        let result = Fault {
            address: self.address.load(Ordering::Relaxed),
            thread: self.thread.load(Ordering::Relaxed),
            generation: self.generation.load(Ordering::Relaxed),
            access: self.access.load(Ordering::Relaxed),
        };
        self.state.store(0, Ordering::Release);
        Some(result)
    }
    pub fn overflowed(&self) -> bool {
        self.overflow.load(Ordering::Acquire)
    }
}

#[cfg(not(target_has_atomic = "64"))]
compile_error!("fault mailbox requires lock-free 64-bit atomics");
