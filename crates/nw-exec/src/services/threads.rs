//! Guest thread lifecycle, thread keys and errno locations for the startup
//! providers (#67 slice 6), over #66 guest threads.
//!
//! Every guest thread has one wait-table thread object ([`Waits::thread`]):
//! its handle is the guest-visible thread id, the caller identity of its
//! waits and the owner of its mutexes. This module keeps the rest of the
//! thread's provider state: which participant slot runs it, whether it is
//! joinable, its errno word and its thread-key values. A thread that a
//! service creates is reserved and written inside the creator's sealed
//! epoch (see [`Spawn`]). Every thread, the attached main thread included,
//! ends through [`Threads::exited`], keyed by its handle: a participant slot
//! may already run another thread when an exit arrives.
use super::errno::Errno;
use super::keys::{Cleanup, Keys, Values};
use super::waits::{Handle, Kind, WaitError, Waits};
use crate::Error;
use crate::coordinator::{MAX_PARTICIPANTS, ParticipantId, Reply};
use nw_memory::GuestVa;
use std::collections::BTreeMap;

/// FreeBSD `PTHREAD_CREATE_JOINABLE` and `PTHREAD_CREATE_DETACHED`: the
/// detach state word of the thread-create attribute record.
pub const CREATE_JOINABLE: u32 = 0;
pub const CREATE_DETACHED: u32 = 1;
/// Bytes of the thread-create attribute record: the detach state (u32 LE)
/// and a reserved u32 that must be zero.
pub const ATTR_LEN: u32 = 8;

/// A thread that a `ThreadCreate` call asks the driver to start, in the
/// creator's sealed epoch ([`super::Dispatcher::start_threads`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Spawn {
    /// The new thread's handle: the tag its `Exit` must carry.
    pub handle: u64,
    /// The guest entry address and its one argument (RDI).
    pub entry: u64,
    pub arg: u64,
}
/// A started thread, as the driver's start closure reports it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Started {
    /// The reserved participant that runs it.
    pub participant: ParticipantId,
    /// Its errno word (`ThreadBlock::errno`).
    pub errno: GuestVa,
}

/// A `ThreadCreate` call of the current sealed epoch whose creator is not
/// answered yet.
pub(super) struct Pending {
    pub(super) creator: ParticipantId,
    pub(super) handle: Handle,
    pub(super) entry: u64,
    pub(super) arg: u64,
    pub(super) joinable: bool,
}

/// Qualified attributes of a live pool-backed thread. No scheduling values are invented.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Snapshot {
    pub(super) stack: nw_memory::ByteRange,
    pub(super) detached: bool,
    pub(super) affinity: Option<crate::coordinator::CpuTopology>,
}

/// A live guest thread's provider state.
struct Record {
    joinable: bool,
    slot: ParticipantId,
    errno: GuestVa,
    values: Values,
    tls: Option<crate::thread::TlsResolver>,
    /// Set once the thread's exit began (`ThreadExit` or `Call::Exiting`):
    /// its exit value and where its key destructors stand.
    exit: Option<(u64, Cleanup)>,
    /// The process main thread: its return from the entry is process exit,
    /// which runs no key destructors (FreeBSD `exit`); only its
    /// `ThreadExit` runs them.
    main: bool,
    /// The teardown hook this exit still has to call: taken from
    /// [`Threads::hook`] when the exit begins, cleared when it is called.
    hook_due: Option<GuestVa>,
    /// This thread's end must go through its exit protocol, because a hook
    /// was registered while it lived: an end that skipped it is refused.
    armed: bool,
}

pub(super) struct Threads {
    /// The thread each participant slot runs.
    by_slot: [Option<Handle>; MAX_PARTICIPANTS],
    /// Live threads (started or attached, not yet exited).
    records: BTreeMap<Handle, Record>,
    pub(super) keys: Keys,
    pub(super) pending: Vec<Pending>,
    /// The registered process-wide teardown hooks, by [`TeardownHook`].
    pub(super) hooks: [Option<GuestVa>; TeardownHook::COUNT],
}

