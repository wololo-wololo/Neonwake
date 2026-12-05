//! Bounded CPU execution coordinator and the proposed #64 memory-port contract
//! (#63). It owns the guest participant roster, safepoint acknowledgments,
//! import (service) phase transfers and the order of every ownership change.
//! It never creates native pointers: memory access goes through a
//! [`MemoryPort`]. See docs/EXECUTION_COORDINATOR.md.
//!
//! [`ModelPort`] records coordinator behavior. [`CheckedCanonicalPort`] uses
//! canonical CPU epochs across all alias windows. Both support checked access;
//! neither grants native pointers or proves GPU completion.
#![forbid(unsafe_code)]

use crate::{Error, tls::TcbGuard};
mod canonical;
mod cpus;
pub use cpus::CpuTopology;
#[cfg(feature = "gpu")]
pub mod gpu;
mod transitions;
pub use crate::stack_frame::StackFrameClaim;
pub use canonical::CheckedCanonicalPort;
use nw_memory::{BackingId, ByteRange, CpuLease, GuestVa, MappingInfo, MappingSnapshot, Memory};
use nw_memory::{Error as MemoryError, Protection};
use std::{
    cell::Cell,
    collections::BTreeMap,
    marker::PhantomData,
    sync::{
        Arc, LockResult, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, Thread},
    time::{Duration, Instant},
};

/// Guest threads admitted at once, including helpers. One roster bit each.
pub const MAX_PARTICIPANTS: usize = 64;
/// Mappings the model port freezes; checked before the snapshot is built.
pub const MAX_MAPPINGS: usize = 1024;
/// Phase operations the model port records before setting `log_overflow`.
pub const MAX_LOG: usize = 1024;
/// Guest callbacks one participant may have in progress at once: a
/// [`Reply::Callback`] whose result is not posted yet, nested through the
/// callbacks' own imports. One more is [`Error::CallbackDepth`] at
/// `respond`/`complete`. See docs/EXECUTION_COORDINATOR.md, guest callbacks.
pub const MAX_CALLBACK_DEPTH: u8 = 8;

/// How guest addresses reach memory. Requested explicitly; never inferred.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddressMode {
    /// Guest data operands use exact identity placement (#64 native views).
    ExactNative,
    /// Every admitted access is resolved and checked against canonical mappings.
    CheckedTranslated,
}

/// What a port's results prove. Model results never count as native evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PortKind {
    Model,
    /// Canonical epoch ownership and checked copies; no native pointer evidence.
    CheckedCanonical,
    /// Actual fixed-address canonical aliases, with checked pointer operations.
    NativeCanonical,
}

/// Proof that every participant of `epoch` is parked. Only the coordinator
/// constructs it; a port receives it by reference when sealing.
#[derive(Debug)]
pub struct QuiescedEpoch {
    epoch: u64,
    roster: u64,
}
impl QuiescedEpoch {
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    /// One bit per parked participant slot.
    pub fn roster(&self) -> u64 {
        self.roster
    }
}

/// The ownership provider the coordinator consumes. #64 supplies the real one.
///
/// Identities are opaque counters issued by the port, never addresses. Every
/// method rejects a call in the wrong phase with [`Error::OutOfOrder`], a
/// mismatched identity with [`Error::StaleCapability`] and any call after close
/// with [`Error::Closed`]. Admission errors leave the phase unchanged. An
/// irreversible copy/seal failure may close a checked provider and its Memory;
/// native providers must instead retain any ownership whose quiescence is unproved.
pub trait MemoryPort: Send {
    #[cfg(all(windows, target_arch = "x86_64"))]
    fn run_native_block(
        &mut self,
        _epoch: u64,
        _process: &mut nw_host::worker::native::BlockProcess,
        _block: &nw_host::native::block::Block,
        _registers: nw_host::worker::native::Registers,
        _timeout: Duration,
    ) -> Result<nw_host::worker::native::Registers, Error> {
        Err(Error::UnsupportedProfile)
    }
    fn kind(&self) -> PortKind;
    /// Proves that writes through this port target the pool's canonical Memory.
    /// Ports without this capability reject thread-pool starts before writing.
    fn check_memory(&self, _memory: &Memory) -> Result<(), Error> {
        Err(Error::UnsupportedProfile)
    }
    /// Freezes mappings and permissions; returns the frozen space identity.
    fn prepare_address_space(&mut self, mode: AddressMode) -> Result<u64, Error>;
    /// Reserves CPU ownership of every accessible backing without waiting, or
    /// none of it. Returns a fresh epoch identity.
    fn begin_cpu_epoch(&mut self, space: u64) -> Result<u64, Error>;
    /// Guest access during a CPU epoch, or service access while lent.
    fn read(&mut self, epoch: u64, address: GuestVa, out: &mut [u8]) -> Result<(), Error>;
    fn write(&mut self, epoch: u64, address: GuestVa, bytes: &[u8]) -> Result<(), Error>;
    /// Validates an access like `read`/`write` would, in the same phases,
    /// without copying, so a service can check every output before writing
    /// any. It proves mapping, range and permission; contention (Busy) is
    /// only seen by the copy.
    fn check(&self, epoch: u64, address: GuestVa, len: usize, write: bool) -> Result<(), Error>;
    /// Compares canonical backing intervals in the current frozen address
    /// space. Ports without translation identity refuse, never compare VAs.
    fn ranges_overlap(&self, _epoch: u64, _a: ByteRange, _b: ByteRange) -> Result<bool, Error> {
        Err(Error::UnsupportedProfile)
    }
    /// Whether distinct guest bytes in one range alias in the current frozen
    /// address space. Ports without canonical identity refuse.
    fn range_has_aliases(&self, _epoch: u64, _range: ByteRange) -> Result<bool, Error> {
        Err(Error::UnsupportedProfile)
    }
    /// Direction for a chunked copy, based on the frozen canonical ranges.
    /// Refuses when a safe direction cannot be established.
    fn copy_backwards(&self, _epoch: u64, _src: ByteRange, _dst: ByteRange) -> Result<bool, Error> {
        Err(Error::UnsupportedProfile)
    }
    /// One indivisible scalar transaction. The coordinator holds its mutex for
    /// the complete operation; unsupported ports reject before touching bytes.
    fn atomic(
        &mut self,
        _epoch: u64,
        _address: GuestVa,
        _width: usize,
        _op: AtomicOp,
    ) -> Result<u64, Error> {
        Err(Error::UnsupportedProfile)
    }
    /// One indivisible 128-bit compare/exchange under the coordinator mutex.
    /// Both outcomes require writable, 16-byte aligned memory.
    fn compare_exchange128(
        &mut self,
        _epoch: u64,
        _address: GuestVa,
        _expected: u128,
        _replacement: u128,
    ) -> Result<u128, Error> {
        Err(Error::UnsupportedProfile)
    }
    /// Claims the 16 canonical bytes of a native import frame after checking
    /// writable access in an active epoch. Ports without this capability reject
    /// native participant runs before writing or entering guest code.
    fn claim_stack_frame(&self, _epoch: u64, _address: GuestVa) -> Result<StackFrameClaim, Error> {
        Err(Error::UnsupportedProfile)
    }
    /// Ends CPU ownership. Returns the sorted version of every backing the
    /// epoch could write. Native failure retains unproved ownership; a checked
    /// provider with no escaping pointers may close Memory before releasing it.
    fn seal_cpu_epoch(&mut self, quiesced: &QuiescedEpoch) -> Result<Vec<(BackingId, u64)>, Error>;
    /// Lends checked copy-only access to a service of a sealed epoch.
    fn lend_service_access(&mut self, epoch: u64) -> Result<(), Error>;
    fn release_service_access(&mut self, epoch: u64) -> Result<(), Error>;
    /// Reacquires fresh ownership for a sealed epoch; returns a new epoch.
    /// [`Error::Busy`] leaves the epoch sealed for a later attempt.
    fn resume_cpu_epoch(&mut self, epoch: u64) -> Result<u64, Error>;
    /// Releases the frozen space of a sealed epoch.
    fn close(&mut self, epoch: u64) -> Result<(), Error>;
    /// Whether [`Coordinator::edit_service`] may edit topology while parked,
    /// blocked or reserved participants stay live (#131). Only a checked
    /// translated port, which lends no pointer and retains no native view
    /// across a seal, may answer `true`.
    fn service_edits(&self) -> bool {
        false
    }
    /// Begins a service topology edit of the sealed, unlent `epoch`: releases
    /// the frozen table and returns the canonical Memory. Ports without the
    /// capability refuse before changing anything.
    fn begin_service_edit(&mut self, _epoch: u64) -> Result<Memory, Error> {
        Err(Error::UnsupportedProfile)
    }
    /// Freezes the edited space; returns the fresh epoch identity.
    fn end_service_edit(&mut self) -> Result<u64, Error> {
        Err(Error::UnsupportedProfile)
    }
    /// Closes the memory session after a failed or abandoned service edit.
    fn fail_service_edit(&mut self) {}
}

/// The callee of an import call: an opaque index the linker assigns when it
/// binds imports to providers. The coordinator never interprets it.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ImportId(pub u32);

#[derive(Clone, Copy, Debug)]
pub enum AtomicOp {
    Exchange(u64),
    Add(u64),
    CompareExchange { expected: u64, replacement: u64 },
}

/// A guest import call: its callee, the six integer argument registers and
/// the guest RSP at import entry: `[rsp]` is the return address and the
/// seventh argument is at `[rsp + 8]` (the next at `[rsp + 16]`, and so on).
/// Stack arguments are read through checked service access.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Request {
    pub import: ImportId,
    pub args: [u64; 6],
    pub rsp: GuestVa,
}

/// The answer to a participant's [`Call`]: for an import, the RAX and RDX
/// the guest sees on return. Guest error codes are ordinary return values chosen by
/// the service; no host [`Error`] ever reaches the guest. A host failure
/// ends the session with [`Coordinator::abort`]. A blocking answer is
/// [`Coordinator::block`], which hands the driver a [`WaitToken`]. A thread
/// that a service creates is admitted with [`Coordinator::reserve`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reply {
    /// The pending import returns RAX:RDX to the guest.
    Return { rax: u64, rdx: u64 },
    /// Ends the calling guest thread with `value` as its exit value (a
    /// thread-exit service, #67): no guest instruction of the caller runs
    /// after the import returns, and its run ends with `Ok(value)` as if
    /// the entry had returned it. The participant still exits as usual.
    /// Inside a callback it ends every guest frame of the thread.
    Exit { value: u64 },
    /// A continuation: the participant calls the guest function at `entry`
    /// with `args` (SysV, the six integer registers) on its own thread and
    /// stack, in a CPU epoch, then posts its RAX as [`Call::Returned`],
    /// whose answer continues the sequence: `Return` gives the pending
    /// import its result, another `Callback` runs the next function, and
    /// `Exit` ends the thread. Imports inside the callback are ordinary
    /// calls. At most [`MAX_CALLBACK_DEPTH`] callbacks of one participant
    /// are in progress at once.
    Callback { entry: GuestVa, args: [u64; 6] },
}

/// What a parked participant asks the driver: an import call, or the next
/// step of a callback sequence. Every call is answered exactly once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Call {
    /// A guest import call.
    Import(Request),
    /// The callback that the last answer to this participant asked for
    /// returned `rax` (RDX is not kept). The sequence continues with the
    /// answer to this call.
    Returned { rax: u64 },
    /// The guest thread's entry returned `value`, and its end was asked
    /// for with [`Coordinator::call_at_exit`]: the participant has not
    /// exited and can still run callbacks (#67 key destructors). Answer
    /// with `Callback` or `Exit`; `Return` has no import to return to and
    /// is [`Error::OutOfOrder`], here and for the `Returned` calls of the
    /// sequence it starts.
    Exiting { value: u64 },
}
impl Call {
    /// The import request, if this is an import call.
    pub fn import(&self) -> Option<Request> {
        match self {
            Self::Import(request) => Some(*request),
            _ => None,
        }
    }
}

/// The part of a session a [`WaitToken`] can end, without its port type.
trait Session: Send + Sync {
    /// Ends a live, uncancelled session with [`Error::ParticipantLost`].
    fn lose(&self);
}
impl<P: Send> Session for Inner<P> {
    fn lose(&self) {
        let mut state = self.lock();
        if state.live().is_ok() {
            self.fail(&mut state, Error::ParticipantLost);
        }
    }
}

/// The driver's capability to finish one blocked import wait, issued by
/// [`Coordinator::block`]. Move-only and unique, so a wait completes once.
/// Only a successful completion consumes it, and every other way a wait ends
/// (cancellation, close, failure) ends the session, so a token is never
/// stale within its own coordinator:
///
/// ```compile_fail,E0382
/// use nw_exec::coordinator::{Coordinator, ModelPort, Reply, Sealed, WaitToken};
/// fn twice(c: &Coordinator<ModelPort>, sealed: &mut Sealed, token: WaitToken) {
///     let _ = c.complete(sealed, token, Reply::Return { rax: 1, rdx: 0 });
///     let _ = c.complete(sealed, token, Reply::Return { rax: 2, rdx: 0 });
/// }
/// ```
///
/// Dropping a token that was not completed leaves its participant unable to
/// ever resume, an unproved stop: it ends a live session with
/// [`Error::ParticipantLost`], which wakes the blocked participant with
/// [`Error::Closed`]. After cancellation, close or failure it does nothing.
#[must_use = "dropping an uncompleted wait token ends the session"]
pub struct WaitToken {
    coordinator: u64,
    participant: ParticipantId,
    /// Disarmed (`None`) by a successful `complete`.
    session: Option<Weak<dyn Session>>,
}
impl WaitToken {
    pub fn participant(&self) -> ParticipantId {
        self.participant
    }
    pub(crate) fn belongs_to<P: MemoryPort>(&self, coordinator: &Coordinator<P>) -> bool {
        self.coordinator == coordinator.inner.id
    }
}
impl std::fmt::Debug for WaitToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaitToken")
            .field("coordinator", &self.coordinator)
            .field("participant", &self.participant)
            .finish_non_exhaustive()
    }
}
impl Drop for WaitToken {
    fn drop(&mut self) {
        if let Some(session) = self.session.take().and_then(|s| s.upgrade()) {
            session.lose();
        }
    }
}

