//! Guest thread lifecycle, thread keys and errno locations for the startup
//! providers (#67 slice 6), over #66 guest threads.
//!
//! Every guest thread has one wait-table thread object ([`Waits::thread`]):
//! its handle is the guest-visible thread id, the caller identity of its
//! waits and the owner of its mutexes. This module keeps the rest of the
//! thread's provider state: which participant slot runs it, whether it is
//! joinable, its errno word and its thread-key values. A thread that a
//! service creates is reserved and written inside the creator's sealed
//! epoch (see [`Spawn`]); its end arrives as the #66 `Exit` (its tag is the
//! handle) through [`Threads::exited`].
use super::errno::Errno;
use super::keys::{Keys, Values};
use super::waits::{Handle, Kind, WaitError, Waits};
use crate::Error;
use crate::coordinator::{MAX_PARTICIPANTS, ParticipantId};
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

/// A live guest thread's provider state.
struct Record {
    joinable: bool,
    slot: Option<ParticipantId>,
    errno: Option<GuestVa>,
    values: Values,
}

pub(super) struct Threads {
    /// The thread each participant slot runs.
    by_slot: [Option<Handle>; MAX_PARTICIPANTS],
    /// Live threads (started or attached, not yet exited).
    records: BTreeMap<Handle, Record>,
    pub(super) keys: Keys,
    pub(super) pending: Vec<Pending>,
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
        }
    }

    /// Gives `participant` a new joinable guest thread. `Busy` if the slot
    /// already has one; `Limit` at the object cap. O(log N + log T).
    pub(super) fn attach<T>(
        &mut self,
        waits: &mut Waits<T>,
        participant: ParticipantId,
        errno: Option<GuestVa>,
    ) -> Result<Handle, WaitError> {
        if self.by_slot[participant.index()].is_some() {
            return Err(WaitError::Busy);
        }
        let thread = waits.thread()?;
        self.adopt(thread, participant, errno, true);
        Ok(thread)
    }
    /// Binds a thread object to the participant that runs it. A slot still
    /// naming an older thread is reused: the coordinator only hands out a
    /// free slot, so that thread's participant has already left and only
    /// its `Exit` (keyed by handle) is still on its way; `forget` then
    /// leaves the new binding alone. O(log T).
    pub(super) fn adopt(
        &mut self,
        thread: Handle,
        participant: ParticipantId,
        errno: Option<GuestVa>,
        joinable: bool,
    ) {
        self.by_slot[participant.index()] = Some(thread);
        self.records.insert(
            thread,
            Record {
                joinable,
                slot: Some(participant),
                errno,
                values: Values::default(),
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
    /// Whether `thread` is a live thread created or marked detached. O(log T).
    pub(super) fn detached(&self, thread: Handle) -> bool {
        self.records.get(&thread).is_some_and(|r| !r.joinable)
    }

    /// The calling thread's errno word. A thread without one (attached with
    /// no pool slot) is a driver bug. O(log T).
    pub(super) fn errno(&mut self, participant: ParticipantId) -> Result<u64, Error> {
        self.record(participant)?
            .errno
            .map(|at| at.0)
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
    /// `KeyGetValue` for the calling thread. O(log T).
    pub(super) fn get(&mut self, participant: ParticipantId, key: i64) -> Result<u64, Error> {
        let thread = self.caller(participant)?;
        let record = self.records.get(&thread).ok_or(Error::Host)?;
        Ok(self.keys.get(&record.values, key))
    }

    /// `ThreadDetach`: ESRCH unless `raw` names a live or exited joinable
    /// thread; EINVAL if it is already detached or another thread is
    /// joining it. A running thread is released at its exit; an exited one
    /// is released now. O(log N + log T).
    pub(super) fn detach<T>(&mut self, waits: &mut Waits<T>, raw: u64) -> Result<u64, Errno> {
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
            // Exited and joinable: nobody waits for it, so closing it wakes
            // nobody and cannot be refused.
            None => waits.close(thread).map(|_| 0).map_err(|_| Errno::ESRCH),
        }
    }

    /// The end of `participant`'s attached thread with exit `value` (the
    /// driver's `detach`). See [`Self::finish`].
    pub(super) fn detach_slot<T>(
        &mut self,
        waits: &mut Waits<T>,
        participant: ParticipantId,
        value: u64,
        joinable: bool,
    ) -> Result<usize, Error> {
        let thread = self.caller(participant)?;
        self.finish(waits, thread, value, joinable)
    }

    /// The end of a started thread, from its #66 `Exit`: `tag` is the
    /// handle and `result` the run's result. A value (a return or a
    /// thread-exit service) is the thread's exit ([`Self::finish`]).
    /// Cancellation and a closed session end the thread with no value: it
    /// is forgotten and its wait-table object stays unexited (the session
    /// is over; no joiner is told an invented value). Any other failure (a
    /// guest fault ended the run) is returned, and the driver ends the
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
            Ok(value) => self.finish(waits, thread, value, true),
            Err(Error::Cancelled | Error::Closed) => {
                self.forget(thread);
                Ok(0)
            }
            Err(error) => Err(error),
        }
    }

    /// Records a thread's exit: its key values are cleared (a destructor
    /// that would run is [`Error::UnsupportedProfile`]: no guest callbacks
    /// exist in participant runs yet), then `Waits::exit` abandons its
    /// mutexes and hands `value` to a joiner, and a detached thread (or one
    /// whose owner says it is not `joinable`) is released. Returns the
    /// waiters woken. O(log T + KEYS_MAX x ITERATIONS) plus `Waits::exit`.
    fn finish<T>(
        &mut self,
        waits: &mut Waits<T>,
        thread: Handle,
        value: u64,
        joinable: bool,
    ) -> Result<usize, Error> {
        let mut record = self.forget(thread).ok_or(Error::Host)?;
        self.keys
            .exit(&mut record.values, |_, _| Err(Error::UnsupportedProfile))?;
        let woken = waits.exit(thread, value).map_err(host)?;
        if !(record.joinable && joinable) && waits.kind(thread).is_some() {
            waits.close(thread).map_err(host)?;
        }
        Ok(woken)
    }
    /// Removes a thread's record and its slot binding. O(log T).
    fn forget(&mut self, thread: Handle) -> Option<Record> {
        let record = self.records.remove(&thread)?;
        if let Some(slot) = record.slot
            && self.by_slot[slot.index()] == Some(thread)
        {
            self.by_slot[slot.index()] = None;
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
