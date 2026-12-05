//! Guest threads as coordinator participants (#66 slice 6). See
//! docs/TLS_LIFECYCLE.md, "Guest threads".
//!
//! A [`GuestThread`] ties one [`ThreadPool`] slot (TLS block and guest stack)
//! to one coordinator [`Participant`] and runs its entry on the canonical
//! scalar machine or the Windows fixture runtime. The slot is written through the participant, inside its CPU
//! epoch, because a running session owns every backing. The participant
//! exits and the slot returns to the pool on every path: a clean return, an
//! error, cancellation, a failed start, a drop or a panic.
#![forbid(unsafe_code)]
mod initialized;
pub use initialized::InitializationFailure;

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};

use nw_memory::{ByteRange, GuestVa};

use crate::Error;
#[cfg(all(windows, target_arch = "x86_64"))]
use crate::Runtime;
use crate::coordinator::{
    Coordinator, MemoryPort, Participant, ParticipantId, Reply, Request, Safepoint, Sealed,
    StackFrameClaim,
};
use crate::tls::{Entry, EntryRequest, ThreadBlock, ThreadPool};

/// The end of a guest thread, delivered to its owner after the participant
/// has exited and the slot is back in the pool.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Exit {
    /// The caller's tag from [`GuestThread::start`] (for #67, the guest
    /// thread handle).
    pub tag: u64,
    /// The guest's RAX on a return to the entry's sentinel, or why the
    /// thread ended.
    pub result: Result<u64, Error>,
}

/// A canonical thread exit retaining bounded execution evidence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReportedExit {
    pub tag: u64,
    pub result: Result<crate::machine::Summary, crate::machine::Failure>,
}
impl ReportedExit {
    fn into_exit(self) -> Exit {
        Exit {
            tag: self.tag,
            result: self
                .result
                .map(|summary| summary.value)
                .map_err(|failure| failure.error),
        }
    }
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
    participant: Participant<P>,
    block: ThreadBlock,
    entry: Entry,
}

/// Non-owning resolver authority. Dropping this never releases a pool slot;
/// the GuestThread remains its sole owner. Every lookup rechecks its live token.
pub(crate) struct TlsResolver {
    pool: Arc<Mutex<ThreadPool>>,
    identity: crate::tls::ThreadIdentity,
    pub(crate) affinity: Option<crate::coordinator::CpuTopology>,
}
impl TlsResolver {
    pub(crate) fn stack(&self) -> Result<ByteRange, Error> {
        lock(&self.pool)
            .live_stack(&self.identity)
            .map_err(Error::from)
    }

    pub(crate) fn address(&self, module: u64, offset: u64) -> Result<GuestVa, Error> {
        lock(&self.pool)
            .static_address(&self.identity, module, offset)
            .map_err(Error::from)
    }
}

fn lock(pool: &Mutex<ThreadPool>) -> MutexGuard<'_, ThreadPool> {
    pool.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl<P: MemoryPort + 'static> GuestThread<P> {
    pub(crate) fn tls_resolver(
        &self,
        owner: &crate::coordinator::Notifier,
    ) -> Result<TlsResolver, Error> {
        self.participant.check_owner(owner)?;
        Ok(TlsResolver {
            identity: lock(&self.pool).identity(&self.block)?,
            affinity: self.participant.cpu_topology(),
            pool: Arc::clone(&self.pool),
        })
    }

    /// Admits a participant, takes the pool's lowest free slot, writes its
    /// complete TLS block (O(S + K) bytes, one checked write) and the entry
    /// frame (O(n + b), one checked write) through the participant, and
    /// returns the thread ready to [`run_machine`](Self::run_machine). Nothing runs yet.
    ///
    /// `request` must be an [`EntryKind::Call`](crate::tls::EntryKind::Call)
    /// entry for the Windows fixture runtime. The canonical machine also accepts
    /// the explicit Process form. Errors:
    /// [`Error::StaleCapability`] when the pool belongs to another Memory
    /// (checked before admission or writes), `UnsupportedProfile` when the port
    /// cannot prove memory identity; admission ([`Error::Busy`] while a stop is requested, `Limit` with 64
    /// participants, `Closed`/`Cancelled`), `Tls(Exhausted)` with every slot
    /// running, `Tls(..)` for an invalid request (including one rejected
    /// after the slot was taken), and the participant's write errors
    /// (`Memory(..)`). On any error the participant exits and the slot is
    /// free again.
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
        let mut slots = lock(pool);
        coordinator.bind_pool(slots.memory(), slots.tcb())?;
        let mut participant = coordinator.enter()?;
        let built = slots.start_entry_by(request, |at, bytes| participant.write(at, bytes));
        drop(slots);
        Self::finish(pool, tag, participant, built)
    }

    /// [`Self::start`] for a thread that a service creates inside a sealed
    /// epoch (#67 `ThreadCreate`): the participant is reserved
    /// ([`Coordinator::reserve`], `Limit` with every slot taken) and the
    /// TLS block and entry frame are written through one
    /// [`Coordinator::service`] call, so the creator learns the exact
    /// result in the same epoch. The participant becomes running at the
    /// next successful `resume`: hand the thread to its host thread after
    /// that and before the next quiesce, or drop it (which exits the
    /// participant and frees the slot). Same costs and errors as `start`,
    /// without admission's `Busy`. Canonical pool identity is checked before
    /// reservation or service writes, exactly as for `start`.
    pub fn start_reserved(
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        pool: &Arc<Mutex<ThreadPool>>,
        request: &EntryRequest,
        tag: u64,
    ) -> Result<Self, Error> {
        let mut slots = lock(pool);
        coordinator.bind_pool(slots.memory(), slots.tcb())?;
        let participant = coordinator.reserve(sealed)?;
        let built = coordinator.service(sealed, |access| {
            slots.start_entry_by(request, |at, bytes| access.write_block(at, bytes))
        });
        drop(slots);
        Self::finish(pool, tag, participant, built)
    }

    /// The thread, or on any error the participant exits (the slot was
    /// already returned by `start_entry_by`).
    fn finish(
        pool: &Arc<Mutex<ThreadPool>>,
        tag: u64,
        participant: Participant<P>,
        built: Result<(ThreadBlock, Entry), Error>,
    ) -> Result<Self, Error> {
        match built {
            Ok((block, entry)) => Ok(Self {
                pool: pool.clone(),
                tag,
                participant,
                block,
                entry,
            }),
            Err(error) => {
                participant.exit();
                Err(error)
            }
        }
    }

    /// Runs the entry on `runtime` as this thread's participant
    /// (TLS loads read `tp + displacement`, imports
    /// are coordinator requests, the frame copy lives on the slot's guest
    /// stack), on the calling thread. The participant has exited and the
    /// slot is free before this returns, on every path: the runtime ends a
    /// run by exiting its participant, which for a guest thread is
    /// [`Drop`]. O(1) beyond the run: one pool lock and one O(1) release.
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub fn run(self, runtime: &Runtime) -> Exit {
        let tag = self.tag;
        let entry = self.entry;
        Exit {
            tag,
            result: runtime.run_thread(&entry, Box::new(self)),
        }
    }
}

