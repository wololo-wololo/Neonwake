//! Guest threads as coordinator participants (#66 slice 6). See
//! docs/TLS_LIFECYCLE.md, "Guest threads".
//!
//! A [`GuestThread`] ties one [`ThreadPool`] slot (TLS block and guest stack)
//! to one coordinator [`Participant`] and runs its entry on the native
//! runtime. The slot is written through the participant, inside its CPU
//! epoch, because a running session owns every backing. The participant
//! exits and the slot returns to the pool on every path: a clean return, an
//! error, cancellation, a failed start, a drop or a panic.
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex, MutexGuard};

use nw_memory::{ByteRange, GuestVa};

use crate::coordinator::{Coordinator, MemoryPort, Participant, ParticipantId};
use crate::tls::{Entry, EntryRequest, ThreadBlock, ThreadPool};
use crate::{Error, Runtime};

/// The end of a guest thread, delivered to its owner after the participant
/// has exited and the slot is back in the pool.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Exit {
    /// The caller's tag from [`GuestThread::start`] (for #67, the guest
    /// thread handle).
    pub tag: u64,
    /// The guest's RAX on a balanced return to the entry's sentinel, or why
    /// the thread ended.
    pub result: Result<u64, Error>,
}
impl Exit {
    /// The join value for the owner's wait table (#67 `Waits::exit(handle,
    /// value)`): the returned RAX. `None` when the thread failed, was
    /// cancelled or the session ended: there is no guest exit value to
    /// publish, and the failure is the owner's to act on (see the failure
    /// policy in docs/TLS_LIFECYCLE.md).
    pub fn value(&self) -> Option<u64> {
        self.result.ok()
    }
}

/// One started guest thread: an admitted participant, a pool slot whose TLS
/// block and entry frame are written, and the entry to run. `Send`, so the
/// creator can start it and hand it to the host thread that runs it.
pub struct GuestThread<P: MemoryPort> {
    pool: Arc<Mutex<ThreadPool>>,
    tag: u64,
    // Field order matters only for the drop path: the participant exits
    // before the slot is released (see `Drop`).
    participant: Option<Participant<P>>,
    block: Option<ThreadBlock>,
    entry: Option<Entry>,
}

fn lock(pool: &Mutex<ThreadPool>) -> MutexGuard<'_, ThreadPool> {
    pool.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl<P: MemoryPort + 'static> GuestThread<P> {
    /// Admits a participant, takes the pool's lowest free slot, writes its
    /// complete TLS block (O(S + K) bytes, one checked write) and the entry
    /// frame (O(n + b), one checked write) through the participant, and
    /// returns the thread ready to [`run`](Self::run). Nothing runs yet.
    ///
    /// `request` must be an [`EntryKind::Call`](crate::tls::EntryKind::Call)
    /// entry for the native runtime ([`Runtime::run_entry`]). Errors:
    /// admission ([`Error::Busy`] while a stop is requested, `Limit` with 64
    /// participants, `Closed`/`Cancelled`), `Tls(Exhausted)` with every slot
    /// running, `Tls(..)` for an invalid request, and the participant's write
    /// errors. On any error the participant exits and the slot stays free.
    ///
    /// The participant is running from here on, so the driver's next
    /// quiescence waits for this thread to reach a safepoint: start it, then
    /// run it on its own host thread before the driver quiesces. Holds the
    /// pool lock for the two writes.
    pub fn start(
        coordinator: &Coordinator<P>,
        pool: &Arc<Mutex<ThreadPool>>,
        request: &EntryRequest,
        tag: u64,
    ) -> Result<Self, Error> {
        let mut thread = Self {
            pool: pool.clone(),
            tag,
            participant: Some(coordinator.enter()?),
            block: None,
            entry: None,
        };
        // Declared after `thread`, so an early return unlocks before the
        // thread's drop takes the lock again.
        let mut pool = lock(pool);
        let participant = thread.participant.as_mut().ok_or(Error::Reentry)?;
        let block = pool.start_by(|at, bytes| participant.write(at, bytes))?;
        let block = thread.block.insert(block);
        let context =
            pool.prepare_entry_by(block, request, |at, bytes| participant.write(at, bytes))?;
        thread.entry = Some(context.entry());
        drop(pool);
        Ok(thread)
    }

    /// The participant this thread runs as.
    pub fn id(&self) -> Option<ParticipantId> {
        self.participant.as_ref().map(Participant::id)
    }
    pub fn tag(&self) -> u64 {
        self.tag
    }
    /// The prepared entry: PC, RSP, argument registers, thread pointer and
    /// return target.
    pub fn entry(&self) -> Option<Entry> {
        self.entry
    }
    /// The guest thread pointer (FS base).
    pub fn tp(&self) -> Option<GuestVa> {
        self.block.as_ref().map(ThreadBlock::tp)
    }
    /// The slot's guest stack, without its guard gaps.
    pub fn stack(&self) -> Option<ByteRange> {
        self.block.as_ref().map(ThreadBlock::stack)
    }

    /// Runs the entry on `runtime` as this thread's participant
    /// ([`Runtime::run_entry`]: TLS loads read `tp + displacement`, imports
    /// are coordinator requests, the frame copy lives on the slot's guest
    /// stack), then releases the slot. The participant has exited and the
    /// slot is free before this returns, on every path. O(1) beyond the
    /// run: one pool lock and one O(1) [`ThreadPool::exit`].
    pub fn run(mut self, runtime: &Runtime) -> Exit {
        let result = match (self.participant.take(), self.entry) {
            (Some(participant), Some(entry)) => runtime.run_entry(&entry, participant),
            _ => Err(Error::OutOfOrder),
        };
        let released = self.release();
        Exit {
            tag: self.tag,
            result: result.and_then(|rax| released.map(|()| rax)),
        }
    }
}

impl<P: MemoryPort> GuestThread<P> {
    /// Exits the participant if this thread still holds it (no guest access
    /// after this), then returns the slot. O(1).
    fn release(&mut self) -> Result<(), Error> {
        if let Some(participant) = self.participant.take() {
            participant.exit();
        }
        match self.block.take() {
            Some(block) => lock(&self.pool).exit(block).map_err(Error::from),
            None => Ok(()),
        }
    }
}

/// A thread dropped without [`GuestThread::run`] (or unwinding through it)
/// still exits its participant, so the session does not lose it, and frees
/// its slot.
impl<P: MemoryPort> Drop for GuestThread<P> {
    fn drop(&mut self) {
        let _ = self.release();
    }
}