/// A process-wide teardown hook a runtime registers once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TeardownHook {
    /// Called on each later exiting thread (`ThreadExitHookSet`).
    Thread,
    /// Module cleanup query hook (`ModuleCleanupQueryHookSet`): never called.
    Query,
    /// Module cleanup notice hook (`ModuleCleanupNoticeHookSet`): never called.
    Notice,
}

impl TeardownHook {
    const COUNT: usize = 3;
    /// Whether a thread's end calls this hook, so that registering it arms
    /// every live thread rather than only the main thread.
    pub(super) const fn arms_workers(self) -> bool {
        matches!(self, Self::Thread)
    }
}

/// A wait-table error that a thread operation cannot cause: a driver bug.
fn host(_: WaitError) -> Error {
    Error::Host
}

impl Threads {
    pub(super) fn new() -> Self {
        Self {
            by_slot: [None; MAX_PARTICIPANTS],
            records: BTreeMap::new(),
            keys: Keys::new(),
            pending: Vec::new(),
            hooks: [None; TeardownHook::COUNT],
        }
    }

    /// Gives `participant` a new guest thread, started by the host, with
    /// `errno` as its errno word; `main` marks the process main thread
    /// (see `Record::main`). `Busy` if the slot already runs a live
    /// thread; `Limit` at the object cap. O(log N + log T).
    pub(super) fn attach<T>(
        &mut self,
        waits: &mut Waits<T>,
        participant: ParticipantId,
        errno: GuestVa,
        joinable: bool,
        main: bool,
    ) -> Result<Handle, WaitError> {
        if self.by_slot[participant.index()].is_some() {
            return Err(WaitError::Busy);
        }
        let thread = waits.thread()?;
        self.adopt(thread, participant, errno, joinable);
        if let Some(record) = self.records.get_mut(&thread) {
            record.main = main;
        }
        Ok(thread)
    }
    /// Binds a thread object to the participant that runs it. A slot still
    /// naming an older thread is reused: the coordinator only hands out a
    /// free slot, so that thread's participant has already left and only
    /// its exit (keyed by handle) is still on its way; `forget` then
    /// leaves the new binding alone. O(log T).
    pub(super) fn adopt(
        &mut self,
        thread: Handle,
        participant: ParticipantId,
        errno: GuestVa,
        joinable: bool,
    ) {
        self.by_slot[participant.index()] = Some(thread);
        self.records.insert(
            thread,
            Record {
                joinable,
                slot: participant,
                errno,
                values: Values::default(),
                tls: None,
                exit: None,
                main: false,
                hook_due: None,
                armed: self.thread_hook().is_some(),
            },
        );
    }

    /// The guest thread of a calling participant. A participant without
    /// one is a driver bug, not a guest error. O(1).
    pub(super) fn caller(&self, participant: ParticipantId) -> Result<Handle, Error> {
        self.by_slot[participant.index()].ok_or(Error::Host)
    }
    fn record(&mut self, participant: ParticipantId) -> Result<&mut Record, Error> {
        let thread = self.caller(participant)?;
        self.records.get_mut(&thread).ok_or(Error::Host)
    }
    pub(super) fn snapshot(&self, raw: u64) -> Result<Result<Snapshot, Errno>, Error> {
        let Some(handle) = Handle::from_raw(raw) else {
            return Ok(Err(Errno::EINVAL));
        };
        let Some(record) = self.records.get(&handle).filter(|r| r.exit.is_none()) else {
            return Ok(Err(Errno::ESRCH));
        };
        let resolver = record.tls.as_ref().ok_or(Error::UnsupportedProfile)?;
        let stack = match resolver.stack() {
            Ok(stack) => stack,
            Err(Error::Tls(crate::tls::Error::StaleThread)) => return Ok(Err(Errno::ESRCH)),
            Err(error) => return Err(error),
        };
        Ok(Ok(Snapshot {
            stack,
            detached: !record.joinable,
            affinity: resolver.affinity,
        }))
    }