/// How the driver answered a parked request in the current sealed epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Answer {
    Reply(Reply),
    /// Leave the roster blocked until `complete`.
    Block,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ParticipantId(usize);
impl ParticipantId {
    /// The participant's slot: its bit in a quiesced roster.
    pub fn index(self) -> usize {
        self.0
    }
    /// A slot id for pure tests that need no session.
    #[cfg(test)]
    pub(crate) fn for_test(index: usize) -> Self {
        Self(index)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Cpu,
    Quiescing,
    Quiesced,
    Sealed,
    Service,
    Editing,
    #[cfg(feature = "gpu")]
    Gpu,
    Failed(Error),
    Closed,
}

#[derive(Clone, Copy, Debug)]
enum Slot {
    Free,
    Running,
    Parked {
        call: Option<Call>,
    },
    /// Admitted by `resume`; the participant has not woken yet.
    Readmitted {
        reply: Option<Reply>,
    },
    /// Answered with `block`: outside the roster, never counted for
    /// quiescence and without memory access. `complete` sets `reply`; the
    /// next `resume` readmits it.
    Blocked {
        reply: Option<Reply>,
    },
    /// Dropped without `exit`: its stop is unproved.
    Lost,
    /// Taken by [`Coordinator::reserve`] in a sealed epoch: not running, no
    /// memory access and not waited for by quiescence until the next
    /// `resume` makes it running.
    Reserved,
}

struct State<P> {
    port: P,
    epoch: u64,
    phase: Phase,
    slots: [Slot; MAX_PARTICIPANTS],
    /// Slots that are Running or Readmitted: admitted and not acknowledged.
    running: usize,
    lost: bool,
    cancelled: bool,
    /// Set by [`Notifier::notify`]; taken by `wait_for_request`.
    notified: bool,
    /// Callbacks in progress per slot: `Reply::Callback` answers whose
    /// `Call::Returned` is not posted yet.
    depth: [u8; MAX_PARTICIPANTS],
    /// One bit per slot whose end posts `Call::Exiting` (`call_at_exit`).
    exit_calls: u64,
    /// One bit per slot that posted `Call::Exiting`: at depth 0 its
    /// pending call is exit-level, which `Return` cannot answer.
    exiting: u64,
    /// Threads asleep in [`Inner::wait`], registered under the lock: at
    /// most one per slot queue (its participant is not `Sync`).
    sleeping: [Option<Thread>; MAX_PARTICIPANTS],
    /// Normally the one driver thread; `Coordinator` is `Sync`, so any
    /// number. Starts with room for one, so a single driver never allocates.
    sleeping_driver: Vec<Thread>,
    /// The bound thread pool's unproven TCB/DTV words, which service copies
    /// refuse ([`Coordinator::bind_pool`]). `NONE` until a pool is bound.
    tcb: TcbGuard,
}
impl<P> State<P> {
    /// Checks an answer for `slot` and records the callback it starts.
    /// O(1).
    fn admit(&mut self, slot: usize, reply: Reply) -> Result<(), Error> {
        match reply {
            Reply::Callback { .. } if self.depth[slot] >= MAX_CALLBACK_DEPTH => {
                Err(Error::CallbackDepth)
            }
            Reply::Callback { .. } => {
                self.depth[slot] += 1;
                Ok(())
            }
            Reply::Return { .. } if self.exiting & 1 << slot != 0 && self.depth[slot] == 0 => {
                Err(Error::OutOfOrder)
            }
            _ => Ok(()),
        }
    }
    /// Terminal and cancellation checks shared by every operation.
    fn live(&self) -> Result<(), Error> {
        match self.phase {
            Phase::Failed(_) | Phase::Closed => Err(Error::Closed),
            _ if self.cancelled => Err(Error::Cancelled),
            _ => Ok(()),
        }
    }
}

/// A wait queue of the session: the driver's (`quiesce`,
/// `wait_for_request`) or one participant slot's (readmission).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Queue {
    Driver,
    Slot(usize),
}

/// The generation of one queue: bumped under the session lock by every
/// wake of that queue. Waiters spin on it, then park until it moves.
/// Aligned to a cache line, so a waiter spinning on its own generation is
/// not disturbed by a wake of its neighbour.
#[repr(align(64))]
struct Generation {
    value: AtomicU64,
    /// Returns from [`Inner::wait`] on this queue, for wake-count tests.
    #[cfg(test)]
    woken: AtomicU64,
}
impl Generation {
    fn new() -> Self {
        Self {
            value: AtomicU64::new(0),
            #[cfg(test)]
            woken: AtomicU64::new(0),
        }
    }
}

struct Inner<P> {
    id: u64,
    /// Set while a stop is requested; read without the lock by safepoint polls.
    stop: AtomicBool,
    cpus: Option<Arc<cpus::Cpus>>,
    state: Mutex<State<P>>,
    driver: Generation,
    slots: [Generation; MAX_PARTICIPANTS],
}
/// Polls of a queue's generation a waiter makes before it parks. Bounded,
/// so a wait costs at most a few microseconds of CPU before sleeping (see
/// docs/EXECUTION_COORDINATOR.md).
const SPIN: u32 = 256;
/// Wake protocol (docs/EXECUTION_COORDINATOR.md, "Targeted wakeups"). A
/// waiter checks its condition and reads its queue's generation under the
/// session lock, then waits for the generation to move ([`Inner::wait`]);
/// before it sleeps it registers its thread under the lock, with the
/// generation still unmoved. A waker publishes every state change a waiter
/// checks under the session lock and then, still under it, bumps the
/// generation of exactly the queues whose waiters check that change and
/// takes their registered threads; it unparks them under the lock or after
/// it. An unpark that precedes the waiter's `park` is kept as the thread's
/// park token, so no wakeup is lost.
///
/// | Change | Checked by | Queue woken |
/// | --- | --- | --- |
/// | park with any [`Call`] (slot Parked, `running` - 1, stop set) | `quiesce`, `wait_for_request` | driver |
/// | participant exit or loss (`running`, `lost`) | `quiesce` | driver |
/// | `quiesce` sets stop | `wait_for_request` | driver |
/// | [`Notifier`] sets `notified` | `wait_for_request` | driver |
/// | `resume` readmits a slot (any reply, `Callback` included) | that participant | that slot |
/// | failure, close, cancellation, poison (`live()` fails) | everyone | all |
///
/// Changes nobody waits on wake nobody: `resume` blocking a parked
/// participant, admitting a reserved one or clearing stop; `complete`;
/// `respond`, `block` and `call_at_exit` (sealed-epoch bookkeeping,
/// callback depth and exit-call bits included).
impl<P> Inner<P> {
    fn generation(&self, queue: Queue) -> &Generation {
        match queue {
            Queue::Driver => &self.driver,
            Queue::Slot(slot) => &self.slots[slot],
        }
    }
    /// Bumps `queue`'s generation and unparks its sleepers. Call it with
    /// the lock held, after publishing the change its waiters check.
    fn wake(&self, state: &mut State<P>, queue: Queue) {
        self.generation(queue).value.fetch_add(1, Ordering::Release);
        match queue {
            Queue::Driver => state.sleeping_driver.drain(..).for_each(|t| t.unpark()),
            Queue::Slot(slot) => {
                if let Some(thread) = state.sleeping[slot].take() {
                    thread.unpark();
                }
            }
        }
    }
    /// Terminal changes: every waiter must re-check `live()`. O(P).
    fn wake_all(&self, state: &mut State<P>) {
        self.wake(state, Queue::Driver);
        for slot in 0..MAX_PARTICIPANTS {
            self.wake(state, Queue::Slot(slot));
        }
    }
    /// A panic under the lock (a port bug) poisons it. The next locker ends
    /// the session and wakes every waiter, so no parked participant hangs.
    fn lock(&self) -> MutexGuard<'_, State<P>> {
        let state = self.state.lock();
        self.recover(state)
    }
    /// Waits on `queue` for a wake until `deadline`, or without one if it
    /// is `None`. It may return early (at the deadline); every caller
    /// re-checks the state under the returned guard. The caller holds the
    /// lock from its check to this call, so the generation read here
    /// predates any change the check missed. It releases the lock and spins
    /// up to `SPIN` polls of the generation, then re-locks: if the
    /// generation moved it returns; otherwise it registers its thread under
    /// that lock (so the next wake, which needs the lock, unparks it), and
    /// parks until the generation moves. An unpark that comes before the
    /// `park` is kept as the thread's token; a stray one only makes it look
    /// again.
    fn wait<'a>(
        &'a self,
        mut state: MutexGuard<'a, State<P>>,
        queue: Queue,
        deadline: Option<Instant>,
    ) -> MutexGuard<'a, State<P>> {
        let generation = self.generation(queue);
        let seen = generation.value.load(Ordering::Acquire);
        let moved = || generation.value.load(Ordering::Acquire) != seen;
        drop(state);
        for _ in 0..SPIN {
            if moved() {
                break;
            }
            std::hint::spin_loop();
        }
        state = self.lock();
        if moved() {
            #[cfg(test)]
            generation.woken.fetch_add(1, Ordering::Relaxed);
            return state;
        }
        // Still unchanged under the lock: register to be unparked by the
        // next wake, which needs this lock.
        let me = thread::current();
        match queue {
            Queue::Driver => state.sleeping_driver.push(me),
            Queue::Slot(slot) => state.sleeping[slot] = Some(me),
        }
        drop(state);
        while !moved() {
            match deadline {
                None => thread::park(),
                Some(deadline) => match deadline.checked_duration_since(Instant::now()) {
                    Some(left) if !left.is_zero() => thread::park_timeout(left),
                    _ => break,
                },
            }
        }
        let mut state = self.lock();
        // Unregister if no wake took the registration (the deadline passed).
        match queue {
            Queue::Driver => {
                let me = thread::current().id();
                if let Some(at) = state.sleeping_driver.iter().position(|t| t.id() == me) {
                    state.sleeping_driver.swap_remove(at);
                }
            }
            Queue::Slot(slot) => state.sleeping[slot] = None,
        }
        #[cfg(test)]
        generation.woken.fetch_add(1, Ordering::Relaxed);
        state
    }
    fn recover<'a>(&self, state: LockResult<MutexGuard<'a, State<P>>>) -> MutexGuard<'a, State<P>> {
        state.unwrap_or_else(|poison| {
            let mut state = poison.into_inner();
            self.fail(&mut state, Error::Host);
            state
        })
    }
    fn fail(&self, state: &mut State<P>, error: Error) -> Error {
        if !matches!(state.phase, Phase::Failed(_) | Phase::Closed) {
            state.phase = Phase::Failed(error);
        }
        self.stop.store(true, Ordering::Release);
        self.wake_all(state);
        error
    }
    fn check(&self, state: &State<P>, coordinator: u64, epoch: u64) -> Result<(), Error> {
        if matches!(state.phase, Phase::Failed(_) | Phase::Closed) {
            return Err(Error::Closed);
        }
        if coordinator != self.id || epoch != state.epoch {
            return Err(Error::StaleCapability);
        }
        Ok(())
    }
}

/// The driver-wake side of a coordinator, without its port type.
trait Notify: Send + Sync {
    fn notify(&self);
}
impl<P: Send> Notify for Inner<P> {
    fn notify(&self) {
        let mut state = self.lock();
        state.notified = true;
        self.wake(&mut state, Queue::Driver);
    }
}

/// Wakes the driver's [`Coordinator::wait_for_request`] from another host
/// thread (for example a host reader that finished work a sealed epoch must
/// pick up). It does not keep the session alive: once the coordinator is
/// dropped, `notify` does nothing. O(1) plus one lock.
#[derive(Clone)]
pub struct Notifier {
    inner: Weak<dyn Notify>,
    coordinator: u64,
}
impl Notifier {
    pub fn notify(&self) {
        if let Some(inner) = self.inner.upgrade() {
            inner.notify();
        }
    }
}

/// Why [`Coordinator::wait_for_request`] returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wakeup {
    /// A participant requested a stop: seal an epoch.
    Request,
    /// A [`Notifier`] was used since the last wait: look for driver work.
    Notified,
    Timeout,
}
impl Wakeup {
    pub fn is_request(self) -> bool {
        self == Self::Request
    }
}

static NEXT_COORDINATOR: AtomicU64 = AtomicU64::new(1);

/// Drives one guest process through CPU, quiescing, sealed and service phases.
/// One driver thread calls its phase methods; participants run on their own.
pub struct Coordinator<P: MemoryPort> {
    inner: Arc<Inner<P>>,
}

