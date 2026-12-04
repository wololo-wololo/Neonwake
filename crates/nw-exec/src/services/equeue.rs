//! Event queues and display flip events (#132).
//!
//! A queue is an object of the driver's wait table (`Kind::Queue`): at most
//! one event is pending, a wait consumes it, and waiters wake in FIFO order,
//! like an auto-reset event that no event service can reach. The only event
//! source is a display's flip: `DisplayAddFlipEvent` registers a queue for one
//! display, and every flip that display accepts triggers each queue registered
//! for it. No event record is written; a wait reports only its event count.
//! See docs/STARTUP_SERVICES.md, "Sleep and event queues".
use super::dispatch::Service;
use super::errno::Errno;
use super::marshal::checked;
use super::waits::{Handle, Waits};
use crate::Error;
use crate::coordinator::{MemoryPort, ServiceAccess};
use nw_memory::GuestVa;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;

/// Which queue hears which display's flips. A queue hears one display at
/// most, so a pending event always names one source.
#[derive(Default)]
pub(super) struct Flips {
    by_display: BTreeSet<(u32, Handle)>,
    by_queue: BTreeMap<Handle, u32>,
}

impl Flips {
    /// Registers `queue` for `display`'s flips. Registering it again for the
    /// same display changes nothing; `false` (nothing registered) when it
    /// already hears another display. O(log Q) for Q registered queues.
    pub(super) fn add(&mut self, queue: Handle, display: u32) -> bool {
        match self.by_queue.get(&queue) {
            Some(&heard) => heard == display,
            None => {
                self.by_queue.insert(queue, display);
                self.by_display.insert((display, queue));
                true
            }
        }
    }

    /// Forgets a deleted queue. O(log Q).
    pub(super) fn remove_queue(&mut self, queue: Handle) {
        if let Some(display) = self.by_queue.remove(&queue) {
            self.by_display.remove(&(display, queue));
        }
    }

    /// Forgets a closed display: each queue that heard it stops hearing it
    /// and loses the event it left pending, so a later display with the same
    /// handle never reaches it. O(k (log Q + log N)) for its k queues.
    pub(super) fn remove_display<T>(
        &mut self,
        display: u32,
        waits: &mut Waits<T>,
    ) -> Result<(), Error> {
        while let Some(&(_, queue)) = self.by_display.range(of(display)).next() {
            self.by_display.remove(&(display, queue));
            self.by_queue.remove(&queue);
            // A registered queue is live: deletion unregisters it first.
            waits.reset(queue).map_err(|_| Error::Host)?;
        }
        Ok(())
    }

    /// Triggers every queue registered for `display` once, for one accepted
    /// flip. O(k (log Q + log N + log W)) for its k queues.
    pub(super) fn flipped<T>(&self, display: u32, waits: &mut Waits<T>) -> Result<(), Error> {
        self.flipped_many(display, 1, waits)
    }

    /// Reconciles flips accepted while all guests were parked. Each waiting
    /// thread consumes one signal; after the first signal with no waiter,
    /// every remaining flip coalesces into that pending event. At most W+k
    /// signal calls for W pending waiters across this display's k queues,
    /// regardless of the flip count; no per-flip storage is allocated.
    pub(super) fn flipped_many<T>(
        &self,
        display: u32,
        count: u64,
        waits: &mut Waits<T>,
    ) -> Result<(), Error> {
        for &(_, queue) in self.by_display.range(of(display)) {
            for _ in 0..count {
                if waits.signal(queue).map_err(|_| Error::Host)? == 0 {
                    break;
                }
            }
        }
        Ok(())
    }
}

fn of(display: u32) -> RangeInclusive<(u32, Handle)> {
    (display, Handle::MIN)..=(display, Handle::MAX)
}

/// Low bits of a wait cookie that hold its service's index in
/// `Service::ALL`; the cookies of other waits are that index alone.
const SERVICE_BITS: u32 = 8;
const _: () = assert!(Service::ALL.len() <= 1 << SERVICE_BITS);

/// The completion cookie of a queue wait: its service index, with the count
/// destination above it, revalidated and written at completion. `Host` for
/// an address of more than 56 bits, which no guest address reaches.
pub(super) fn cookie(service: Service, count: GuestVa) -> Result<u64, Error> {
    if count.0 >> (u64::BITS - SERVICE_BITS) != 0 {
        return Err(Error::Host);
    }
    Ok(count.0 << SERVICE_BITS | service as u64)
}

/// The service a wait cookie names, if any. O(1).
pub(super) fn service(cookie: u64) -> Option<Service> {
    Service::ALL
        .get((cookie & ((1 << SERVICE_BITS) - 1)) as usize)
        .copied()
}

/// The count destination of a queue wait's cookie. O(1).
pub(super) fn count(cookie: u64) -> GuestVa {
    GuestVa(cookie >> SERVICE_BITS)
}

/// Writes a finished queue wait's event count, a 32-bit 1 with success and
/// 0 with any error, at `at` after a fresh check, and returns `answer`. A
/// destination no longer writable is EFAULT with nothing written; a
/// consumed event stays consumed (completion never rolls back).
pub(super) fn delivered<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    at: GuestVa,
    answer: Result<u64, Errno>,
) -> Result<Result<u64, Errno>, Error> {
    if checked(access.check(at, 4, true))?.is_err() {
        return Ok(Err(Errno::EFAULT));
    }
    access.write(at, &u32::from(answer.is_ok()).to_le_bytes())?;
    Ok(answer)
}

#[cfg(test)]
#[path = "equeue_tests.rs"]
mod tests;