    /// Whether `thread` is a live thread created or marked detached. O(log T).
    pub(super) fn detached(&self, thread: Handle) -> bool {
        self.records.get(&thread).is_some_and(|r| !r.joinable)
    }
    /// A thread a `ThreadCreate` of this sealed epoch made, not started
    /// yet: the guest has not been told its handle, so a guessed handle is
    /// ESRCH. O(P) for P creates in this epoch.
    pub(super) fn unstarted(&self, thread: Handle) -> bool {
        self.pending.iter().any(|p| p.handle == thread)
    }

    /// Bind once, before this thread runs. Uses the existing handle record so
    /// a delayed exit of an old participant cannot remove a newer binding.
    pub(super) fn bind_tls(
        &mut self,
        participant: ParticipantId,
        resolver: crate::thread::TlsResolver,
    ) -> Result<(), Error> {
        let record = self.record(participant)?;
        if record.tls.is_some() {
            return Err(Error::OutOfOrder);
        }
        record.tls = Some(resolver);
        Ok(())
    }

    pub(super) fn tls_address(
        &mut self,
        participant: ParticipantId,
        module: u64,
        offset: u64,
    ) -> Result<u64, Error> {
        self.record(participant)?
            .tls
            .as_ref()
            .ok_or(Error::UnsupportedProfile)?
            .address(module, offset)
            .map(|address| address.0)
    }

