use crate::audit::Site;
use crate::coordinator::{
    ImportId, MemoryPort, Participant, Reply, Request, Safepoint, StackFrameClaim,
};
use crate::tls::Entry;
use crate::{Error, Plan, native};
use nw_memory::{BackingId, ByteRange, GuestVa, Mapping, Memory, Protection};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering},
    },
};

/// Per-worker TLS pages live in windows of 64 pages, one per worker slot, in
/// the guest range [TLS_BASE, SERVICE). Several runtimes can share a Memory.
const TLS_BASE: u64 = 0x60000000;
const TLS_WINDOW_BYTES: u64 = 64 * 4096;
const TLS_WINDOWS: u64 = (crate::SERVICE.0 - TLS_BASE) / TLS_WINDOW_BYTES;

/// A flag that is always set. Poll cells point at it in diagnostic runs that
/// take every poll's slow path, and after a sticky error, so the next poll of
/// the run leaves the guest frame.
static SET: AtomicBool = AtomicBool::new(true);

/// What the inserted safepoint polls of one run consult.
enum Stop {
    /// The run's cancellation flag.
    Cancel,
    /// Every poll takes the slow path and continues (preservation checks).
    Forced,
    /// The coordinator's stop request and `Participant::safepoint`.
    Participant(Guest),
}

/// Where a run's TLS comes from.
#[derive(Clone, Copy)]
enum Source<'a> {
    /// The #17 fixture page, mapped per run and filled with this template.
    Fixture(&'a [u8]),
    /// A guest thread's own block and entry (#66).
    Thread(Entry),
}

/// What a run's FS-relative loads read.
#[derive(Clone, Copy)]
enum Tls {
    /// The fixture page's mapping; the virtual thread pointer is 64 bytes on.
    /// Loads go through this mapping's identity, so a stale or replaced
    /// mapping at the same address fails instead of being read.
    Fixture(Mapping),
    /// A guest thread pointer: loads read `tp + displacement` through the
    /// participant (checked, in its epoch).
    Thread(GuestVa),
}

/// The participant a run executes as. It exits on every path, including runs
/// that fail before entering guest code: no guest code runs once this is
/// dropped, so its stop is always proved and it is never left lost.
struct Guest {
    participant: Option<Box<dyn Safepoint>>,
    /// The guest RSP at every import entry of the run (entry RSP - 16): the
    /// guest frame's visible words are published there before each request.
    rsp: GuestVa,
    /// The run's claim on its stack, once taken.
    claim: Option<StackFrameClaim>,
}
impl Drop for Guest {
    fn drop(&mut self) {
        // The stack is free before the exit is visible, so a driver that
        // observes the exit can start the next run on it at once.
        drop(self.claim.take());
        if let Some(participant) = self.participant.take() {
            participant.exit();
        }
    }
}