/// Every participant of an epoch is parked; carries their pending imports.
#[must_use = "a quiesced epoch must be sealed"]
pub struct Quiesced {
    coordinator: u64,
    epoch: QuiescedEpoch,
    calls: Vec<(ParticipantId, Call)>,
}
impl Quiesced {
    /// The import calls of [`Self::calls`].
    pub fn requests(&self) -> impl Iterator<Item = (ParticipantId, Request)> + '_ {
        self.calls
            .iter()
            .filter_map(|&(id, call)| Some((id, call.import()?)))
    }
    /// Every parked participant's pending call, by slot.
    pub fn calls(&self) -> &[(ParticipantId, Call)] {
        &self.calls
    }
    /// One bit per parked participant slot; blocked participants are absent.
    pub fn roster(&self) -> u64 {
        self.epoch.roster
    }
}

/// CPU writes are sealed; guest execution is stopped until `resume` or `close`.
#[must_use = "a sealed epoch must be resumed or closed"]
pub struct Sealed {
    coordinator: u64,
    epoch: u64,
    versions: Vec<(BackingId, u64)>,
    requests: Vec<(ParticipantId, Call, Option<Answer>)>,
}
impl Sealed {
    /// Sorted versions at CPU seal time. Service/GPU writes can supersede them;
    /// this historical report is not current-input or GPU-completion evidence.
    pub fn versions(&self) -> &[(BackingId, u64)] {
        &self.versions
    }
    /// The import calls of [`Self::calls`]. Only a driver that never
    /// answers with `Callback` nor calls `call_at_exit` (itself or through
    /// a service: the `Dispatcher` does both for key destructors) may
    /// answer only these; any other would leave a `Returned` or `Exiting`
    /// call unanswered, and `resume` refuses while one waits.
    pub fn requests(&self) -> impl Iterator<Item = (ParticipantId, Request)> + '_ {
        self.requests
            .iter()
            .filter_map(|&(id, call, _)| Some((id, call.import()?)))
    }
    /// Every call to answer in this epoch, by slot.
    pub fn calls(&self) -> impl Iterator<Item = (ParticipantId, Call)> + '_ {
        self.requests.iter().map(|&(id, call, _)| (id, call))
    }
}

impl<P: MemoryPort> Coordinator<P> {
    /// Checks canonical address-space identity without admitting a participant
    /// or changing the epoch. O(1) for ModelPort; matching VAs do not suffice.
    pub(crate) fn check_memory(&self, memory: &Memory) -> Result<(), Error> {
        let state = self.inner.lock();
        state.live()?;
        state.port.check_memory(memory)
    }
    /// [`Self::check_memory`] for a thread pool, binding its TCB guard so
    /// that service copies refuse the same words the Machine does. A
    /// session serves one pool: a different guard is `StaleCapability`. O(1).
    pub(crate) fn bind_pool(&self, memory: &Memory, tcb: TcbGuard) -> Result<(), Error> {
        let mut state = self.inner.lock();
        state.live()?;
        state.port.check_memory(memory)?;
        if state.tcb != TcbGuard::NONE && state.tcb != tcb {
            return Err(Error::StaleCapability);
        }
        state.tcb = tcb;
        Ok(())
    }
    /// Freezes the address space and begins the first CPU epoch. A model port
    /// cannot be started in [`AddressMode::ExactNative`].
    pub fn start(port: P, mode: AddressMode) -> Result<Self, Error> {
        Self::start_profile(port, mode, None)
    }

    /// Selects an explicit logical CPU topology for canonical instructions.
    /// The native fixture runtime refuses this profile because it cannot enforce it.
    pub fn start_with_cpus(
        port: P,
        mode: AddressMode,
        topology: CpuTopology,
    ) -> Result<Self, Error> {
        Self::start_profile(port, mode, Some(topology))
    }

    /// Immutable execution capacity, or None when no topology was selected.
    pub fn cpu_topology(&self) -> Option<CpuTopology> {
        self.inner.cpus.as_ref().map(|cpus| cpus.topology)
    }

    fn start_profile(
        mut port: P,
        mode: AddressMode,
        topology: Option<CpuTopology>,
    ) -> Result<Self, Error> {
        if port.kind() == PortKind::Model && mode != AddressMode::CheckedTranslated {
            return Err(Error::UnsupportedProfile);
        }
        let space = port.prepare_address_space(mode)?;
        let epoch = port.begin_cpu_epoch(space)?;
        Ok(Self {
            inner: Arc::new(Inner {
                id: NEXT_COORDINATOR.fetch_add(1, Ordering::Relaxed),
                stop: AtomicBool::new(false),
                cpus: topology.map(|t| Arc::new(cpus::Cpus::new(t))),
                state: Mutex::new(State {
                    port,
                    epoch,
                    phase: Phase::Cpu,
                    slots: [Slot::Free; MAX_PARTICIPANTS],
                    running: 0,
                    lost: false,
                    cancelled: false,
                    notified: false,
                    depth: [0; MAX_PARTICIPANTS],
                    exit_calls: 0,
                    exiting: 0,
                    sleeping: std::array::from_fn(|_| None),
                    sleeping_driver: Vec::with_capacity(1),
                    tcb: TcbGuard::NONE,
                }),
                driver: Generation::new(),
                slots: std::array::from_fn(|_| Generation::new()),
            }),
        })
    }

    pub fn port_kind(&self) -> PortKind {
        self.inner.lock().port.kind()
    }

    /// The error that ended the session, if one did.
    pub fn failure(&self) -> Option<Error> {
        match self.inner.lock().phase {
            Phase::Failed(error) => Some(error),
            _ => None,
        }
    }

    /// Admits a guest thread or helper. Admission is open only in a running
    /// CPU epoch with no stop requested: otherwise [`Error::Busy`], or
    /// [`Error::Reentry`] for a callback attempted from inside a service.
    /// O(P) for P = [`MAX_PARTICIPANTS`].
    pub fn enter(&self) -> Result<Participant<P>, Error> {
        let mut state = self.inner.lock();
        state.live()?;
        match state.phase {
            Phase::Cpu if !self.inner.stop.load(Ordering::Acquire) => {}
            Phase::Service => return Err(Error::Reentry),
            _ => return Err(Error::Busy),
        }
        let slot = state
            .slots
            .iter()
            .position(|s| matches!(s, Slot::Free))
            .ok_or(Error::Limit)?;
        state.slots[slot] = Slot::Running;
        state.running += 1;
        Ok(Participant {
            inner: self.inner.clone(),
            slot,
            released: false,
            watch: None,
            _not_sync: PhantomData,
        })
    }

    /// Admits a participant inside a sealed epoch, for a thread that a
    /// service creates (design gap G4(a)): the slot is taken now, so the
    /// service knows the answer at once ([`Error::Limit`] with every slot
    /// taken), and the next successful `resume` makes it running together
    /// with the readmitted participants. Until then it has no memory access
    /// and quiescence does not wait for it; the service writes its initial
    /// state through [`Coordinator::service`]. The driver must hand it to
    /// its host thread after that `resume` and before the next quiesce, or
    /// exit it. [`Self::enter`] cannot do this: it is `Busy` whenever any
    /// participant has requested a stop, so admission after `resume` could
    /// fail or starve. O(P).
    pub fn reserve(&self, sealed: &Sealed) -> Result<Participant<P>, Error> {
        let mut state = self.inner.lock();
        self.inner.check(&state, sealed.coordinator, sealed.epoch)?;
        state.live()?;
        if state.phase != Phase::Sealed {
            return Err(Error::OutOfOrder);
        }
        let slot = state
            .slots
            .iter()
            .position(|s| matches!(s, Slot::Free))
            .ok_or(Error::Limit)?;
        state.slots[slot] = Slot::Reserved;
        Ok(Participant {
            inner: self.inner.clone(),
            slot,
            released: false,
            watch: None,
            _not_sync: PhantomData,
        })
    }

    /// Waits until a participant requests a stop (an import call), a
    /// [`Notifier`] is used, or `timeout` passes, and says which. A request
    /// wins over a notification, which stays pending for the next wait. Both
    /// are read under the session lock that sets them, so a notification
    /// sent before the wait is not lost.
    pub fn wait_for_request(&self, timeout: Duration) -> Result<Wakeup, Error> {
        let deadline = Instant::now().checked_add(timeout);
        let mut state = self.inner.lock();
        loop {
            state.live()?;
            if self.inner.stop.load(Ordering::Acquire) {
                return Ok(Wakeup::Request);
            }
            if std::mem::take(&mut state.notified) {
                return Ok(Wakeup::Notified);
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(Wakeup::Timeout);
            }
            state = self.inner.wait(state, Queue::Driver, deadline);
        }
    }
    /// A handle other host threads use to wake `wait_for_request`.
    pub fn notifier(&self) -> Notifier
    where
        P: Send + 'static,
    {
        let inner: Arc<dyn Notify> = self.inner.clone();
        Notifier {
            inner: Arc::downgrade(&inner),
            coordinator: self.inner.id,
        }
    }

    /// Checks the dispatcher owner and requires an idle roster before a driver
    /// takes over a freshly prepared CPU session. O(MAX_PARTICIPANTS).
    pub(crate) fn check_driver_start(&self, owner: &Notifier) -> Result<(), Error> {
        if owner.coordinator != self.inner.id {
            return Err(Error::StaleCapability);
        }
        let state = self.inner.lock();
        state.live()?;
        if state.phase != Phase::Cpu
            || self.inner.stop.load(Ordering::Acquire)
            || state.slots.iter().any(|slot| !matches!(slot, Slot::Free))
        {
            return Err(Error::Busy);
        }
        Ok(())
    }

    /// Validates a notifier-bound service session before the dispatcher changes
    /// provider state or consumes a finished read. O(1), no allocation.
    pub(crate) fn check_service(&self, sealed: &Sealed, owner: &Notifier) -> Result<(), Error> {
        if owner.coordinator != self.inner.id {
            return Err(Error::StaleCapability);
        }
        let state = self.inner.lock();
        self.inner.check(&state, sealed.coordinator, sealed.epoch)?;
        state.live()?;
        if state.phase != Phase::Sealed {
            return Err(Error::OutOfOrder);
        }
        Ok(())
    }