    /// The calling thread's errno word. O(log T).
    pub(super) fn errno(&mut self, participant: ParticipantId) -> Result<u64, Error> {
        Ok(self.record(participant)?.errno.0)
    }
    /// The errno word of a live thread, for a blocked call answered after
    /// its caller's epoch. O(log T).
    pub(super) fn errno_of(&self, thread: Handle) -> Result<GuestVa, Error> {
        self.records
            .get(&thread)
            .map(|record| record.errno)
            .ok_or(Error::Host)
    }
    /// `KeySetValue` for the calling thread. O(log T).
    pub(super) fn set(
        &mut self,
        participant: ParticipantId,
        key: i64,
        value: u64,
    ) -> Result<Result<u64, Errno>, Error> {
        let thread = self.caller(participant)?;
        let record = self.records.get_mut(&thread).ok_or(Error::Host)?;
        Ok(self.keys.set(&mut record.values, key, value).map(|()| 0))
    }
    /// Whether the calling participant runs the process main thread. O(log T).
    pub(super) fn main(&mut self, participant: ParticipantId) -> Result<bool, Error> {
        Ok(self.record(participant)?.main)
    }
    /// The registered thread teardown hook.
    pub(super) fn thread_hook(&self) -> Option<GuestVa> {
        self.hooks[TeardownHook::Thread as usize]
    }
    /// Whether the calling participant is the main thread while any
    /// teardown hook (thread or module cleanup) is registered. O(log T).
    pub(super) fn hooked_main(&mut self, participant: ParticipantId) -> Result<bool, Error> {
        let hooked = self.hooks.iter().any(Option::is_some);
        Ok(hooked && self.main(participant)?)
    }
    /// Arms the threads a `kind` registration needs: every bound thread
    /// whose exit has not begun and that is not armed yet, or only the main
    /// thread if no thread end calls `kind`. Each gets an exit call with
    /// `call_at_exit`
    /// ([`Coordinator::call_at_exit`](crate::coordinator::Coordinator::call_at_exit)).
    /// Its `OutOfOrder` means the slot's end is already posted: that thread
    /// stays unarmed. Any other error is returned.
    ///
    /// A hook that no thread end calls is armed only for the main thread's
    /// return, its unproven process-exit call. If the main thread cannot be
    /// armed (its end is posted, its exit began, or it is gone), that call
    /// may already be under way, so the registration is
    /// `UnsupportedProfile`. O(P log T) for P participant slots.
    pub(super) fn arm(
        &mut self,
        kind: TeardownHook,
        mut call_at_exit: impl FnMut(ParticipantId) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let workers = kind.arms_workers();
        let mut main_armed = false;
        for thread in self.by_slot.iter().flatten() {
            let record = self.records.get_mut(thread).ok_or(Error::Host)?;
            if record.exit.is_none() && !record.armed && (record.main || workers) {
                record.armed = match call_at_exit(record.slot) {
                    Ok(()) => true,
                    Err(Error::OutOfOrder) => false,
                    Err(error) => return Err(error),
                };
            }
            main_armed |= record.main && record.armed && record.exit.is_none();
        }
        if workers || main_armed {
            Ok(())
        } else {
            Err(Error::UnsupportedProfile)
        }
    }
    /// Begins the calling thread's exit with `value` (a `ThreadExit` call,
    /// or the end of its entry, `Call::Exiting`) and returns its first
    /// step ([`Self::unwind`]): the registered teardown hook if there is
    /// one, else its key destructors. A thread whose exit already began is
    /// [`Error::ExitInDestructor`]: libthr panics when `pthread_exit` is
    /// called from a destructor, and the driver aborts with it. O(log T)
    /// plus the step.
    pub(super) fn begin_exit(
        &mut self,
        participant: ParticipantId,
        value: u64,
    ) -> Result<Reply, Error> {
        let hook = self.thread_hook();
        let record = self.record(participant)?;
        if record.exit.is_some() {
            return Err(Error::ExitInDestructor);
        }
        record.exit = Some((value, Cleanup::default()));
        record.hook_due = hook;
        self.unwind(participant)
    }
    /// The next step of the calling thread's exit, after its previous
    /// destructor returned (`Call::Returned`): the next key destructor as a
    /// guest callback on the exiting thread, `destructor(value)` with the
    /// value already cleared ([`Keys::next`]), or `Exit` with the exit
    /// value once none is left. A thread whose exit has not begun is a
    /// driver bug (`Host`). O(log T + KEYS_MAX).
    pub(super) fn unwind(&mut self, participant: ParticipantId) -> Result<Reply, Error> {
        let thread = self.caller(participant)?;
        let record = self.records.get_mut(&thread).ok_or(Error::Host)?;
        let (value, cleanup) = record.exit.as_mut().ok_or(Error::Host)?;
        // The hook (C++ thread-local cleanup) precedes key destructors, as
        // libthr runs `__cxa_thread_call_dtors` before its key cleanup.
        if let Some(hook) = record.hook_due.take() {
            return Ok(Reply::Callback {
                entry: hook,
                args: [0; 6],
            });
        }
        Ok(match self.keys.next(&mut record.values, cleanup) {
            Some((destructor, key_value)) => Reply::Callback {
                entry: GuestVa(destructor),
                args: [key_value, 0, 0, 0, 0, 0],
            },
            None => Reply::Exit { value: *value },
        })
    }
    /// `KeyGetValue` for the calling thread. O(log T).
    pub(super) fn get(&mut self, participant: ParticipantId, key: i64) -> Result<u64, Error> {
        let thread = self.caller(participant)?;
        let record = self.records.get(&thread).ok_or(Error::Host)?;
        Ok(self.keys.get(&record.values, key))
    }

    /// `ThreadDetach`, as FreeBSD `pthread_detach`: EINVAL for 0 (NULL),
    /// ESRCH unless `raw` names a started thread, live or exited and
    /// joinable; EINVAL if it is already detached or another thread is
    /// joining it. A running thread is released at its exit; an exited one
    /// is released now. O(log N + log T).
    pub(super) fn detach<T>(&mut self, waits: &mut Waits<T>, raw: u64) -> Result<u64, Errno> {
        if raw == 0 {
            return Err(Errno::EINVAL);
        }
        let thread = Handle::from_raw(raw)
            .filter(|&t| waits.kind(t) == Some(Kind::Thread))
            .ok_or(Errno::ESRCH)?;
        if waits.joined(thread) {
            return Err(Errno::EINVAL);
        }
        match self.records.get_mut(&thread) {
            Some(record) if !record.joinable => Err(Errno::EINVAL),
            Some(record) => {
                record.joinable = false;
                Ok(0)
            }
            // No record: exited and joinable, so nobody waits for it and
            // closing it reaps it; or unstarted (its create is pending in
            // this epoch), which close refuses as a thread with no exit:
            // ESRCH, as for a handle the guest was never given.
            None => waits.close(thread).map(|_| 0).map_err(|_| Errno::ESRCH),
        }
    }