pub struct Runtime {
    // Safety invariant: each `Code` holds a `Translation` from `audit` with
    // every import slot patched to `native::import_address()`, every TLS slot to
    // `native::tls_address()` and every poll slot to `native::poll_address()`,
    // as the `Translation` invariant requires.
    code: BTreeMap<GuestVa, native::Code>,
    // Safety invariant: maps each `code` key to that entry's `Code::address`.
    // Built once; each run shares it instead of rebuilding it.
    callbacks: Arc<BTreeMap<GuestVa, usize>>,
    /// The plan's import call sites, shared by every run.
    sites: Arc<[Site]>,
    // Keep source code/import slots pinned for the entire code-cache lifetime.
    plan: Option<Plan>,
    pending_tls: Mutex<BTreeMap<u32, TlsOwner>>,
    close_error: Option<Error>,
    slots: AtomicU64,
    /// The TLS window that last mapped; a hint, not a reservation.
    tls_window: AtomicU64,
    calls: Arc<AtomicU64>,
    polls: Arc<AtomicU64>,
}
struct TlsOwner {
    mapping: Option<Mapping>,
    backing: BackingId,
}
impl TlsOwner {
    fn release(&mut self, memory: &Memory) -> Result<(), Error> {
        if let Some(mapping) = self.mapping {
            match memory.unmap(mapping) {
                Ok(()) | Err(nw_memory::Error::StaleMapping) => self.mapping = None,
                Err(error) => return Err(error.into()),
            }
        }
        match memory.free(self.backing) {
            Ok(()) | Err(nw_memory::Error::UnknownBacking) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

struct State {
    memory: Memory,
    tls: Tls,
    // Safety invariant: every value is `Code::address` of a `Runtime::code`
    // entry, and that `Runtime` is borrowed for as long as this `State` is set.
    callbacks: Arc<BTreeMap<GuestVa, usize>>,
    sites: Arc<[Site]>,
    cancel: Arc<AtomicBool>,
    depth: usize,
    error: Option<Error>,
    calls: Arc<AtomicU64>,
    polls: Arc<AtomicU64>,
    participant: Option<Guest>,
    // The run's poll cell, passed to guest code as the seventh entry argument.
    // Safety invariant: it always holds the address of an `AtomicBool` that
    // stays live while this `State` is set: `SET`, the run's `cancel` (an
    // `Arc` this `State` owns) or the stop flag of `participant` (behind the
    // coordinator's `Arc`, which the participant owns). It is boxed, so its
    // address is stable, and only this worker thread stores to it.
    poll: Box<AtomicPtr<AtomicBool>>,
    /// The exit value of a [`Reply::Exit`] answer; the sticky error is then
    /// [`Error::Exited`] and the run returns `Ok` with this value.
    exited: Option<u64>,
}
thread_local! { static STATE: RefCell<Option<State>> = const { RefCell::new(None) }; }

/// Clears this thread's run state if a run on the calling thread unwinds
/// before taking it, so a later run on the same thread is not `Reentry`.
struct ClearState;
impl Drop for ClearState {
    fn drop(&mut self) {
        let _ = STATE.try_with(|cell| cell.try_borrow_mut().map(|mut state| state.take()));
    }
}

impl Runtime {
    pub fn new(mut plan: Plan) -> Result<Self, Error> {
        let mut code = BTreeMap::new();
        for (address, bytes) in plan.patched_code() {
            // Establishes the `code` invariant: audit exclusively owns the
            // encodings and patches only the fixed bridge addresses.
            let native = native::Code::new(bytes).map_err(|_| Error::Host)?;
            code.insert(address, native);
        }
        let callbacks = Arc::new(code.iter().map(|(&key, c)| (key, c.address())).collect());
        let sites = plan.sites().into();
        Ok(Self {
            code,
            callbacks,
            sites,
            plan: Some(plan),
            pending_tls: Mutex::new(BTreeMap::new()),
            close_error: None,
            slots: AtomicU64::new(0),
            tls_window: AtomicU64::new(0),
            calls: Arc::new(AtomicU64::new(0)),
            polls: Arc::new(AtomicU64::new(0)),
        })
    }
    pub fn import_calls(&self) -> u64 {
        self.calls.load(Ordering::Acquire)
    }
    /// Inserted polls that took their slow path (a stop flag was set).
    pub fn safepoint_polls(&self) -> u64 {
        self.polls.load(Ordering::Acquire)
    }
    /// Checks Windows nonvolatiles around the host call wrapper. Runs on a worker
    /// with the same TLS, import and cancellation context as [`Self::run`].
    pub fn check_host_preservation(&self, entry: GuestVa) -> Result<(), Error> {
        self.check(entry, [0; 6], &[], 0, Stop::Cancel)
    }
    /// Dedicated OS thread/guarded stack, canonical per-thread TLS, finite audited
    /// guest code and cooperative cancellation. A parent process must still enforce
    /// its own deadline; this function is not a general native-code sandbox.
    pub fn run(
        &self,
        entry: GuestVa,
        args: [u64; 6],
        template: &[u8],
        cancel: Arc<AtomicBool>,
    ) -> Result<u64, Error> {
        let source = Source::Fixture(template);
        self.run_checked(entry, args, source, cancel, None, Stop::Cancel)
    }
    /// The [`ImportId`] that requests of import calls through `slot` carry.
    /// O(log I) for I import slots.
    pub fn import_id(&self, slot: GuestVa) -> Option<ImportId> {
        self.plan.as_ref()?.import_id(slot)
    }
    /// Runs `entry` as the guest thread of `participant`. Inserted polls read
    /// the coordinator's stop request and call [`Participant::safepoint`]; an
    /// error there (cancelled, closed) leaves the guest code and is the result.
    ///
    /// Every import call is [`Participant::call`] with
    /// `Request { import, args, rsp }`: the call slot's [`ImportId`], the six
    /// argument registers and the guest RSP at import entry, `stack - 16`.
    /// `stack` is the guest entry RSP (8 mod 16), in a writable mapping of the
    /// participant's port that covers `[stack - 16, stack)`. In this fixture
    /// profile the guest frame itself lives on the worker's host stack, so
    /// before each request the run copies the frame's visible words there
    /// with [`Participant::write`]: `[rsp]` is the guest return address (the
    /// instruction after the call) and `[rsp + 8]` the seventh argument (the
    /// guest's stack slot). The copy is one-way: a service write to it is not
    /// seen by the guest. The reply's RAX and RDX are the guest's on return.
    /// An `Err` from the call or the copy ends the run with that error.
    /// A [`Reply::Callback`] runs its guest function on this thread, below
    /// the import's frames, and posts its RAX ([`Participant::returned`]);
    /// the answer continues the import (see `follow`). The callback's own
    /// imports write the same frame copy, so a service that needs the
    /// pending import's stack words reads them when first served. A run
    /// whose end was asked for ([`crate::coordinator::Coordinator::call_at_exit`])
    /// posts [`Participant::exiting`] after the entry returns and runs the
    /// callbacks of the answer before the participant exits.
    ///
    /// The frame's canonical backing bytes must not overlap any live native
    /// participant frame, including aliases and runs of other runtimes or
    /// coordinators. A conflict is [`Error::Stack`]. The port validates the
    /// writable range and claims it before the initial 16-byte write. The
    /// shared interval registry costs O(log R) time and O(R) total space for R
    /// live frames, with at most two neighboring interval comparisons. Separate
    /// memories may reuse a guest address. The claim is released before the
    /// participant exits, including failures before guest entry.
    /// A misaligned `stack` is [`Error::Stack`].
    pub fn run_participant<P: MemoryPort + 'static>(
        &self,
        entry: GuestVa,
        args: [u64; 6],
        template: &[u8],
        participant: Participant<P>,
        stack: GuestVa,
    ) -> Result<u64, Error> {
        let guest = self.guest(Box::new(participant), stack)?;
        let cancel = Arc::new(AtomicBool::new(false));
        self.run_checked(
            entry,
            args,
            Source::Fixture(template),
            cancel,
            None,
            Stop::Participant(guest),
        )
    }
    /// Runs a guest thread's prepared call entry as `participant`, like
    /// [`Self::run_participant`] with `entry.rsp` as the stack, but with the
    /// thread's own TLS: an FS-relative load reads `entry.tp + displacement`
    /// through [`Participant::read`] (a checked access in the participant's
    /// epoch) on every load: another participant can write a canonical TLS
    /// alias within the same epoch. No fixture TLS page is mapped. The
    /// native frame lives on the calling thread's host stack (the #17
    /// profile cannot execute on a guest-memory stack), and the run uses the
    /// calling thread itself unless it is already running guest code; the
    /// canonical guest stack holds the entry's return target at
    /// `[entry.rsp]` and the import frame copy below it. A clean native
    /// return is the guest's return only if [`Entry::is_return`] accepts the
    /// target read back from `[entry.rsp]`; see `returned` for why the stack
    /// is balanced by construction. Any other target is [`Error::Stack`]. A
    /// process entry (no return target) is [`Error::UnsupportedProfile`].
    /// The participant exits on every path. O(1) beyond
    /// [`Self::run_participant`]: one 8-byte read at return.
    pub fn run_entry<P: MemoryPort + 'static>(
        &self,
        entry: &Entry,
        participant: Participant<P>,
    ) -> Result<u64, Error> {
        self.run_thread(entry, Box::new(participant))
    }
    /// [`Self::run_entry`] for any participant view (a guest thread, whose
    /// exit also returns its pool slot).
    pub(crate) fn run_thread(
        &self,
        entry: &Entry,
        participant: Box<dyn Safepoint>,
    ) -> Result<u64, Error> {
        if entry.return_to.is_none() {
            participant.exit();
            return Err(Error::UnsupportedProfile);
        }
        let guest = self.guest(participant, entry.rsp)?;
        let cancel = Arc::new(AtomicBool::new(false));
        self.run_checked(
            entry.pc,
            entry.args,
            Source::Thread(*entry),
            cancel,
            None,
            Stop::Participant(guest),
        )
    }
    /// Checks and claims `stack` for one participant run. On failure the
    /// returned error drops the guest, which exits the participant.
    fn guest(&self, participant: Box<dyn Safepoint>, stack: GuestVa) -> Result<Guest, Error> {
        let rsp = stack.0.checked_sub(16).map(GuestVa);
        let mut guest = Guest {
            participant: Some(participant),
            rsp: rsp.unwrap_or(GuestVa(0)),
            claim: None,
        };
        if stack.0 % 16 != 8 || rsp.is_none() {
            return Err(Error::Stack);
        }
        if let Some(participant) = guest.participant.as_mut() {
            participant.native_profile()?;
            guest.claim = Some(participant.claim_stack_frame(guest.rsp)?);
            participant.write(guest.rsp, &[0; 16])?;
        }
        Ok(guest)
    }
    pub fn check_guest_preservation(&self, entry: GuestVa, callback: GuestVa) -> Result<(), Error> {
        self.check(entry, [2, 25, callback.0, 0, 0, 0], &[], 1, Stop::Cancel)
    }
    pub fn check_tls_preservation(&self, entry: GuestVa) -> Result<(), Error> {
        self.check(entry, [0; 6], &42u64.to_le_bytes(), 2, Stop::Cancel)
    }
    /// Runs the sentinel harness with every inserted poll taking its slow
    /// path, then its fast path: `flags` in modes 0 and 2 (host nonvolatiles,
    /// RDI, RSI, all XMM) and `arguments` in mode 0 (arguments 1 to 6, so RCX
    /// is 4). Each must return 42.
    pub fn check_poll_preservation(&self, flags: GuestVa, arguments: GuestVa) -> Result<(), Error> {
        for forced in [true, false] {
            let stop = || if forced { Stop::Forced } else { Stop::Cancel };
            self.check(flags, [0; 6], &[], 0, stop())?;
            self.check(flags, [0; 6], &[], 2, stop())?;
            self.check(arguments, [0; 6], &[], 0, stop())?;
        }
        Ok(())
    }
    /// Runs the sentinel harness in `mode` (see `native::sentinels`). Any
    /// service error or cancellation is reported before the sentinel result.
    fn check(
        &self,
        entry: GuestVa,
        args: [u64; 6],
        template: &[u8],
        mode: u64,
        stop: Stop,
    ) -> Result<(), Error> {
        let cancel = Arc::new(AtomicBool::new(false));
        let source = Source::Fixture(template);
        match self.run_checked(entry, args, source, cancel, Some(mode), stop)? {
            0 => Ok(()),
            _ => Err(Error::Host),
        }
    }
    /// `sentinels` is `None` for a plain call, or the sentinel harness mode.
    fn run_checked(
        &self,
        entry: GuestVa,
        args: [u64; 6],
        source: Source,
        cancel: Arc<AtomicBool>,
        sentinels: Option<u64>,
        stop: Stop,
    ) -> Result<u64, Error> {
        let memory = self.plan.as_ref().ok_or(Error::Closed)?.memory();
        let template = match source {
            Source::Fixture(template) if template.len() > 64 => return Err(Error::Limit),
            Source::Fixture(template) => template,
            Source::Thread(_) => &[],
        };
        let code = self.code.get(&entry).ok_or(Error::MissingFunction)?;
        // A guest thread brings its own TLS block: no fixture page or slot.
        if let Source::Thread(thread) = source {
            let tls = Tls::Thread(thread.tp);
            return self.execute(
                memory,
                code,
                args,
                tls,
                Some(thread),
                cancel,
                sentinels,
                stop,
            );
        }
        // Only fixture runs take a worker slot, so only they first retry
        // retained TLS cleanup.
        self.collect_tls()?;
        let old = self
            .slots
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |bits| {
                if bits == u64::MAX {
                    None
                } else {
                    Some(bits | (1 << bits.trailing_ones()))
                }
            })
            .map_err(|_| Error::Limit)?;
        let slot = old.trailing_ones();
        struct Slot<'a>(&'a AtomicU64, u32, bool);
        impl Drop for Slot<'_> {
            fn drop(&mut self) {
                if self.2 {
                    self.0.fetch_and(!(1 << self.1), Ordering::Release);
                }
            }
        }
        let mut slot_owner = Slot(&self.slots, slot, true);
        let backing = memory.allocate(64)?;
        // Map this slot's page in the first TLS window, starting from the last
        // one that worked, that no other mapping of this Memory overlaps.
        // Memory::map checks overlap atomically, so it is the allocator.
        let first = self.tls_window.load(Ordering::Relaxed);
        let mut mapped = Err(Error::Memory(nw_memory::Error::Overlap));
        for step in 0..TLS_WINDOWS {
            let window = (first + step) % TLS_WINDOWS;
            let tls = GuestVa(TLS_BASE + window * TLS_WINDOW_BYTES + u64::from(slot) * 4096);
            match ByteRange::new(tls, 64)
                .and_then(|range| memory.map(range, backing, 0, Protection::ReadWrite))
            {
                Ok(mapping) => {
                    self.tls_window.store(window, Ordering::Relaxed);
                    mapped = Ok((tls, mapping));
                    break;
                }
                Err(nw_memory::Error::Overlap) => {}
                Err(error) => {
                    mapped = Err(error.into());
                    break;
                }
            }
        }
        let (tls, mapping) = match mapped {
            Ok(mapped) => mapped,
            Err(error) => {
                memory.free(backing)?;
                return Err(error);
            }
        };
        let result = (|| {
            if !template.is_empty() {
                memory.try_lease(mapping)?.write(tls, template)?;
            }
            self.execute(
                memory,
                code,
                args,
                Tls::Fixture(mapping),
                None,
                cancel,
                sentinels,
                stop,
            )
        })();
        // Cleanup failures invalidate success. No source leases are dropped until
        // the worker and every synchronous callback has finished.
        let mut owner = TlsOwner {
            mapping: Some(mapping),
            backing,
        };
        if let Err(error) = owner.release(memory) {
            // Keep the worker slot reserved until both unmap and free succeed.
            self.pending_tls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(slot, owner);
            slot_owner.2 = false;
            return Err(error);
        }
        result
    }
    /// Runs translated `code` with the run state set: a guest thread on the
    /// calling thread (when it is not already running guest code), anything
    /// else on a scoped 1 MiB worker.
    /// `entry` is a guest thread's entry: its return target is checked at
    /// `[entry.rsp]` before the participant exits.
    #[allow(clippy::too_many_arguments)]
    fn execute(
        &self,
        memory: &Memory,
        code: &native::Code,
        args: [u64; 6],
        tls: Tls,
        entry: Option<Entry>,
        cancel: Arc<AtomicBool>,
        sentinels: Option<u64>,
        stop: Stop,
    ) -> Result<u64, Error> {
        let callbacks = self.callbacks.clone();
        let body = move || {
            if cancel.load(Ordering::Acquire) {
                return Err(Error::Cancelled);
            }
            STATE.with(|cell| {
                if cell.borrow().is_some() {
                    return Err(Error::Reentry);
                }
                let (participant, flag) = match stop {
                    Stop::Cancel => (None, Arc::as_ptr(&cancel)),
                    Stop::Forced => (None, &SET as *const AtomicBool),
                    Stop::Participant(guest) => {
                        let flag = guest
                            .participant
                            .as_ref()
                            .map(|p| p.stop_flag() as *const _);
                        (Some(guest), flag.ok_or(Error::Reentry)?)
                    }
                };
                let poll = Box::new(AtomicPtr::new(flag.cast_mut()));
                // The boxed cell's address; moving the box into the
                // state does not move the cell.
                let poll_cell = &*poll as *const AtomicPtr<AtomicBool> as u64;
                *cell.borrow_mut() = Some(State {
                    memory: memory.clone(),
                    tls,
                    callbacks,
                    sites: self.sites.clone(),
                    cancel,
                    depth: 0,
                    error: None,
                    calls: self.calls.clone(),
                    polls: self.polls.clone(),
                    participant,
                    poll,
                    exited: None,
                });
                // SAFETY: `invoke` and `sentinels` need `code.address()`
                // to be a `Code` holding a patched translation that stays
                // live until the call returns. `code` is a `self.code`
                // entry, so the `code` invariant gives the first part.
                // `self` is borrowed until this call returns (inline)
                // or this scoped thread is joined, and closing a `Code`
                // needs the `Runtime` by value.
                // They also need `poll_cell` to be a poll cell live until the
                // call returns: it is `State::poll`, whose invariant
                // holds while `State` is set, and only the `take`
                // below, after the call, clears it.
                let value = unsafe {
                    match sentinels {
                        Some(mode) => native::sentinels(code.address(), args[2], mode, poll_cell),
                        None => native::invoke(code.address(), args, poll_cell),
                    }
                };
                // Exit callbacks run before the state is taken: their
                // imports, polls and TLS loads need it.
                let ended = end(value, entry);
                // Dropping the state exits the participant.
                let state = cell.borrow_mut().take().ok_or(Error::Reentry)?;
                match ended {
                    // A thread-exit answer ended the guest frames on
                    // purpose: there is no return target to check.
                    Err(Error::Exited) if !state.cancel.load(Ordering::Acquire) => {
                        state.exited.ok_or(Error::Host)
                    }
                    ended => ended,
                }
            })
        };
        // A guest thread runs on the calling thread unless that thread is
        // already running guest code: no extra worker per thread. Fixture
        // runs keep their dedicated worker (and its fixed stack size).
        if entry.is_some() && STATE.with(|cell| cell.borrow().is_none()) {
            let _clear = ClearState;
            return body();
        }
        std::thread::scope(|scope| {
            let worker = std::thread::Builder::new()
                .name("guest-fixture".into())
                .stack_size(1 << 20)
                .spawn_scoped(scope, body)
                .map_err(|_| Error::Thread)?;
            worker.join().map_err(|_| Error::Thread)?
        })
    }
    /// Retry completed workers' TLS cleanup. Busy keeps ownership and the slot;
    /// at most 64 owners can remain, and new work first retries this queue.
    pub fn collect_tls(&self) -> Result<(), Error> {
        let Some(plan) = &self.plan else {
            return Ok(());
        };
        let mut error = None;
        self.pending_tls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|&slot, owner| match owner.release(plan.memory()) {
                Ok(()) => {
                    self.slots.fetch_and(!(1 << slot), Ordering::Release);
                    false
                }
                Err(e) => {
                    error.get_or_insert(e);
                    true
                }
            });
        error.map_or(Ok(()), Err)
    }
    /// Busy/BackingInUse leaves this runtime intact: release external pins or aliases
    /// and retry.
    /// Dropping instead can retain TLS in shared Memory until Memory shutdown.
    /// Native close failure is terminal and remains an error on later calls.
    pub fn close(&mut self) -> Result<(), Error> {
        if let Some(error) = self.close_error {
            return Err(error);
        }
        self.collect_tls()?;
        self.callbacks = Arc::new(BTreeMap::new());
        for (_, code) in std::mem::take(&mut self.code) {
            if code.close().is_err() {
                self.close_error = Some(Error::Host);
            }
        }
        self.plan.take();
        self.close_error.map_or(Ok(()), Err)
    }
}