    /// Closes admission and waits for every admitted participant to park.
    /// A timeout or a lost participant ends the session: an unproved stop is
    /// never treated as an acknowledgment. Cancellation does not end the wait,
    /// so cancelled participants can exit. A `timeout` too large for the
    /// clock waits without a deadline. O(P) after the wait.
    pub fn quiesce(&self, timeout: Duration) -> Result<Quiesced, Error> {
        let deadline = Instant::now().checked_add(timeout);
        let mut state = self.inner.lock();
        if matches!(state.phase, Phase::Failed(_) | Phase::Closed) {
            return Err(Error::Closed);
        }
        if state.phase != Phase::Cpu {
            return Err(Error::OutOfOrder);
        }
        state.phase = Phase::Quiescing;
        self.inner.stop.store(true, Ordering::Release);
        // Running participants see `stop` at their next poll; no one waits
        // on it except a concurrent `wait_for_request`.
        self.inner.wake(&mut state, Queue::Driver);
        while state.running > 0 && !state.lost {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(self.inner.fail(&mut state, Error::QuiescenceTimeout));
            }
            state = self.inner.wait(state, Queue::Driver, deadline);
            if matches!(state.phase, Phase::Failed(_) | Phase::Closed) {
                return Err(Error::Closed);
            }
        }
        if state.lost {
            return Err(self.inner.fail(&mut state, Error::ParticipantLost));
        }
        let mut roster = 0;
        let mut calls = Vec::new();
        for (index, slot) in state.slots.iter().enumerate() {
            if let Slot::Parked { call } = slot {
                roster |= 1 << index;
                if let Some(call) = call {
                    calls.push((ParticipantId(index), *call));
                }
            }
        }
        state.phase = Phase::Quiesced;
        Ok(Quiesced {
            coordinator: self.inner.id,
            epoch: QuiescedEpoch {
                epoch: state.epoch,
                roster,
            },
            calls,
        })
    }

    /// Seals CPU writes through the port. A rejected capability is returned
    /// unchanged; a port failure ends the session.
    pub fn seal(&self, quiesced: Quiesced) -> Result<Sealed, (Quiesced, Error)> {
        let mut state = self.inner.lock();
        if let Err(error) = self
            .inner
            .check(&state, quiesced.coordinator, quiesced.epoch.epoch)
        {
            return Err((quiesced, error));
        }
        if state.phase != Phase::Quiesced {
            return Err((quiesced, Error::OutOfOrder));
        }
        let versions = match state.port.seal_cpu_epoch(&quiesced.epoch) {
            Ok(versions) => versions,
            Err(error) => {
                let error = self.inner.fail(&mut state, error);
                return Err((quiesced, error));
            }
        };
        state.phase = Phase::Sealed;
        Ok(Sealed {
            coordinator: self.inner.id,
            epoch: quiesced.epoch.epoch,
            versions,
            requests: quiesced
                .calls
                .into_iter()
                .map(|(id, request)| (id, request, None))
                .collect(),
        })
    }

    /// Runs `f` with checked copy-only memory access while every participant
    /// stays parked. Access exists only during `f`: a service that must wait
    /// copies its inputs, answers with [`Coordinator::block`], and copies its
    /// results in a later epoch's `service` before [`Coordinator::complete`].
    /// Reentry into guest code from `f` is rejected. A panic in `f` ends the
    /// session.
    pub fn service<T>(
        &self,
        sealed: &mut Sealed,
        f: impl FnOnce(&mut ServiceAccess<'_, P>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        {
            let mut state = self.inner.lock();
            self.inner.check(&state, sealed.coordinator, sealed.epoch)?;
            if state.phase != Phase::Sealed {
                return Err(Error::OutOfOrder);
            }
            if let Err(error) = state.port.lend_service_access(sealed.epoch) {
                return Err(self.inner.fail(&mut state, error));
            }
            state.phase = Phase::Service;
        }
        let mut access = ServiceAccess {
            inner: &self.inner,
            epoch: sealed.epoch,
            done: false,
            wrote: false,
        };
        let result = f(&mut access);
        access.done = true;
        let mut state = self.inner.lock();
        if state.phase != Phase::Service {
            return Err(Error::Closed);
        }
        if let Err(error) = state.port.release_service_access(sealed.epoch) {
            return Err(self.inner.fail(&mut state, error));
        }
        state.phase = Phase::Sealed;
        result
    }

    /// Records the reply returned to the participant's call. Every call is
    /// answered exactly once, by `respond` or `block`, before `resume`. A
    /// `Callback` beyond [`MAX_CALLBACK_DEPTH`] is [`Error::CallbackDepth`]
    /// and a `Return` to an exit-level call (see [`Call::Exiting`]) is
    /// [`Error::OutOfOrder`]; either leaves the call unanswered. O(R) for
    /// R <= P calls.
    pub fn respond(
        &self,
        sealed: &mut Sealed,
        participant: ParticipantId,
        reply: Reply,
    ) -> Result<(), Error> {
        let mut state = self.inner.lock();
        let answer = self.unanswered(&state, sealed, participant)?;
        state.admit(participant.0, reply)?;
        *answer = Some(Answer::Reply(reply));
        Ok(())
    }

    /// Makes `participant`'s end post [`Call::Exiting`] instead of exiting
    /// at once, so a service can run callbacks on the exiting thread (#67
    /// key destructors). Only the native runtime's runs post it (at a
    /// return from the entry); an import answered with `Exit` never does,
    /// the service answering it runs its exit work first. Idempotent; the
    /// mark ends with the participant. `OutOfOrder` unless the slot is
    /// parked, blocked or reserved in this sealed epoch. O(1).
    pub fn call_at_exit(&self, sealed: &Sealed, participant: ParticipantId) -> Result<(), Error> {
        let mut state = self.inner.lock();
        self.inner.check(&state, sealed.coordinator, sealed.epoch)?;
        state.live()?;
        let slot = state
            .slots
            .get(participant.0)
            .ok_or(Error::StaleCapability)?;
        if state.phase != Phase::Sealed
            || !matches!(
                slot,
                Slot::Parked { .. } | Slot::Blocked { .. } | Slot::Reserved
            )
        {
            return Err(Error::OutOfOrder);
        }
        state.exit_calls |= 1 << participant.0;
        Ok(())
    }

    /// Answers the participant's import with a wait: at `resume` it leaves
    /// the roster (blocked, no memory access, not waited for by quiescence)
    /// while the others are readmitted. The returned token finishes the wait
    /// with [`Coordinator::complete`] in a later sealed epoch. O(R).
    pub fn block(&self, sealed: &mut Sealed, participant: ParticipantId) -> Result<WaitToken, Error>
    where
        P: 'static,
    {
        let state = self.inner.lock();
        *self.unanswered(&state, sealed, participant)? = Some(Answer::Block);
        let session: Weak<dyn Session> = Arc::downgrade(&self.inner) as Weak<Inner<P>>;
        Ok(WaitToken {
            coordinator: self.inner.id,
            participant,
            session: Some(session),
        })
    }

    /// The answer slot of `participant`'s unanswered request in `sealed`.
    fn unanswered<'s>(
        &self,
        state: &State<P>,
        sealed: &'s mut Sealed,
        participant: ParticipantId,
    ) -> Result<&'s mut Option<Answer>, Error> {
        self.inner.check(state, sealed.coordinator, sealed.epoch)?;
        sealed
            .requests
            .iter_mut()
            .find(|(id, _, answer)| *id == participant && answer.is_none())
            .map(|(_, _, answer)| answer)
            .ok_or(Error::OutOfOrder)
    }

    /// Validates a retained wait before copying its results. This checks the
    /// sealed epoch, live session, token owner and blocked state without taking
    /// the token. Use it before every partial copy as well as final completion.
    /// O(1) on success; O(P), P <= MAX_PARTICIPANTS, on rejection.
    pub fn check_completion(&self, sealed: &Sealed, token: &WaitToken) -> Result<(), Error> {
        self.validate_completion(&self.inner.lock(), sealed, token)
    }

    fn validate_completion(
        &self,
        state: &State<P>,
        sealed: &Sealed,
        token: &WaitToken,
    ) -> Result<(), Error> {
        self.inner.check(state, sealed.coordinator, sealed.epoch)?;
        state.live()?;
        if !token.belongs_to(self) {
            return Err(Error::StaleCapability);
        }
        match state.slots[token.participant.0] {
            Slot::Blocked { reply: None } => Ok(()),
            _ if sealed
                .requests
                .iter()
                .any(|r| r.0 == token.participant && r.2 == Some(Answer::Block)) =>
            {
                Err(Error::OutOfOrder)
            }
            _ => Err(Error::StaleCapability),
        }
    }

    /// Finishes a blocked wait with its reply, after the driver revalidated
    /// and copied any results through `service` in this sealed epoch. The
    /// participant rejoins only at the next successful `resume`, never
    /// mid-epoch. A rejected token is handed back: [`Error::OutOfOrder`]
    /// while the wait has not started (blocked in this same epoch),
    /// [`Error::StaleCapability`] for another coordinator's token,
    /// [`Error::Cancelled`] after cancellation, and the reply checks of
    /// [`Self::respond`]. O(1); O(R) when rejected.
    pub fn complete(
        &self,
        sealed: &mut Sealed,
        mut token: WaitToken,
        reply: Reply,
    ) -> Result<(), (WaitToken, Error)> {
        let mut state = self.inner.lock();
        if let Err(error) = self.validate_completion(&state, sealed, &token) {
            return Err((token, error));
        }
        let index = token.participant.0;
        if let Err(error) = state.admit(index, reply) {
            return Err((token, error));
        }
        state.slots[index] = Slot::Blocked { reply: Some(reply) };
        token.session = None;
        Ok(())
    }

    /// Reacquires fresh ownership and readmits every parked participant with
    /// its reply, and every blocked participant whose wait was completed.
    /// Participants answered with `block` become blocked instead. Busy
    /// returns the sealed epoch for a later attempt, as does an unanswered
    /// request ([`Error::OutOfOrder`]) or cancellation ([`Error::Cancelled`],
    /// which never readmits guest code). O(P).
    pub fn resume(&self, sealed: Sealed) -> Result<(), (Sealed, Error)> {
        let mut state = self.inner.lock();
        if let Err(error) = self.inner.check(&state, sealed.coordinator, sealed.epoch) {
            return Err((sealed, error));
        }
        if state.phase != Phase::Sealed || sealed.requests.iter().any(|r| r.2.is_none()) {
            return Err((sealed, Error::OutOfOrder));
        }
        if state.cancelled {
            return Err((sealed, Error::Cancelled));
        }
        let epoch = match state.port.resume_cpu_epoch(sealed.epoch) {
            Ok(epoch) => epoch,
            Err(error @ (Error::Busy | Error::Memory(MemoryError::Busy))) => {
                return Err((sealed, error));
            }
            Err(error) => {
                let error = self.inner.fail(&mut state, error);
                return Err((sealed, error));
            }
        };
        let mut answers = [None; MAX_PARTICIPANTS];
        for (id, _, answer) in &sealed.requests {
            answers[id.0] = *answer;
        }
        let mut readmitted = 0;
        // Slots whose waiting participant this resume readmits: only they
        // are woken, after every change below is published (lock held).
        let mut woken = 0u64;
        for (index, (slot, answer)) in state.slots.iter_mut().zip(answers).enumerate() {
            *slot = match (*slot, answer) {
                (Slot::Parked { .. }, Some(Answer::Block)) => Slot::Blocked { reply: None },
                (Slot::Parked { .. }, answer) => {
                    readmitted += 1;
                    woken |= 1 << index;
                    let reply = match answer {
                        Some(Answer::Reply(reply)) => Some(reply),
                        _ => None,
                    };
                    Slot::Readmitted { reply }
                }
                (
                    Slot::Blocked {
                        reply: Some(reply), ..
                    },
                    _,
                ) => {
                    readmitted += 1;
                    woken |= 1 << index;
                    Slot::Readmitted { reply: Some(reply) }
                }
                // Not waiting: its host thread starts it after this resume.
                (Slot::Reserved, _) => {
                    readmitted += 1;
                    Slot::Running
                }
                (slot, _) => slot,
            };
        }
        state.running += readmitted;
        state.epoch = epoch;
        state.phase = Phase::Cpu;
        self.inner.stop.store(false, Ordering::Release);
        // `Inner::wake` for each readmitted slot, except that the unparks
        // run after unlocking, so a woken participant does not contend for
        // the lock this resume still holds.
        let mut sleepers: [Option<Thread>; MAX_PARTICIPANTS] = std::array::from_fn(|_| None);
        for slot in (0..MAX_PARTICIPANTS).filter(|slot| woken >> slot & 1 == 1) {
            self.inner.slots[slot].value.fetch_add(1, Ordering::Release);
            sleepers[slot] = state.sleeping[slot].take();
        }
        drop(state);
        sleepers
            .into_iter()
            .flatten()
            .for_each(|thread| thread.unpark());
        Ok(())
    }

    /// Releases the frozen space. Parked and blocked participants wake with
    /// [`Error::Closed`] and must exit. A rejected capability is returned.
    pub fn close(&self, sealed: Sealed) -> Result<(), (Sealed, Error)> {
        let mut state = self.inner.lock();
        if let Err(error) = self.inner.check(&state, sealed.coordinator, sealed.epoch) {
            return Err((sealed, error));
        }
        if state.phase != Phase::Sealed {
            return Err((sealed, Error::OutOfOrder));
        }
        if let Err(error) = state.port.close(sealed.epoch) {
            let error = self.inner.fail(&mut state, error);
            return Err((sealed, error));
        }
        state.phase = Phase::Closed;
        self.inner.stop.store(true, Ordering::Release);
        self.inner.wake_all(&mut state);
        Ok(())
    }

    /// Ends the session with a host failure found while serving a sealed
    /// epoch (the guest never sees it). Consumes the seal; parked and blocked
    /// participants wake with [`Error::Closed`], and the port keeps its
    /// ownership (quarantine). A rejected capability is returned. O(1).
    pub fn abort(&self, sealed: Sealed, error: Error) -> Result<(), (Sealed, Error)> {
        let mut state = self.inner.lock();
        if let Err(rejected) = self.inner.check(&state, sealed.coordinator, sealed.epoch) {
            return Err((sealed, rejected));
        }
        self.inner.fail(&mut state, error);
        Ok(())
    }

    /// Cooperative cancellation: running participants stop at their next
    /// safepoint, and parked and blocked ones wake, all with
    /// [`Error::Cancelled`]. Pending wait tokens are then rejected. Guest
    /// code is never readmitted afterward; the driver quiesces and closes.
    pub fn cancel(&self) {
        let mut state = self.inner.lock();
        state.cancelled = true;
        self.inner.stop.store(true, Ordering::Release);
        self.inner.wake_all(&mut state);
    }
}

impl Coordinator<ModelPort> {
    /// The model port's phase-operation log and whether it overflowed.
    pub fn model_log(&self) -> (Vec<PortOp>, bool) {
        let state = self.inner.lock();
        (state.port.log().to_vec(), state.port.log_overflow())
    }
}

impl<P: MemoryPort> Drop for Coordinator<P> {
    fn drop(&mut self) {
        let mut state = self.inner.lock();
        self.inner.fail(&mut state, Error::Closed);
    }
}