    /// The end of a thread: `tag` is its handle (a created thread's
    /// `Exit::tag`, or the main thread's attach handle) and `result` its
    /// run's result. A value (a return or a thread-exit service) is the
    /// thread's exit ([`Self::finish`]). Cancellation and a closed session
    /// end the thread with no value: it is forgotten and its wait-table
    /// object stays unexited (the session is over; no joiner is told an
    /// invented value). Any other failure (a guest fault ended the run, or
    /// the driver could not run it) is returned, and the driver ends the
    /// contained process with `Coordinator::abort`, as FreeBSD ends a
    /// process whose thread faults. An unknown tag is a driver bug.
    pub(super) fn exited<T>(
        &mut self,
        waits: &mut Waits<T>,
        tag: u64,
        result: Result<u64, Error>,
    ) -> Result<usize, Error> {
        let thread = Handle::from_raw(tag)
            .filter(|thread| self.records.contains_key(thread))
            .ok_or(Error::Host)?;
        match result {
            Ok(value) => self.finish(waits, thread, value),
            Err(Error::Cancelled | Error::Closed) => {
                self.forget(thread);
                Ok(0)
            }
            Err(error) => Err(error),
        }
    }

    /// Records a thread's exit. Its key destructors ran before this, as
    /// callbacks of its exit ([`Self::begin_exit`]); one still due means
    /// the end bypassed them, which is [`Error::KeyDestructor`], found
    /// before anything changes, so the refusal leaves the thread as it was.
    /// Otherwise its remaining values (none with a call due) are dropped,
    /// `Waits::exit` abandons its mutexes and hands `value` to a joiner,
    /// and a detached thread is released. Returns the waiters woken.
    /// O(log T + KEYS_MAX) plus `Waits::exit`.
    fn finish<T>(
        &mut self,
        waits: &mut Waits<T>,
        thread: Handle,
        value: u64,
    ) -> Result<usize, Error> {
        let record = self.records.get(&thread).ok_or(Error::Host)?;
        // With a hook registered, an end that skipped the exit protocol (the
        // main thread's process exit, or an unarmed authored thread) is an
        // unproven teardown path: refused before anything changes.
        if record.armed && record.exit.is_none() {
            return Err(Error::UnsupportedProfile);
        }
        // The main thread's end without `ThreadExit` is process exit:
        // its values are dropped with no destructor call.
        let due = self.keys.due(&record.values).filter(|_| !record.main);
        if let Some(destructor) = due {
            return Err(Error::KeyDestructor(destructor));
        }
        let record = self.forget(thread).ok_or(Error::Host)?;
        let woken = waits.exit(thread, value).map_err(host)?;
        if !record.joinable && waits.kind(thread).is_some() {
            waits.close(thread).map_err(host)?;
        }
        Ok(woken)
    }
    /// Removes a thread's record and its slot binding. O(log T).
    fn forget(&mut self, thread: Handle) -> Option<Record> {
        let record = self.records.remove(&thread)?;
        let slot = &mut self.by_slot[record.slot.index()];
        if *slot == Some(thread) {
            *slot = None;
        }
        Some(record)
    }
    /// Live threads (started or attached, not exited).
    pub(super) fn live(&self) -> usize {
        self.records.len()
    }
}

#[cfg(test)]
#[path = "threads_tests.rs"]
mod tests;