fn dispatch(operation: u64, x: u64, y: u64) -> Result<u64, Error> {
    // Release the TLS borrow before entering a native callback. Callback depth
    // limits recursion independently of input, including indirect service calls.
    if operation == 2 {
        let (address, poll) = STATE.with(|cell| {
            let mut state = cell.try_borrow_mut().map_err(|_| Error::Reentry)?;
            let state = state.as_mut().ok_or(Error::Reentry)?;
            // A sticky error (for example a failed TLS load) ends the run's
            // services: no import has effects after it.
            if let Some(error) = state.error {
                return Err(error);
            }
            if state.cancel.load(Ordering::Acquire) {
                return Err(Error::Cancelled);
            }
            if state.depth != 0 {
                return Err(Error::Reentry);
            }
            let address = *state
                .callbacks
                .get(&GuestVa(y))
                .ok_or(Error::MissingFunction)?;
            state.depth = 1;
            Ok((address, &*state.poll as *const AtomicPtr<AtomicBool> as u64))
        })?;
        // SAFETY: `invoke` needs `address` to be a `Code` holding a patched
        // translation that stays live until the call returns. `address` came
        // from `State::callbacks`, so by its invariant it is a `Runtime::code`
        // entry of a `Runtime` borrowed while `State` is set. `State` is set
        // here: it was read above and only the outer `run_checked` call, which
        // is still waiting for this call, clears it. For the same reason
        // `poll`, the address of `State::poll`, is a live poll cell.
        let value = unsafe { native::invoke(address, [x, 0, 0, 0, 0, 0], poll) };
        STATE.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut() {
                state.depth = 0;
            }
        });
        return value.checked_add(10).ok_or(Error::Range);
    }
    STATE.with(|cell| {
        let mut state = cell.try_borrow_mut().map_err(|_| Error::Reentry)?;
        let state = state.as_mut().ok_or(Error::Reentry)?;
        if let Some(error) = state.error {
            return Err(error);
        }
        if state.cancel.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        let tls = match state.tls {
            Tls::Fixture(tls) => tls,
            Tls::Thread(tp) => return thread_tls(state, tp, operation, x),
        };
        let read = |address| {
            let mut bytes = [0; 8];
            state.memory.read_exact(address, &mut bytes)?;
            Ok::<_, Error>(u64::from_le_bytes(bytes))
        };
        let fixture_word = |offset| {
            let mut bytes = [0; 8];
            state
                .memory
                .try_lease_read(tls)?
                .read(GuestVa(tls.range().start().0 + offset), &mut bytes)?;
            Ok::<_, Error>(u64::from_le_bytes(bytes))
        };
        match operation {
            0 => fixture_word(0),
            1 => {
                let mut lease = state.memory.try_lease(tls)?;
                let mut bytes = [0; 8];
                lease.read(tls.range().start(), &mut bytes)?;
                let value = u64::from_le_bytes(bytes)
                    .checked_add(x)
                    .ok_or(Error::Range)?;
                lease.write(tls.range().start(), &value.to_le_bytes())?;
                Ok(value)
            }
            3 => {
                state.memory.write_exact(GuestVa(x), &y.to_le_bytes())?;
                read(GuestVa(x))
            }
            4 => read(GuestVa(x)),
            // Explicit diagnostic operations of the fixture ABI, never title imports.
            5 => panic!("authored import panic probe"),
            6 => {
                while !state.cancel.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(Error::Cancelled)
            }
            7 => fixture_word(8), // zero-fill evidence
            8 => {
                let offset = x as i64;
                if !(-64..=-8).contains(&offset) {
                    return Err(Error::Range);
                }
                fixture_word((offset + 64) as u64)
            }
            _ => Err(Error::MissingImport),
        }
    })
}