impl<P: MemoryPort> GuestThread<P> {
    /// Runs canonical scalar code on this thread's existing stack and TLS slot.
    /// Both checked and native canonical ports use the same participant; imports,
    /// callbacks and exit notifications follow the ordinary coordinator path.
    /// The instruction/transition budget is explicit. On every return, error or
    /// unwind the participant leaves before its pool slot becomes available.
    /// No pool lock is held while guest code or a service executes.
    pub fn run_machine(self, machine: &crate::machine::Machine, budget: u64) -> Exit {
        self.run_machine_reported(machine, budget).into_exit()
    }

    /// Like [`Self::run_machine`], retaining call progress on failure. Slot and
    /// participant retirement still complete before the result is returned.
    pub fn run_machine_reported(
        mut self,
        machine: &crate::machine::Machine,
        budget: u64,
    ) -> ReportedExit {
        ReportedExit {
            tag: self.tag,
            result: machine
                .run_participant_reported(&mut self.participant, self.entry, budget)
                .map(Into::into),
        }
    }

    /// The participant this thread runs as.
    pub fn id(&self) -> ParticipantId {
        self.participant.id()
    }
    pub fn tag(&self) -> u64 {
        self.tag
    }
    /// The prepared entry: PC, RSP, argument registers, thread pointer and
    /// return target.
    pub fn entry(&self) -> Entry {
        self.entry
    }
    /// The guest thread pointer (FS base).
    pub fn tp(&self) -> GuestVa {
        self.block.tp()
    }
    /// The slot's guest stack, without its guard gaps.
    pub fn stack(&self) -> ByteRange {
        self.block.stack()
    }
    /// The thread's errno word ([`ThreadBlock::errno`]), for the #67
    /// errno-location service.
    pub fn errno(&self) -> GuestVa {
        self.block.errno()
    }
}

/// The runtime holds a guest thread as its participant: every guest access,
/// poll and import goes to the thread's participant, and the runtime's exit
/// drops the thread, which exits the participant and frees the slot.
impl<P: MemoryPort + 'static> Safepoint for GuestThread<P> {
    fn native_profile(&self) -> Result<(), Error> {
        self.participant.native_profile()
    }
    fn stop_flag(&self) -> &AtomicBool {
        Safepoint::stop_flag(&self.participant)
    }
    fn safepoint(&mut self) -> Result<(), Error> {
        self.participant.safepoint()
    }
    fn call(&mut self, request: Request) -> Result<Reply, Error> {
        self.participant.call(request)
    }
    fn returned(&mut self, rax: u64) -> Result<Reply, Error> {
        self.participant.returned(rax)
    }
    fn exiting(&mut self, value: u64) -> Result<Option<Reply>, Error> {
        self.participant.exiting(value)
    }
    fn write(&mut self, address: GuestVa, bytes: &[u8]) -> Result<(), Error> {
        self.participant.write(address, bytes)
    }
    fn read(&mut self, address: GuestVa, out: &mut [u8]) -> Result<(), Error> {
        self.participant.read(address, out)
    }
    fn claim_stack_frame(&self, address: GuestVa) -> Result<StackFrameClaim, Error> {
        Safepoint::claim_stack_frame(&self.participant, address)
    }
    fn exit(self: Box<Self>) {
        drop(self);
    }
}

/// Every end of a guest thread (a run's exit, a drop without running, or an
/// unwind through either) exits its participant first, so no guest access
/// follows and the session never sees it lost, then frees its slot, so a
/// joiner woken by the exit can start a thread there. O(1).
impl<P: MemoryPort> Drop for GuestThread<P> {
    fn drop(&mut self) {
        self.participant.leave();
        // Only this start's token can release the slot; a stale block is
        // already free.
        let _ = lock(&self.pool).release(&self.block);
    }
}