/// Copy-only memory access lent to one service call. It cannot outlive the
/// call:
///
/// ```compile_fail
/// use nw_exec::coordinator::{Coordinator, ModelPort, Sealed, ServiceAccess};
/// fn keep(c: &Coordinator<ModelPort>, sealed: &mut Sealed) {
///     let mut kept: Option<&mut ServiceAccess<'_, ModelPort>> = None;
///     let _ = c.service(sealed, |access| {
///         kept = Some(access);
///         Ok(())
///     });
///     drop(kept);
/// }
/// ```
pub struct ServiceAccess<'a, P: MemoryPort> {
    inner: &'a Inner<P>,
    epoch: u64,
    done: bool,
    /// A write of this service call landed; any later copy failure is a
    /// partial result and ends the session.
    wrote: bool,
}
/// A copy that fails before any write of the call is an ordinary `Err` the
/// service may handle; once a write has landed, a failed copy would leave a
/// partial result, so it ends the session with [`Error::Host`] (the copy's
/// own error is still returned to the service).
impl<P: MemoryPort> ServiceAccess<'_, P> {
    /// Validates canonical-storage identity while the service epoch is sealed.
    pub(crate) fn check_memory(&self, memory: &Memory) -> Result<(), Error> {
        let state = self.inner.lock();
        if state.phase != Phase::Service {
            return Err(Error::Closed);
        }
        state.port.check_memory(memory)
    }

    pub fn read(&mut self, address: GuestVa, out: &mut [u8]) -> Result<(), Error> {
        let mut state = self.inner.lock();
        if state.phase != Phase::Service {
            return Err(Error::Closed);
        }
        let result = state
            .tcb
            .check(address, out.len() as u64, false)
            .map_err(Error::from)
            .and_then(|()| state.port.read(self.epoch, address, out));
        self.copied(&mut state, result, false)
    }
    /// A guest-pointer write. Like [`Self::read`], an overlap with the bound
    /// pool's unproven TCB/DTV words is `Tls(UnprovenTcb)` before any byte
    /// is copied.
    pub fn write(&mut self, address: GuestVa, bytes: &[u8]) -> Result<(), Error> {
        self.write_checked(address, bytes, true)
    }
    /// The pool's own thread-block write, which fills the TCB/DTV words.
    pub(crate) fn write_block(&mut self, address: GuestVa, bytes: &[u8]) -> Result<(), Error> {
        self.write_checked(address, bytes, false)
    }
    fn write_checked(&mut self, address: GuestVa, bytes: &[u8], guard: bool) -> Result<(), Error> {
        let mut state = self.inner.lock();
        if state.phase != Phase::Service {
            return Err(Error::Closed);
        }
        let tcb = if guard { state.tcb } else { TcbGuard::NONE };
        let result = tcb
            .check(address, bytes.len() as u64, true)
            .map_err(Error::from)
            .and_then(|()| state.port.write(self.epoch, address, bytes));
        self.copied(&mut state, result, true)
    }
    fn copied(
        &mut self,
        state: &mut State<P>,
        result: Result<(), Error>,
        write: bool,
    ) -> Result<(), Error> {
        match result {
            Ok(()) => self.wrote |= write,
            Err(_) if self.wrote => {
                self.inner.fail(state, Error::Host);
            }
            Err(_) => {}
        }
        result
    }
    /// Validates an access without copying ([`MemoryPort::check`]). Check
    /// every output first, then write, so a service writes all or nothing.
    /// Refuses the bound pool's unproven TCB/DTV words exactly as
    /// [`Self::read`] and [`Self::write`] do, so a checked output cannot
    /// fail its later write on them.
    pub fn check(&self, address: GuestVa, len: usize, write: bool) -> Result<(), Error> {
        let state = self.inner.lock();
        if state.phase != Phase::Service {
            return Err(Error::Closed);
        }
        state.tcb.check(address, len as u64, write)?;
        state.port.check(self.epoch, address, len, write)
    }
    /// Whether two readable ranges alias any canonical byte in this epoch.
    pub fn ranges_overlap(&self, a: ByteRange, b: ByteRange) -> Result<bool, Error> {
        self.check(
            a.start(),
            usize::try_from(a.len()).map_err(|_| Error::Limit)?,
            false,
        )?;
        self.check(
            b.start(),
            usize::try_from(b.len()).map_err(|_| Error::Limit)?,
            false,
        )?;
        let state = self.inner.lock();
        if state.phase != Phase::Service {
            return Err(Error::Closed);
        }
        state.port.ranges_overlap(self.epoch, a, b)
    }
    /// Whether distinct guest bytes in a readable range alias in this epoch.
    pub fn range_has_aliases(&self, range: ByteRange) -> Result<bool, Error> {
        self.check(
            range.start(),
            usize::try_from(range.len()).map_err(|_| Error::Limit)?,
            false,
        )?;
        let state = self.inner.lock();
        if state.phase != Phase::Service {
            return Err(Error::Closed);
        }
        state.port.range_has_aliases(self.epoch, range)
    }
    /// Direction for a chunked service copy. Both complete ranges must
    /// have passed `check`, the destination with write access.
    pub(crate) fn copy_backwards(&self, src: ByteRange, dst: ByteRange) -> Result<bool, Error> {
        let state = self.inner.lock();
        if state.phase != Phase::Service {
            return Err(Error::Closed);
        }
        state.port.copy_backwards(self.epoch, src, dst)
    }
}
impl<P: MemoryPort> Drop for ServiceAccess<'_, P> {
    /// A service that unwinds leaves access lent: end the session.
    fn drop(&mut self) {
        if !self.done {
            let mut state = self.inner.lock();
            self.inner.fail(&mut state, Error::ImportPanic);
        }
    }
}

/// One admitted guest thread or helper. Owned by one thread (`Send`, not
/// `Sync`). Dropping it without [`Participant::exit`] marks it lost, which
/// ends the session at the next quiescence.
pub struct Participant<P: MemoryPort> {
    inner: Arc<Inner<P>>,
    slot: usize,
    released: bool,
    /// Armed only while a `DT_INIT` owning a delegated preinit span runs on
    /// this participant (`thread::initialized`). Private to its thread.
    watch: Option<crate::init::SlotWatch>,
    _not_sync: PhantomData<Cell<()>>,
}
impl<P: MemoryPort> Participant<P> {
    /// A participant slot has meaning only within its issuing session. O(1).
    pub(crate) fn check_owner(&self, owner: &Notifier) -> Result<(), Error> {
        if self.inner.id != owner.coordinator {
            return Err(Error::StaleCapability);
        }
        Ok(())
    }

    pub(crate) fn check_memory(&self, memory: &Memory) -> Result<(), Error> {
        self.admitted()?.port.check_memory(memory)
    }
    pub fn id(&self) -> ParticipantId {
        ParticipantId(self.slot)
    }

    /// The poll inserted on every unbounded control-flow path. O(1) without a
    /// lock unless a stop is requested; then it acknowledges and parks until
    /// readmission. Returns [`Error::Cancelled`] or [`Error::Closed`] when the
    /// participant must stop instead.
    pub fn safepoint(&mut self) -> Result<(), Error> {
        if !self.inner.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        self.park(None).map(|_| ())
    }

    /// A guest import: parks with `request` and returns the driver's reply
    /// once it readmits this participant. If the driver answers with
    /// [`Coordinator::block`], the participant stays here, blocked outside
    /// the roster and without memory access, until `complete` and a later
    /// `resume`. `Err` is terminal (cancelled, closed or failed session).
    pub fn call(&mut self, request: Request) -> Result<Reply, Error> {
        self.park(Some(Call::Import(request)))?
            .ok_or(Error::OutOfOrder)
    }

    /// Posts the result of the callback the last reply asked for
    /// ([`Reply::Callback`]) as [`Call::Returned`], and waits for the
    /// answer like [`Self::call`]. [`Error::OutOfOrder`] if no callback is
    /// in progress. O(1) plus the wait.
    pub fn returned(&mut self, rax: u64) -> Result<Reply, Error> {
        self.park(Some(Call::Returned { rax }))?
            .ok_or(Error::OutOfOrder)
    }

    /// The end of the guest thread's entry with `value`. Without
    /// [`Coordinator::call_at_exit`] this is `Ok(None)` at once: exit as
    /// usual. Otherwise it posts [`Call::Exiting`] and waits for the
    /// answer like [`Self::call`] (`Callback` or `Exit`).
    /// [`Error::OutOfOrder`] inside a callback or after an earlier exit
    /// call. O(1) plus the wait.
    pub fn exiting(&mut self, value: u64) -> Result<Option<Reply>, Error> {
        if self.inner.lock().exit_calls & 1 << self.slot == 0 {
            return Ok(None);
        }
        self.park(Some(Call::Exiting { value }))?
            .ok_or(Error::OutOfOrder)
            .map(Some)
    }

    fn park(&mut self, call: Option<Call>) -> Result<Option<Reply>, Error> {
        let inner = &*self.inner;
        let mut state = inner.lock();
        state.live()?;
        if !matches!(state.slots[self.slot], Slot::Running) {
            return Err(Error::OutOfOrder);
        }
        let (slot, bit) = (self.slot, 1u64 << self.slot);
        match call {
            None if !inner.stop.load(Ordering::Acquire) => return Ok(None),
            Some(Call::Returned { .. }) if state.depth[slot] == 0 => return Err(Error::OutOfOrder),
            Some(Call::Returned { .. }) => state.depth[slot] -= 1,
            Some(Call::Exiting { .. }) if state.depth[slot] != 0 || state.exiting & bit != 0 => {
                return Err(Error::OutOfOrder);
            }
            Some(Call::Exiting { .. }) => state.exiting |= bit,
            _ => {}
        }
        // The lock's release on wait publishes this participant's prior guest
        // writes to the driver, which observes the acknowledgment under it.
        state.slots[self.slot] = Slot::Parked { call };
        state.running -= 1;
        inner.stop.store(true, Ordering::Release);
        inner.wake(&mut state, Queue::Driver);
        loop {
            // A session that failed after readmission reports the failure,
            // not the reply. A blocked participant keeps waiting here.
            state.live()?;
            if let Slot::Readmitted { reply } = state.slots[self.slot] {
                state.slots[self.slot] = Slot::Running;
                return Ok(reply);
            }
            state = inner.wait(state, Queue::Slot(self.slot), None);
        }
    }

    /// Guest access during this participant's CPU epoch. A participant that
    /// has not yet acknowledged a requested stop may still access memory.
    pub fn read(&mut self, address: GuestVa, out: &mut [u8]) -> Result<(), Error> {
        let mut state = self.admitted()?;
        let epoch = state.epoch;
        state.port.read(epoch, address, out)
    }
    /// Counts a successful guest instruction load toward an armed preinit
    /// slot watch. One branch when none is armed. O(1).
    #[inline]
    pub(crate) fn note_load(&mut self, address: GuestVa, width: usize) {
        if let Some(watch) = self.watch.as_mut() {
            watch.note(address, width);
        }
    }
    /// Arms a fresh watch, replacing none; returns the previous one, if any,
    /// so a caller can refuse a nested arm. O(1) plus the watch's allocation.
    pub(crate) fn arm_watch(
        &mut self,
        watch: crate::init::SlotWatch,
    ) -> Option<crate::init::SlotWatch> {
        self.watch.replace(watch)
    }
    /// Disarms and returns the watch. O(1).
    pub(crate) fn take_watch(&mut self) -> Option<crate::init::SlotWatch> {
        self.watch.take()
    }
    pub fn write(&mut self, address: GuestVa, bytes: &[u8]) -> Result<(), Error> {
        let mut state = self.admitted()?;
        let epoch = state.epoch;
        state.port.write(epoch, address, bytes)
    }
    pub fn atomic(&mut self, address: GuestVa, width: usize, op: AtomicOp) -> Result<u64, Error> {
        let mut state = self.admitted()?;
        let epoch = state.epoch;
        state.port.atomic(epoch, address, width, op)
    }
    /// Serializes the entire checked transaction with all participant accesses.
    pub fn compare_exchange128(
        &mut self,
        address: GuestVa,
        expected: u128,
        replacement: u128,
    ) -> Result<u128, Error> {
        let mut state = self.admitted()?;
        let epoch = state.epoch;
        state
            .port
            .compare_exchange128(epoch, address, expected, replacement)
    }
    fn claim_stack_frame(&self, address: GuestVa) -> Result<StackFrameClaim, Error> {
        let state = self.admitted()?;
        state.port.claim_stack_frame(state.epoch, address)
    }
    fn admitted(&self) -> Result<MutexGuard<'_, State<P>>, Error> {
        let state = self.inner.lock();
        state.live()?;
        if !matches!(state.phase, Phase::Cpu | Phase::Quiescing)
            || !matches!(state.slots[self.slot], Slot::Running)
        {
            return Err(Error::OutOfOrder);
        }
        Ok(state)
    }

    /// Serialize pinned-code copies with remote backing gates. Code remains
    /// lease-owned; the coordinator lock only orders this bounded <=1920-byte
    /// fetch against a native block that might read the same backing as data.
    pub(crate) fn read_code(
        &self,
        lease: &CpuLease,
        at: GuestVa,
        out: &mut [u8],
    ) -> Result<(), Error> {
        let _admitted = self.admitted()?;
        lease.read(at, out).map_err(Into::into)
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) fn run_native_block(
        &mut self,
        process: &mut nw_host::worker::native::BlockProcess,
        block: &nw_host::native::block::Block,
        registers: nw_host::worker::native::Registers,
        timeout: Duration,
    ) -> Result<nw_host::worker::native::Registers, Error> {
        let mut state = self.admitted()?;
        let epoch = state.epoch;
        state
            .port
            .run_native_block(epoch, process, block, registers, timeout)
    }

    /// Leaves the roster. The participant performs no further guest access.
    pub fn exit(mut self) {
        self.release(Slot::Free);
    }
    /// [`Self::exit`] for an owner that cannot move the participant out (a
    /// guest thread's `Drop`). Idempotent; the later drop does nothing.
    #[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
    pub(crate) fn leave(&mut self) {
        self.release(Slot::Free);
    }
    fn release(&mut self, to: Slot) {
        if self.released {
            return;
        }
        self.released = true;
        let mut state = self.inner.lock();
        if matches!(
            state.slots[self.slot],
            Slot::Running | Slot::Readmitted { .. }
        ) {
            state.running -= 1;
        }
        if matches!(to, Slot::Lost) {
            state.lost = true;
        }
        // The next participant in this slot starts with no callback
        // sequence and no exit call.
        state.depth[self.slot] = 0;
        state.exit_calls &= !(1 << self.slot);
        state.exiting &= !(1 << self.slot);
        state.slots[self.slot] = to;
        self.inner.wake(&mut state, Queue::Driver);
    }
}
impl<P: MemoryPort> Drop for Participant<P> {
    fn drop(&mut self) {
        self.release(Slot::Lost);
    }
}