/// A guest thread's FS-relative load (operation 8, the only service a
/// guest-thread run reaches here: its imports are coordinator requests):
/// the 8-byte word at `tp + offset`. Every load reads through the participant:
/// checked writes through other aliases can occur inside the same CPU epoch.
/// O(log M + 8) per load with the canonical port.
fn thread_tls(state: &mut State, tp: GuestVa, operation: u64, offset: u64) -> Result<u64, Error> {
    let offset = offset as i64;
    if operation != 8 {
        return Err(Error::MissingImport);
    }
    if !(-64..=-8).contains(&offset) {
        return Err(Error::Range);
    }
    read_tls(state, tp, offset)
}
fn read_tls(state: &mut State, tp: GuestVa, offset: i64) -> Result<u64, Error> {
    let address = tp.0.checked_add_signed(offset).ok_or(Error::Range)?;
    let participant = state
        .participant
        .as_mut()
        .and_then(|guest| guest.participant.as_mut())
        .ok_or(Error::Reentry)?;
    let mut bytes = [0; 8];
    participant.read(GuestVa(address), &mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

/// Whether a guest thread's clean native return is its entry's return: the
/// target is the word at `[entry.rsp]` on the canonical guest stack, read
/// through the participant before it exits. A target other than the
/// entry's sentinel is [`Error::Stack`]. O(1).
///
/// The stack balance is not observed here: the guest's RSP is a host value
/// in this profile, and `audit` admits `RET` only at stack depth 0, so a
/// native return always leaves the guest stack where the entry put it. The
/// `rsp_after` passed is therefore `entry.rsp + 8` by that translator
/// invariant, and [`crate::tls::Error::UnbalancedReturn`] cannot arise on
/// this path; it stays in the call so a bridge that does observe RSP (#63's
/// derived-code dispatch) uses the same check.
fn returned(entry: &Entry, state: &mut State) -> Result<(), Error> {
    let participant = state
        .participant
        .as_mut()
        .and_then(|guest| guest.participant.as_mut())
        .ok_or(Error::Reentry)?;
    let mut bytes = [0; 8];
    participant.read(entry.rsp, &mut bytes)?;
    let target = GuestVa(u64::from_le_bytes(bytes));
    let after = entry.rsp.0.checked_add(8).ok_or(Error::Stack)?;
    match entry.is_return(target, GuestVa(after))? {
        true => Ok(()),
        false => Err(Error::Stack),
    }
}

// SAFETY: `no_mangle` needs the symbol to be unique in the linked artifact.
// `nw_exec_service` is defined only here; the workspace builds one `nw-exec`
// (a path dependency, never published), and no linked library uses the
// `nw_exec_` prefix. `nw_exec_tls_load` calls it with this SysV signature.
#[unsafe(no_mangle)]
extern "sysv64" fn nw_exec_service(operation: u64, x: u64, y: u64, _: u64, _: u64, _: u64) -> u64 {
    let result = std::panic::catch_unwind(|| {
        STATE.with(|cell| {
            if let Some(state) = cell.borrow().as_ref() {
                state.calls.fetch_add(1, Ordering::Release);
            }
        });
        dispatch(operation, x, y)
    })
    .unwrap_or(Err(Error::ImportPanic));
    match result {
        Ok(value) => value,
        Err(error) => {
            fail(error);
            0 // error is sticky and run returns Err, never a successful zero result
        }
    }
}

/// An import's guest-visible result. `repr(C)` with two `u64`s, so a SysV
/// return places it in RAX and RDX.
#[repr(C)]
struct Pair {
    rax: u64,
    rdx: u64,
}

/// An import call (`nw_exec_import_entry`). A fixture run serves it on this
/// thread (`dispatch`, which may call a guest callback); RDX is then 0. A
/// participant run posts it to the driver as a request and returns the
/// reply. O(1) on this side, with no allocation: one site-table index, one
/// 16-byte participant write and the participant's call (the coordinator's
/// costs, plus the wait while parked or blocked).
fn import(args: [u64; 6], stack: u64, site: u64) -> Result<(u64, u64), Error> {
    let reply = STATE.with(|cell| {
        let mut state = cell.try_borrow_mut().map_err(|_| Error::Reentry)?;
        let state = state.as_mut().ok_or(Error::Reentry)?;
        state.calls.fetch_add(1, Ordering::Release);
        let Some(guest) = state.participant.as_mut() else {
            return Ok(None);
        };
        // A sticky error ends the run's services: no request after it.
        if let Some(error) = state.error {
            return Err(error);
        }
        let site = *state.sites.get(site as usize).ok_or(Error::Host)?;
        let participant = guest.participant.as_mut().ok_or(Error::Reentry)?;
        let mut frame = [0; 16];
        frame[..8].copy_from_slice(&site.ret.0.to_le_bytes());
        frame[8..].copy_from_slice(&stack.to_le_bytes());
        participant.write(guest.rsp, &frame)?;
        let request = Request {
            import: site.import,
            args,
            rsp: guest.rsp,
        };
        let reply = participant.call(request);
        reply.map(Some)
    })?;
    // Outside the borrow: a fixture callback runs guest code, and so do the
    // callbacks a participant's reply asks for.
    let Some(reply) = reply else {
        return dispatch(args[0], args[1], args[2]).map(|rax| (rax, 0));
    };
    match follow(reply)? {
        Reply::Return { rax, rdx } => Ok((rax, rdx)),
        // The caller's thread ends: the sticky error leaves every guest
        // frame at the poll after this import, and the run reports the
        // value.
        Reply::Exit { value } => STATE.with(|cell| {
            let mut state = cell.try_borrow_mut().map_err(|_| Error::Reentry)?;
            state.as_mut().ok_or(Error::Reentry)?.exited = Some(value);
            Err(Error::Exited)
        }),
        Reply::Callback { .. } => Err(Error::Host),
    }
}

/// Runs the guest callbacks that a participant's `reply` asks for, on this
/// thread and below the current guest frames, and returns the first answer
/// that is not a callback. Each [`Reply::Callback`] calls its entry (a
/// translated function of this runtime, else [`Error::MissingFunction`])
/// with its six arguments and the run's poll cell, so its loops poll and
/// park like any guest code and its imports are ordinary participant calls
/// (which may nest callbacks, up to the coordinator's
/// [`crate::coordinator::MAX_CALLBACK_DEPTH`]). Its RAX is then posted with
/// [`Participant::returned`], whose answer is the next step. A sticky
/// error raised inside a callback (cancellation, a closed session, a
/// fault, a thread exit) ends the sequence with that error before anything
/// is posted. O(1) per callback beyond the callback itself and the
/// coordinator round trip; no allocation.
fn follow(mut reply: Reply) -> Result<Reply, Error> {
    while let Reply::Callback { entry, args } = reply {
        let (address, poll) = STATE.with(|cell| {
            let mut state = cell.try_borrow_mut().map_err(|_| Error::Reentry)?;
            let state = state.as_mut().ok_or(Error::Reentry)?;
            if let Some(error) = state.error {
                return Err(error);
            }
            let address = *state.callbacks.get(&entry).ok_or(Error::MissingFunction)?;
            Ok((address, &*state.poll as *const AtomicPtr<AtomicBool> as u64))
        })?;
        // SAFETY: `invoke` needs `address` to be a `Code` holding a patched
        // translation that stays live until the call returns, and `poll` a
        // live poll cell. `address` came from `State::callbacks`, so by its
        // invariant it is a `Runtime::code` entry of a `Runtime` borrowed
        // while `State` is set. `State` is set here: it was read above, and
        // only `execute`, which is still waiting for the guest code (or the
        // end of the run) that called this, clears it. For the same reason
        // `poll`, the address of `State::poll`, is a live poll cell stored to
        // only by this thread.
        let rax = unsafe { native::invoke(address, args, poll) };
        reply = STATE.with(|cell| {
            let mut state = cell.try_borrow_mut().map_err(|_| Error::Reentry)?;
            let state = state.as_mut().ok_or(Error::Reentry)?;
            if let Some(error) = state.error {
                return Err(error);
            }
            let participant = state
                .participant
                .as_mut()
                .and_then(|guest| guest.participant.as_mut())
                .ok_or(Error::Reentry)?;
            participant.returned(rax)
        })?;
    }
    Ok(reply)
}

/// The end of a run's guest code, with the run state still set, so exit
/// callbacks can run: the run's own cancellation, then a sticky error,
/// then a guest thread's return target (`returned`). A participant run
/// whose end was asked for ([`crate::coordinator::Coordinator::call_at_exit`])
/// then posts [`Participant::exiting`] and follows the answer: callbacks
/// on this thread, until `Exit` gives the run's value. A `Return` there is
/// [`Error::OutOfOrder`]. Without that request it is O(1) beyond
/// `returned` (one coordinator lock).
fn end(value: u64, entry: Option<Entry>) -> Result<u64, Error> {
    let reply = STATE.with(|cell| {
        let mut state = cell.try_borrow_mut().map_err(|_| Error::Reentry)?;
        let state = state.as_mut().ok_or(Error::Reentry)?;
        if state.cancel.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        if let Some(error) = state.error {
            return Err(error);
        }
        if let Some(entry) = entry {
            returned(&entry, state)?;
        }
        let Some(participant) = state
            .participant
            .as_mut()
            .and_then(|guest| guest.participant.as_mut())
        else {
            return Ok(None);
        };
        participant.exiting(value)
    })?;
    match reply.map(follow).transpose()? {
        None => Ok(value),
        Some(Reply::Exit { value }) => Ok(value),
        Some(_) => Err(Error::OutOfOrder),
    }
}

// SAFETY: `no_mangle` needs the symbol to be unique in the linked artifact.
// `nw_exec_import` is defined only here; the workspace builds one `nw-exec`
// (a path dependency, never published), and no linked library uses the
// `nw_exec_` prefix. `nw_exec_import_entry` calls it with this SysV signature
// and takes the `Pair` from RAX:RDX.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
extern "sysv64" fn nw_exec_import(
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: u64,
    f: u64,
    stack: u64,
    site: u64,
) -> Pair {
    // A panic must not unwind into guest frames: it becomes a sticky error.
    let result = std::panic::catch_unwind(|| import([a, b, c, d, e, f], stack, site))
        .unwrap_or(Err(Error::ImportPanic));
    match result {
        Ok((rax, rdx)) => Pair { rax, rdx },
        Err(error) => {
            fail(error);
            // The poll after the call leaves the frame; run returns the error.
            Pair { rax: 0, rdx: 0 }
        }
    }
}

/// Records the run's first error; `run` then returns it.
fn fail(error: Error) {
    STATE.with(|cell| {
        if let Ok(mut state) = cell.try_borrow_mut()
            && let Some(state) = state.as_mut()
        {
            state.error.get_or_insert(error);
            // Every later poll of this run takes its slow path and leaves.
            state
                .poll
                .store((&SET as *const AtomicBool).cast_mut(), Ordering::Release);
        }
    });
}

/// The slow path of an inserted poll. O(1) unless the participant parks.
fn poll() -> Result<(), Error> {
    STATE.with(|cell| {
        let mut state = cell.try_borrow_mut().map_err(|_| Error::Reentry)?;
        let state = state.as_mut().ok_or(Error::Reentry)?;
        state.polls.fetch_add(1, Ordering::Release);
        if let Some(error) = state.error {
            return Err(error);
        }
        if state.cancel.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        let parked = match state
            .participant
            .as_mut()
            .and_then(|guest| guest.participant.as_mut())
        {
            Some(participant) => participant.safepoint(),
            None => Ok(()),
        };
        // A slow poll may have parked through a sealed epoch.
        parked
    })
}

// SAFETY: `no_mangle` needs the symbol to be unique in the linked artifact.
// `nw_exec_safepoint` is defined only here; the workspace builds one `nw-exec`
// (a path dependency, never published), and no linked library uses the
// `nw_exec_` prefix. `nw_exec_poll` calls it with this SysV signature.
#[unsafe(no_mangle)]
extern "sysv64" fn nw_exec_safepoint() -> u64 {
    // A panic must not unwind into guest frames: it becomes a sticky error.
    match std::panic::catch_unwind(poll).unwrap_or(Err(Error::ImportPanic)) {
        Ok(()) => 0,
        Err(error) => {
            fail(error);
            1 // the poll leaves the guest frame; run returns the error
        }
    }
}

#[cfg(test)]
mod coherence_tests {
    use super::*;
    use crate::coordinator::{AddressMode, CheckedCanonicalPort, Coordinator};
    use nw_memory::Backend;
    use std::time::Duration;

    #[test]
    fn tls_load_observes_another_participants_alias_write_without_parking() {
        for backend in [Backend::Model, Backend::Host] {
            let memory = Memory::with_backend(4096, backend);
            let backing = memory.allocate(4096).unwrap();
            for at in [0x1000, 0x2000] {
                memory
                    .map(
                        ByteRange::new(GuestVa(at), 4096).unwrap(),
                        backing,
                        0,
                        Protection::ReadWrite,
                    )
                    .unwrap();
            }
            let c = Coordinator::start(
                CheckedCanonicalPort::new(memory.clone()),
                AddressMode::CheckedTranslated,
            )
            .unwrap();
            let reader = c.enter().unwrap();
            let mut writer = c.enter().unwrap();
            let mut state = State {
                memory,
                tls: Tls::Thread(GuestVa(0x1040)),
                callbacks: Arc::new(BTreeMap::new()),
                sites: Arc::from([]),
                cancel: Arc::new(AtomicBool::new(false)),
                depth: 0,
                error: None,
                calls: Arc::new(AtomicU64::new(0)),
                polls: Arc::new(AtomicU64::new(0)),
                participant: Some(Guest {
                    participant: Some(Box::new(reader)),
                    rsp: GuestVa(0),
                    claim: None,
                }),
                poll: Box::new(AtomicPtr::new(std::ptr::from_ref(&SET).cast_mut())),
                exited: None,
            };
            writer.write(GuestVa(0x2038), &11u64.to_le_bytes()).unwrap();
            assert_eq!(
                thread_tls(&mut state, GuestVa(0x1040), 8, (-8i64) as u64),
                Ok(11)
            );
            writer.write(GuestVa(0x2038), &22u64.to_le_bytes()).unwrap();
            assert_eq!(
                thread_tls(&mut state, GuestVa(0x1040), 8, (-8i64) as u64),
                Ok(22)
            );
            assert_eq!(state.polls.load(Ordering::Relaxed), 0);
            assert_eq!(state.calls.load(Ordering::Relaxed), 0);
            drop(state);
            writer.exit();
            let quiesced = c.quiesce(Duration::from_secs(2)).unwrap();
            let sealed = c.seal(quiesced).map_err(|e| e.1).unwrap();
            c.close(sealed).map_err(|e| e.1).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tls_access_and_retirement_use_the_original_mapping_identity() {
        let memory = Memory::with_backend(128, nw_memory::Backend::Model);
        let backing = memory.allocate(64).unwrap();
        let range = ByteRange::new(GuestVa(TLS_BASE), 64).unwrap();
        let old = memory
            .map(range, backing, 0, Protection::ReadWrite)
            .unwrap();
        memory.unmap(old).unwrap();
        memory.free(backing).unwrap();
        let fresh = memory.allocate(64).unwrap();
        let replacement = memory.map(range, fresh, 0, Protection::ReadWrite).unwrap();
        memory.write_exact(range.start(), &[9; 64]).unwrap();
        STATE.with(|cell| {
            *cell.borrow_mut() = Some(State {
                memory: memory.clone(),
                tls: Tls::Fixture(old),
                callbacks: Arc::new(BTreeMap::new()),
                sites: Arc::new([]),
                cancel: Arc::new(AtomicBool::new(false)),
                depth: 0,
                error: None,
                calls: Arc::new(AtomicU64::new(0)),
                polls: Arc::new(AtomicU64::new(0)),
                participant: None,
                poll: Box::new(AtomicPtr::new((&SET as *const AtomicBool).cast_mut())),
                exited: None,
            })
        });
        for (operation, x) in [(0, 0), (1, 1), (7, 0), (8, (-64i64) as u64)] {
            assert_eq!(
                dispatch(operation, x, 0),
                Err(Error::Memory(nw_memory::Error::StaleMapping))
            );
        }
        STATE.with(|cell| cell.borrow_mut().take());
        let mut owner = TlsOwner {
            mapping: Some(old),
            backing,
        };
        owner.release(&memory).unwrap();
        assert!(owner.mapping.is_none());
        let mut bytes = [0; 64];
        memory.read_exact(range.start(), &mut bytes).unwrap();
        assert_eq!(bytes, [9; 64]);
        memory.unmap(replacement).unwrap();
        memory.free(fresh).unwrap();
    }
}