/// The participant view the native runtime keeps for its inserted polls and
/// import calls, so it can hold any participant without being generic.
#[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
pub(crate) trait Safepoint: Send {
    fn native_profile(&self) -> Result<(), Error>;
    /// The coordinator's stop request, read without a lock by inserted polls.
    fn stop_flag(&self) -> &AtomicBool;
    fn safepoint(&mut self) -> Result<(), Error>;
    fn call(&mut self, request: Request) -> Result<Reply, Error>;
    /// [`Participant::returned`]: a guest callback's result.
    fn returned(&mut self, rax: u64) -> Result<Reply, Error>;
    /// [`Participant::exiting`]: the entry returned `value`.
    fn exiting(&mut self, value: u64) -> Result<Option<Reply>, Error>;
    fn write(&mut self, address: GuestVa, bytes: &[u8]) -> Result<(), Error>;
    /// Guest thread TLS loads at `tp + displacement` (#66 guest threads).
    fn read(&mut self, address: GuestVa, out: &mut [u8]) -> Result<(), Error>;
    fn claim_stack_frame(&self, address: GuestVa) -> Result<StackFrameClaim, Error>;
    fn exit(self: Box<Self>);
}
impl<P: MemoryPort> Safepoint for Participant<P> {
    fn native_profile(&self) -> Result<(), Error> {
        if self.cpu_topology().is_some() {
            Err(Error::UnsupportedProfile)
        } else {
            Ok(())
        }
    }
    fn stop_flag(&self) -> &AtomicBool {
        &self.inner.stop
    }
    fn safepoint(&mut self) -> Result<(), Error> {
        Participant::safepoint(self)
    }
    fn call(&mut self, request: Request) -> Result<Reply, Error> {
        Participant::call(self, request)
    }
    fn returned(&mut self, rax: u64) -> Result<Reply, Error> {
        Participant::returned(self, rax)
    }
    fn exiting(&mut self, value: u64) -> Result<Option<Reply>, Error> {
        Participant::exiting(self, value)
    }
    fn write(&mut self, address: GuestVa, bytes: &[u8]) -> Result<(), Error> {
        Participant::write(self, address, bytes)
    }
    fn read(&mut self, address: GuestVa, out: &mut [u8]) -> Result<(), Error> {
        Participant::read(self, address, out)
    }
    fn claim_stack_frame(&self, address: GuestVa) -> Result<StackFrameClaim, Error> {
        Participant::claim_stack_frame(self, address)
    }
    fn exit(self: Box<Self>) {
        Participant::exit(*self)
    }
}

/// A phase operation recorded by the model port.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Prepare,
    Begin,
    Seal,
    Lend,
    Release,
    Resume,
    Close,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PortOp {
    pub operation: Operation,
    /// The epoch or space identity the call named (0 for prepare).
    pub identity: u64,
    pub result: Result<(), Error>,
}

struct Held {
    backing: BackingId,
    info: MappingInfo,
    lease: CpuLease,
}

enum PortState {
    Idle,
    Frozen {
        space: MappingSnapshot,
    },
    Active {
        space: MappingSnapshot,
        epoch: u64,
        held: Vec<Held>,
    },
    Sealed {
        space: MappingSnapshot,
        epoch: u64,
        lent: bool,
    },
    Closed,
}

/// Checked-translated model of the #64 provider over real `nw-memory`
/// ownership. A CPU epoch holds one nonblocking lease per accessible backing
/// (exclusive if any alias is writable), so ordinary checked access by anyone
/// else is Busy until the epoch is sealed. Guest accesses must stay inside one
/// mapping and inside the window of the alias whose lease is held; other
/// forms are [`Error::UnsupportedProfile`]. Not native evidence.
pub struct ModelPort {
    memory: Memory,
    state: PortState,
    next_epoch: u64,
    log: Vec<PortOp>,
    log_overflow: bool,
}
impl ModelPort {
    pub fn new(memory: Memory) -> Self {
        Self {
            memory,
            state: PortState::Idle,
            next_epoch: 1,
            log: Vec::new(),
            log_overflow: false,
        }
    }
    pub fn log(&self) -> &[PortOp] {
        &self.log
    }
    pub fn log_overflow(&self) -> bool {
        self.log_overflow
    }
    fn record<T>(&mut self, operation: Operation, identity: u64, result: &Result<T, Error>) {
        if self.log.len() == MAX_LOG {
            self.log_overflow = true;
            return;
        }
        self.log.push(PortOp {
            operation,
            identity,
            result: result.as_ref().map(|_| ()).map_err(|e| *e),
        });
    }
    fn fresh_epoch(&mut self) -> Result<u64, Error> {
        let epoch = self.next_epoch;
        self.next_epoch = epoch.checked_add(1).ok_or(Error::Limit)?;
        Ok(epoch)
    }

    /// One lease per backing that has an accessible alias, preferring a
    /// writable alias. All or nothing; never waits. O(M log B).
    fn acquire(memory: &Memory, space: &MappingSnapshot) -> Result<Vec<Held>, Error> {
        let mut chosen: BTreeMap<BackingId, MappingInfo> = BTreeMap::new();
        for info in space.entries() {
            if info.protection == Protection::None {
                continue;
            }
            let entry = chosen.entry(info.backing).or_insert(*info);
            if info.protection == Protection::ReadWrite && entry.protection != Protection::ReadWrite
            {
                *entry = *info;
            }
        }
        let mut held = Vec::with_capacity(chosen.len());
        for (backing, info) in chosen {
            let lease = if info.protection == Protection::ReadWrite {
                memory.try_lease(info.mapping)?
            } else {
                memory.try_lease_read(info.mapping)?
            };
            held.push(Held {
                backing,
                info,
                lease,
            });
        }
        Ok(held)
    }

    /// The index of the frozen mapping that contains `address`. O(log M).
    fn containing(space: &MappingSnapshot, address: GuestVa) -> Result<usize, Error> {
        let entries = space.entries();
        let index = entries
            .partition_point(|e| e.mapping.range().start() <= address)
            .checked_sub(1)
            .ok_or(Error::Memory(MemoryError::OutOfBounds))?;
        let range = entries[index].mapping.range();
        if address.0 - range.start().0 >= range.len() {
            return Err(Error::Memory(MemoryError::OutOfBounds));
        }
        Ok(index)
    }

    fn permits(info: &MappingInfo, write: bool) -> Result<(), Error> {
        match info.protection {
            Protection::ReadWrite => Ok(()),
            Protection::Read if !write => Ok(()),
            _ => Err(Error::Memory(MemoryError::Permission)),
        }
    }

    /// Resolves a guest access in a CPU epoch to a held lease and the address
    /// inside its mapping. O(log M + log B).
    fn locate(
        space: &MappingSnapshot,
        held: &[Held],
        address: GuestVa,
        len: usize,
        write: bool,
    ) -> Result<(usize, GuestVa), Error> {
        let len = ByteRange::new(address, len as u64)?.len();
        let info = &space.entries()[Self::containing(space, address)?];
        let range = info.mapping.range();
        let within = address.0 - range.start().0;
        if len > range.len() - within {
            return Err(Error::UnsupportedProfile); // cross-mapping access
        }
        Self::permits(info, write)?;
        let offset = info.offset as u64 + within;
        let h = held
            .binary_search_by_key(&info.backing, |h| h.backing)
            .map_err(|_| Error::Memory(MemoryError::Permission))?;
        let base = held[h].info.offset as u64;
        let window = held[h].info.mapping.range();
        if offset < base || len > window.len() || offset - base > window.len() - len {
            return Err(Error::UnsupportedProfile); // alias window not held
        }
        Ok((h, GuestVa(window.start().0 + (offset - base))))
    }

    /// Checks a service copy against the frozen space as ordinary checked
    /// copies do: every byte mapped, contiguous across mappings and
    /// permitted. O(log M + k) for k mappings crossed.
    fn span(
        space: &MappingSnapshot,
        address: GuestVa,
        len: usize,
        write: bool,
    ) -> Result<(), Error> {
        Ok(space.check_access(address, len, write)?)
    }

    /// Validates an access in the current phase: in a CPU epoch, the held
    /// lease index and address to use; while lent, `None` (ordinary copies).
    fn resolve(
        &self,
        epoch: u64,
        address: GuestVa,
        len: usize,
        write: bool,
    ) -> Result<Option<(usize, GuestVa)>, Error> {
        match &self.state {
            PortState::Active {
                space,
                epoch: current,
                held,
            } => {
                if *current != epoch {
                    return Err(Error::StaleCapability);
                }
                Self::locate(space, held, address, len, write).map(Some)
            }
            PortState::Sealed {
                space,
                epoch: current,
                lent: true,
            } => {
                if *current != epoch {
                    return Err(Error::StaleCapability);
                }
                Self::span(space, address, len, write).map(|()| None)
            }
            PortState::Closed => Err(Error::Closed),
            _ => Err(Error::OutOfOrder),
        }
    }

    fn access(
        &mut self,
        epoch: u64,
        address: GuestVa,
        len: usize,
        write: bool,
        copy: impl FnOnce(&Memory, Option<(&mut CpuLease, GuestVa)>) -> Result<(), MemoryError>,
    ) -> Result<(), Error> {
        let target = self.resolve(epoch, address, len, write)?;
        let lease = match (&mut self.state, target) {
            (PortState::Active { held, .. }, Some((h, at))) => Some((&mut held[h].lease, at)),
            _ => None,
        };
        Ok(copy(&self.memory, lease)?)
    }
}

impl MemoryPort for ModelPort {
    fn check_memory(&self, memory: &Memory) -> Result<(), Error> {
        if self.memory.same_address_space(memory) {
            Ok(())
        } else {
            Err(Error::StaleCapability)
        }
    }
    fn kind(&self) -> PortKind {
        PortKind::Model
    }
    fn prepare_address_space(&mut self, mode: AddressMode) -> Result<u64, Error> {
        let result = match self.state {
            PortState::Idle if mode != AddressMode::CheckedTranslated => {
                Err(Error::UnsupportedProfile)
            }
            PortState::Idle => self
                .memory
                .snapshot_mappings(MAX_MAPPINGS)
                .map_err(Error::from)
                .map(|space| {
                    let identity = space.version();
                    self.state = PortState::Frozen { space };
                    identity
                }),
            PortState::Closed => Err(Error::Closed),
            _ => Err(Error::OutOfOrder),
        };
        self.record(Operation::Prepare, 0, &result);
        result
    }
    fn begin_cpu_epoch(&mut self, space: u64) -> Result<u64, Error> {
        let result = match &self.state {
            PortState::Frozen { space: frozen } if frozen.version() != space => {
                Err(Error::StaleCapability)
            }
            PortState::Frozen { space: frozen } => Self::acquire(&self.memory, frozen),
            PortState::Closed => Err(Error::Closed),
            _ => Err(Error::OutOfOrder),
        }
        .and_then(|held| Ok((held, self.fresh_epoch()?)));
        let result = result.map(|(held, epoch)| {
            let PortState::Frozen { space } = std::mem::replace(&mut self.state, PortState::Idle)
            else {
                unreachable!("checked above")
            };
            self.state = PortState::Active { space, epoch, held };
            epoch
        });
        self.record(Operation::Begin, space, &result);
        result
    }
    fn read(&mut self, epoch: u64, address: GuestVa, out: &mut [u8]) -> Result<(), Error> {
        let len = out.len();
        self.access(epoch, address, len, false, |memory, lease| match lease {
            Some((lease, at)) => lease.read(at, out),
            None => memory.read_exact(address, out),
        })
    }
    fn write(&mut self, epoch: u64, address: GuestVa, bytes: &[u8]) -> Result<(), Error> {
        self.access(
            epoch,
            address,
            bytes.len(),
            true,
            |memory, lease| match lease {
                Some((lease, at)) => lease.write(at, bytes),
                None => memory.write_exact(address, bytes),
            },
        )
    }
    fn check(&self, epoch: u64, address: GuestVa, len: usize, write: bool) -> Result<(), Error> {
        self.resolve(epoch, address, len, write).map(|_| ())
    }
    fn ranges_overlap(&self, epoch: u64, a: ByteRange, b: ByteRange) -> Result<bool, Error> {
        self.resolve(
            epoch,
            a.start(),
            usize::try_from(a.len()).map_err(|_| Error::Limit)?,
            false,
        )?;
        self.resolve(
            epoch,
            b.start(),
            usize::try_from(b.len()).map_err(|_| Error::Limit)?,
            false,
        )?;
        let space = match &self.state {
            PortState::Active { space, .. } | PortState::Sealed { space, .. } => space,
            _ => return Err(Error::OutOfOrder),
        };
        Ok(space.overlaps(a, b)?)
    }
    fn range_has_aliases(&self, epoch: u64, range: ByteRange) -> Result<bool, Error> {
        self.resolve(
            epoch,
            range.start(),
            usize::try_from(range.len()).map_err(|_| Error::Limit)?,
            false,
        )?;
        let space = match &self.state {
            PortState::Active { space, .. } | PortState::Sealed { space, .. } => space,
            _ => return Err(Error::OutOfOrder),
        };
        Ok(space.range_has_aliases(range)?)
    }
    fn copy_backwards(&self, epoch: u64, src: ByteRange, dst: ByteRange) -> Result<bool, Error> {
        let space = match &self.state {
            PortState::Sealed {
                space,
                epoch: current,
                lent: true,
            } => {
                if *current != epoch {
                    return Err(Error::StaleCapability);
                }
                space
            }
            PortState::Closed => return Err(Error::Closed),
            _ => return Err(Error::OutOfOrder),
        };
        space
            .copy_backwards(src, dst)?
            .ok_or(Error::UnsupportedProfile)
    }
    fn claim_stack_frame(&self, epoch: u64, address: GuestVa) -> Result<StackFrameClaim, Error> {
        self.resolve(epoch, address, 16, true)?;
        let PortState::Active { space, .. } = &self.state else {
            return Err(Error::OutOfOrder);
        };
        let info = &space.entries()[Self::containing(space, address)?];
        let offset = info.offset as u64 + (address.0 - info.mapping.range().start().0);
        StackFrameClaim::new(info.backing, offset)
    }
    fn seal_cpu_epoch(&mut self, quiesced: &QuiescedEpoch) -> Result<Vec<(BackingId, u64)>, Error> {
        let result = match &self.state {
            PortState::Active { epoch, .. } if *epoch != quiesced.epoch => {
                Err(Error::StaleCapability)
            }
            PortState::Active { held, .. } => held
                .iter()
                .filter(|h| h.info.protection == Protection::ReadWrite)
                .map(|h| h.lease.backing_version().map_err(Error::from))
                .collect(),
            PortState::Closed => Err(Error::Closed),
            _ => Err(Error::OutOfOrder),
        };
        if result.is_ok() {
            let PortState::Active { space, epoch, held } =
                std::mem::replace(&mut self.state, PortState::Idle)
            else {
                unreachable!("checked above")
            };
            drop(held);
            self.state = PortState::Sealed {
                space,
                epoch,
                lent: false,
            };
        }
        self.record(Operation::Seal, quiesced.epoch, &result);
        result
    }
    fn lend_service_access(&mut self, epoch: u64) -> Result<(), Error> {
        let result = self.set_lent(epoch, false, true);
        self.record(Operation::Lend, epoch, &result);
        result
    }
    fn release_service_access(&mut self, epoch: u64) -> Result<(), Error> {
        let result = self.set_lent(epoch, true, false);
        self.record(Operation::Release, epoch, &result);
        result
    }
    fn resume_cpu_epoch(&mut self, epoch: u64) -> Result<u64, Error> {
        let result = match &self.state {
            PortState::Sealed {
                epoch: current,
                lent: false,
                ..
            } if *current != epoch => Err(Error::StaleCapability),
            PortState::Sealed {
                space, lent: false, ..
            } => Self::acquire(&self.memory, space),
            PortState::Closed => Err(Error::Closed),
            _ => Err(Error::OutOfOrder),
        }
        .and_then(|held| Ok((held, self.fresh_epoch()?)));
        let result = result.map(|(held, epoch)| {
            let PortState::Sealed { space, .. } =
                std::mem::replace(&mut self.state, PortState::Idle)
            else {
                unreachable!("checked above")
            };
            self.state = PortState::Active { space, epoch, held };
            epoch
        });
        self.record(Operation::Resume, epoch, &result);
        result
    }
    fn close(&mut self, epoch: u64) -> Result<(), Error> {
        let result = match &self.state {
            PortState::Sealed {
                epoch: current,
                lent: false,
                ..
            } if *current != epoch => Err(Error::StaleCapability),
            PortState::Sealed { lent: false, .. } => Ok(()),
            PortState::Closed => Err(Error::Closed),
            _ => Err(Error::OutOfOrder),
        };
        if result.is_ok() {
            self.state = PortState::Closed;
        }
        self.record(Operation::Close, epoch, &result);
        result
    }
}
impl ModelPort {
    fn set_lent(&mut self, epoch: u64, from: bool, to: bool) -> Result<(), Error> {
        match &mut self.state {
            PortState::Sealed {
                epoch: current,
                lent,
                ..
            } if *lent == from => {
                if *current != epoch {
                    return Err(Error::StaleCapability);
                }
                *lent = to;
                Ok(())
            }
            PortState::Closed => Err(Error::Closed),
            _ => Err(Error::OutOfOrder),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_memory::Backend;

    fn memory() -> Memory {
        let memory = Memory::with_backend(1 << 16, Backend::Model);
        let backing = memory.allocate(4096).unwrap();
        let range = ByteRange::new(GuestVa(0x1000), 4096).unwrap();
        memory
            .map(range, backing, 0, Protection::ReadWrite)
            .unwrap();
        memory
    }
    fn quiesced(epoch: u64) -> QuiescedEpoch {
        QuiescedEpoch { epoch, roster: 0 }
    }

    #[test]
    fn port_rejects_out_of_order_stale_and_duplicate_operations() {
        let mut port = ModelPort::new(memory());
        assert_eq!(
            port.prepare_address_space(AddressMode::ExactNative),
            Err(Error::UnsupportedProfile)
        );
        assert_eq!(port.begin_cpu_epoch(0), Err(Error::OutOfOrder));
        assert_eq!(port.seal_cpu_epoch(&quiesced(1)), Err(Error::OutOfOrder));
        let space = port
            .prepare_address_space(AddressMode::CheckedTranslated)
            .unwrap();
        assert_eq!(
            port.prepare_address_space(AddressMode::CheckedTranslated),
            Err(Error::OutOfOrder)
        );
        assert_eq!(port.begin_cpu_epoch(space + 1), Err(Error::StaleCapability));
        let epoch = port.begin_cpu_epoch(space).unwrap();
        assert_eq!(port.begin_cpu_epoch(space), Err(Error::OutOfOrder));
        assert_eq!(port.lend_service_access(epoch), Err(Error::OutOfOrder));
        assert_eq!(
            port.write(epoch + 1, GuestVa(0x1000), &[1]),
            Err(Error::StaleCapability)
        );
        port.write(epoch, GuestVa(0x1000), &[1]).unwrap();
        assert_eq!(
            port.seal_cpu_epoch(&quiesced(epoch + 1)),
            Err(Error::StaleCapability)
        );
        let versions = port.seal_cpu_epoch(&quiesced(epoch)).unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(
            port.seal_cpu_epoch(&quiesced(epoch)),
            Err(Error::OutOfOrder)
        );
        // Sealed but not lent: no access at all.
        assert_eq!(
            port.read(epoch, GuestVa(0x1000), &mut [0]),
            Err(Error::OutOfOrder)
        );
        assert_eq!(port.release_service_access(epoch), Err(Error::OutOfOrder));
        assert_eq!(
            port.lend_service_access(epoch + 1),
            Err(Error::StaleCapability)
        );
        port.lend_service_access(epoch).unwrap();
        assert_eq!(port.lend_service_access(epoch), Err(Error::OutOfOrder));
        assert_eq!(port.resume_cpu_epoch(epoch), Err(Error::OutOfOrder));
        assert_eq!(port.close(epoch), Err(Error::OutOfOrder));
        port.release_service_access(epoch).unwrap();
        assert_eq!(port.close(epoch + 1), Err(Error::StaleCapability));
        port.close(epoch).unwrap();
        assert_eq!(port.close(epoch), Err(Error::Closed));
        assert_eq!(
            port.read(epoch, GuestVa(0x1000), &mut [0]),
            Err(Error::Closed)
        );
        let operations: Vec<_> = port
            .log()
            .iter()
            .filter(|op| op.result.is_ok())
            .map(|op| op.operation)
            .collect();
        assert_eq!(
            operations,
            [
                Operation::Prepare,
                Operation::Begin,
                Operation::Seal,
                Operation::Lend,
                Operation::Release,
                Operation::Close
            ]
        );
        assert!(!port.log_overflow());
    }

    #[test]
    fn epoch_access_is_checked_against_the_frozen_aliases() {
        let memory = Memory::with_backend(1 << 16, Backend::Model);
        let backing = memory.allocate(8192).unwrap();
        let other = memory.allocate(4096).unwrap();
        let map = |start, offset, size, protection| {
            let range = ByteRange::new(GuestVa(start), size).unwrap();
            memory.map(range, backing, offset, protection).unwrap();
        };
        map(0x1000, 0, 4096, Protection::ReadWrite); // leased alias window
        map(0x2000, 0, 4096, Protection::Read); // same window, read-only
        map(0x3000, 4096, 4096, Protection::ReadWrite); // window not leased
        let range = ByteRange::new(GuestVa(0x4000), 4096).unwrap();
        memory.map(range, other, 0, Protection::ReadWrite).unwrap();
        let mut port = ModelPort::new(memory.clone());
        let space = port
            .prepare_address_space(AddressMode::CheckedTranslated)
            .unwrap();
        let epoch = port.begin_cpu_epoch(space).unwrap();
        port.write(epoch, GuestVa(0x1008), &[7, 8]).unwrap();
        let mut out = [0; 2];
        port.read(epoch, GuestVa(0x2008), &mut out).unwrap();
        assert_eq!(out, [7, 8]); // alias B observes alias A's write
        assert_eq!(
            port.write(epoch, GuestVa(0x2008), &[1]),
            Err(Error::Memory(MemoryError::Permission))
        );
        assert_eq!(
            port.read(epoch, GuestVa(0x3000), &mut out),
            Err(Error::UnsupportedProfile)
        );
        assert_eq!(
            port.read(epoch, GuestVa(0x4fff), &mut out),
            Err(Error::UnsupportedProfile) // crosses the end of its mapping
        );
        assert_eq!(
            port.read(epoch, GuestVa(0x0fff), &mut out),
            Err(Error::Memory(MemoryError::OutOfBounds))
        );
        assert_eq!(
            port.read(epoch, GuestVa(0x9000), &mut out),
            Err(Error::Memory(MemoryError::OutOfBounds))
        );
        assert_eq!(
            port.read(epoch, GuestVa(0x1000), &mut []),
            Err(Error::Memory(MemoryError::EmptyRange))
        );
        // Ownership is real: ordinary checked access by others is Busy.
        assert_eq!(
            memory.write_exact(GuestVa(0x4000), &[1]),
            Err(MemoryError::Busy)
        );
        let versions = port.seal_cpu_epoch(&quiesced(epoch)).unwrap();
        assert_eq!(versions.len(), 2);
        memory.write_exact(GuestVa(0x4000), &[1]).unwrap();
    }

    #[test]
    fn an_access_larger_than_the_leased_window_is_unsupported_not_a_panic() {
        let memory = Memory::with_backend(1 << 16, Backend::Model);
        let backing = memory.allocate(8192).unwrap();
        let map = |start, size, protection| {
            let range = ByteRange::new(GuestVa(start), size).unwrap();
            memory.map(range, backing, 0, protection).unwrap();
        };
        map(0x10000, 4096, Protection::ReadWrite); // the leased window
        map(0x20000, 8192, Protection::Read);
        let mut port = ModelPort::new(memory.clone());
        let space = port
            .prepare_address_space(AddressMode::CheckedTranslated)
            .unwrap();
        let epoch = port.begin_cpu_epoch(space).unwrap();
        let mut out = vec![0; 5000];
        assert_eq!(
            port.read(epoch, GuestVa(0x20000), &mut out),
            Err(Error::UnsupportedProfile)
        );
        port.read(epoch, GuestVa(0x20000), &mut out[..4096])
            .unwrap();
    }

    #[test]
    fn begin_is_all_or_nothing_and_resume_busy_keeps_the_seal() {
        let memory = memory();
        let other = memory.allocate(4096).unwrap();
        let range = ByteRange::new(GuestVa(0x8000), 4096).unwrap();
        let mapping = memory.map(range, other, 0, Protection::ReadWrite).unwrap();
        let held = memory.try_lease_read(mapping).unwrap();
        let mut port = ModelPort::new(memory.clone());
        let space = port
            .prepare_address_space(AddressMode::CheckedTranslated)
            .unwrap();
        assert_eq!(
            port.begin_cpu_epoch(space),
            Err(Error::Memory(MemoryError::Busy))
        );
        // The first backing's lease was released with the failed attempt.
        memory.write_exact(GuestVa(0x1000), &[1]).unwrap();
        drop(held);
        let epoch = port.begin_cpu_epoch(space).unwrap();
        port.seal_cpu_epoch(&quiesced(epoch)).unwrap();
        let held = memory.try_lease_read(mapping).unwrap();
        assert_eq!(
            port.resume_cpu_epoch(epoch),
            Err(Error::Memory(MemoryError::Busy))
        );
        drop(held);
        let next = port.resume_cpu_epoch(epoch).unwrap();
        assert_ne!(next, epoch);
        assert_eq!(port.resume_cpu_epoch(epoch), Err(Error::OutOfOrder));
    }

    #[test]
    fn check_matches_the_copy_rules_of_each_phase_without_copying() {
        let memory = Memory::with_backend(1 << 16, Backend::Model);
        let backing = memory.allocate(8192).unwrap();
        let map = |start, offset, protection| {
            let range = ByteRange::new(GuestVa(start), 4096).unwrap();
            memory.map(range, backing, offset, protection).unwrap();
        };
        map(0x1000, 0, Protection::ReadWrite);
        map(0x2000, 4096, Protection::ReadWrite); // adjacent, window not leased
        map(0x3000, 0, Protection::Read);
        map(0x5000, 0, Protection::ReadWrite); // after a hole
        let mut port = ModelPort::new(memory.clone());
        let space = port
            .prepare_address_space(AddressMode::CheckedTranslated)
            .unwrap();
        assert_eq!(
            port.check(0, GuestVa(0x1000), 8, false),
            Err(Error::OutOfOrder)
        );
        let epoch = port.begin_cpu_epoch(space).unwrap();
        let check =
            |port: &ModelPort, epoch, at, len, write| port.check(epoch, GuestVa(at), len, write);
        // Epoch: the same answers as `locate`, for reads and writes.
        assert_eq!(check(&port, epoch, 0x1ff8, 8, true), Ok(()));
        assert_eq!(
            check(&port, epoch + 1, 0x1000, 8, true),
            Err(Error::StaleCapability)
        );
        assert_eq!(
            check(&port, epoch, 0x1ffc, 8, false),
            Err(Error::UnsupportedProfile)
        );
        assert_eq!(
            check(&port, epoch, 0x2000, 8, false),
            Err(Error::UnsupportedProfile)
        );
        assert_eq!(check(&port, epoch, 0x3000, 8, false), Ok(()));
        assert_eq!(
            check(&port, epoch, 0x3000, 8, true),
            Err(Error::Memory(MemoryError::Permission))
        );
        assert_eq!(
            check(&port, epoch, 0x4000, 8, false),
            Err(Error::Memory(MemoryError::OutOfBounds))
        );
        assert_eq!(
            check(&port, epoch, 0x1000, 0, false),
            Err(Error::Memory(MemoryError::EmptyRange))
        );
        port.seal_cpu_epoch(&quiesced(epoch)).unwrap();
        port.lend_service_access(epoch).unwrap();
        // Lent: ordinary checked copies may cross adjacent mappings.
        assert_eq!(check(&port, epoch, 0x1ffc, 8, true), Ok(()));
        assert_eq!(check(&port, epoch, 0x1000, 0x2000, true), Ok(()));
        assert_eq!(
            check(&port, epoch, 0x2ffc, 8, true),
            Err(Error::Memory(MemoryError::Permission))
        );
        assert_eq!(check(&port, epoch, 0x2ffc, 8, false), Ok(()));
        assert_eq!(
            check(&port, epoch, 0x3ffc, 8, false),
            Err(Error::Memory(MemoryError::OutOfBounds)) // runs into the hole
        );
        assert_eq!(
            check(&port, epoch, 0x5ffc, 8, false),
            Err(Error::Memory(MemoryError::OutOfBounds)) // past the last mapping
        );
        assert_eq!(
            check(&port, epoch + 1, 0x1000, 8, false),
            Err(Error::StaleCapability)
        );
        // The copy agrees with every check above, and the check copied nothing.
        let mut out = [0; 8];
        assert_eq!(
            port.read(epoch, GuestVa(0x3ffc), &mut out),
            Err(Error::Memory(MemoryError::OutOfBounds))
        );
        assert_eq!(
            port.write(epoch, GuestVa(0x2ffc), &[1; 8]),
            Err(Error::Memory(MemoryError::Permission))
        );
        port.read(epoch, GuestVa(0x1ffc), &mut out).unwrap();
        assert_eq!(out, [0; 8]);
        port.release_service_access(epoch).unwrap();
        assert_eq!(
            check(&port, epoch, 0x1000, 8, false),
            Err(Error::OutOfOrder)
        );
        port.close(epoch).unwrap();
        assert_eq!(check(&port, epoch, 0x1000, 8, false), Err(Error::Closed));
    }

    #[test]
    fn a_blocked_participant_has_no_memory_access_and_is_not_running() {
        let coordinator =
            Coordinator::start(ModelPort::new(memory()), AddressMode::CheckedTranslated).unwrap();
        let mut participant = coordinator.enter().unwrap();
        participant.write(GuestVa(0x1000), &[1]).unwrap();
        // The state `resume` gives a participant answered with `block`. The
        // public API cannot reach it (`call` holds the participant), so set it.
        {
            let mut state = coordinator.inner.lock();
            state.slots[participant.slot] = Slot::Blocked { reply: None };
            state.running -= 1;
        }
        assert_eq!(
            participant.read(GuestVa(0x1000), &mut [0]),
            Err(Error::OutOfOrder)
        );
        assert_eq!(
            participant.write(GuestVa(0x1000), &[2]),
            Err(Error::OutOfOrder)
        );
        let quiesced = coordinator.quiesce(Duration::from_secs(10)).unwrap();
        assert_eq!(quiesced.roster(), 0);
        let sealed = coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
        coordinator.close(sealed).map_err(|e| e.1).unwrap();
        participant.exit();
        assert_eq!(coordinator.inner.lock().running, 0);
    }

    const LONG: Duration = Duration::from_secs(10);

    /// Wakes sent to and wait returns on each slot queue, then the driver's.
    fn wakes(c: &Coordinator<ModelPort>) -> Vec<(u64, u64)> {
        let inner = &c.inner;
        inner
            .slots
            .iter()
            .chain([&inner.driver])
            .map(|w| {
                (
                    w.value.load(Ordering::Acquire),
                    w.woken.load(Ordering::Acquire),
                )
            })
            .collect()
    }
    fn call(import: u32) -> Request {
        Request {
            import: ImportId(import),
            args: [import as u64; 6],
            rsp: GuestVa(0x1800),
        }
    }
    fn sealed_now(c: &Coordinator<ModelPort>) -> Sealed {
        let quiesced = c.quiesce(LONG).unwrap();
        c.seal(quiesced).map_err(|e| e.1).unwrap()
    }

    /// Slot 0 makes ROUNDS + 1 import calls while 63 participants stay
    /// blocked: each resume wakes slot 0 alone, never a blocked waiter; a
    /// notification wakes only the driver; a completion wakes only its own
    /// participant; cancellation wakes everyone.
    #[test]
    fn a_resume_wakes_only_the_participants_it_readmits() {
        const ROUNDS: u64 = 50;
        let coordinator = std::sync::Arc::new(
            Coordinator::start(ModelPort::new(memory()), AddressMode::CheckedTranslated).unwrap(),
        );
        let (exit, gate) = std::sync::mpsc::channel::<()>();
        // Admitted before any of them calls: a posted call closes admission.
        let mut caller = coordinator.enter().unwrap();
        let admitted: Vec<_> = (1..MAX_PARTICIPANTS)
            .map(|_| coordinator.enter().unwrap())
            .collect();
        let looping = std::thread::spawn(move || {
            for round in 0..=ROUNDS {
                let reply = caller.call(call(0)).unwrap();
                assert_eq!(reply, Reply::Return { rax: round, rdx: 0 });
            }
            gate.recv().unwrap();
            caller.exit();
        });
        let waiters: Vec<_> = admitted
            .into_iter()
            .map(|mut participant| {
                std::thread::spawn(move || {
                    let result = participant.call(call(1));
                    participant.exit();
                    result
                })
            })
            .collect();
        // Every participant has parked with its request.
        let mut sealed = sealed_now(&coordinator);
        assert_eq!(sealed.requests().count(), MAX_PARTICIPANTS);
        let mut tokens = Vec::new();
        for (id, request) in sealed.requests().collect::<Vec<_>>() {
            if request.import == ImportId(0) {
                let reply = Reply::Return { rax: 0, rdx: 0 };
                coordinator.respond(&mut sealed, id, reply).unwrap();
            } else {
                tokens.push(coordinator.block(&mut sealed, id).unwrap());
            }
        }
        let before = wakes(&coordinator);
        coordinator.resume(sealed).map_err(|e| e.1).unwrap();
        for round in 1..=ROUNDS {
            let mut sealed = sealed_now(&coordinator);
            let (id, _) = sealed.requests().next().unwrap();
            assert_eq!(id.index(), 0);
            let reply = Reply::Return { rax: round, rdx: 0 };
            coordinator.respond(&mut sealed, id, reply).unwrap();
            coordinator.resume(sealed).map_err(|e| e.1).unwrap();
        }
        let after = wakes(&coordinator);
        // One wake per resume for slot 0; per round the driver got the
        // quiesce's and slot 0's park wakes.
        assert_eq!(after[0].0 - before[0].0, ROUNDS + 1);
        assert_eq!(after[64].0 - before[64].0, 2 * ROUNDS);
        // Blocked waiters were never woken, nor did their waits return.
        for (slot, wakes) in after.iter().enumerate().take(MAX_PARTICIPANTS).skip(1) {
            assert_eq!(*wakes, (0, 0), "slot {slot}");
        }
        // A notification wakes the driver only.
        coordinator.notifier().notify();
        let notified = wakes(&coordinator);
        assert_eq!(notified[64].0, after[64].0 + 1);
        assert!(notified[..64].iter().zip(&after).all(|(n, a)| n.0 == a.0));
        assert_eq!(coordinator.wait_for_request(LONG), Ok(Wakeup::Notified));
        // A completion readmits (and wakes) its own participant alone.
        exit.send(()).unwrap();
        looping.join().unwrap();
        let mut sealed = sealed_now(&coordinator);
        let token = tokens.remove(4);
        let completed = token.participant().index();
        let reply = Reply::Return { rax: 7, rdx: 0 };
        coordinator.complete(&mut sealed, token, reply).unwrap();
        let before = wakes(&coordinator);
        coordinator.resume(sealed).map_err(|e| e.1).unwrap();
        let after = wakes(&coordinator);
        for (slot, (a, b)) in after.iter().zip(&before).take(MAX_PARTICIPANTS).enumerate() {
            assert_eq!(a.0 - b.0, u64::from(slot == completed), "slot {slot}");
        }
        let mut waiters = waiters;
        let done = waiters.remove(completed - 1).join().unwrap();
        assert_eq!(done, Ok(reply));
        // Cancellation wakes everyone; the blocked waiters see it.
        let before = wakes(&coordinator);
        coordinator.cancel();
        let after = wakes(&coordinator);
        // (Woken waiters that exit at once wake the driver again.)
        assert!(before[64].0 < after[64].0);
        assert!(before[..64].iter().zip(&after).all(|(b, a)| a.0 == b.0 + 1));
        for waiter in waiters {
            assert_eq!(waiter.join().unwrap(), Err(Error::Cancelled));
        }
        let sealed = sealed_now(&coordinator);
        coordinator.close(sealed).map_err(|e| e.1).unwrap();
        drop(tokens);
    }

    /// `Coordinator` is `Sync`: two host threads asleep in
    /// `wait_for_request` both wake when one participant parks.
    #[test]
    fn every_sleeping_driver_thread_wakes() {
        let coordinator = std::sync::Arc::new(
            Coordinator::start(ModelPort::new(memory()), AddressMode::CheckedTranslated).unwrap(),
        );
        let mut participant = coordinator.enter().unwrap();
        let waiters: Vec<_> = (0..2)
            .map(|_| {
                let coordinator = coordinator.clone();
                std::thread::spawn(move || {
                    let wakeup = coordinator.wait_for_request(LONG);
                    (wakeup, Instant::now())
                })
            })
            .collect();
        let deadline = Instant::now() + LONG;
        while coordinator.inner.lock().sleeping_driver.len() < 2 {
            assert!(Instant::now() < deadline, "the waiters never slept");
            std::thread::yield_now();
        }
        // Timed from the request, not from the waiter's start: getting both
        // waiters asleep can take a while under load, but a lost wake shows
        // as the full `LONG` deadline after the request.
        let requested = Instant::now();
        let caller = std::thread::spawn(move || {
            let result = participant.call(call(0));
            participant.exit();
            result
        });
        for waiter in waiters {
            let (wakeup, woke) = waiter.join().unwrap();
            assert_eq!(wakeup, Ok(Wakeup::Request));
            let took = woke.saturating_duration_since(requested);
            assert!(took < LONG / 2, "{took:?}");
        }
        let mut sealed = sealed_now(&coordinator);
        let (id, _) = sealed.requests().next().unwrap();
        let reply = Reply::Return { rax: 1, rdx: 0 };
        coordinator.respond(&mut sealed, id, reply).unwrap();
        coordinator.resume(sealed).map_err(|e| e.1).unwrap();
        assert_eq!(caller.join().unwrap(), Ok(reply));
        let sealed = sealed_now(&coordinator);
        coordinator.close(sealed).map_err(|e| e.1).unwrap();
    }

    /// A notification that lands before the driver waits, while it spins or
    /// while it is parked is never lost.
    #[test]
    fn notifications_racing_a_waiting_driver_are_never_lost() {
        const ROUNDS: u32 = 2000;
        const WAIT: Duration = Duration::from_secs(5);
        let coordinator =
            Coordinator::start(ModelPort::new(memory()), AddressMode::CheckedTranslated).unwrap();
        let notifier = coordinator.notifier();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let go = barrier.clone();
        let sender = std::thread::spawn(move || {
            for round in 0..ROUNDS {
                go.wait();
                // Lands before the wait, during its spin, or while it sleeps.
                for _ in 0..(round * 7919) % 4096 {
                    std::hint::spin_loop();
                }
                notifier.notify();
            }
        });
        for round in 0..ROUNDS {
            barrier.wait();
            let started = Instant::now();
            let wakeup = coordinator.wait_for_request(WAIT);
            assert_eq!(wakeup, Ok(Wakeup::Notified), "round {round}");
            // A lost wake still returns `Notified` at the deadline, because
            // the flag is read first: only the time shows it. Half the
            // deadline leaves room for scheduling delays on a loaded machine.
            let took = started.elapsed();
            assert!(took < WAIT / 2, "round {round}: {took:?}");
        }
        sender.join().unwrap();
    }
}
