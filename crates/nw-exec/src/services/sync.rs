//! Event, mutex and join providers over the driver's wait table (#67 slices
//! 6 and 7).
//!
//! Every object lives in one [`Waits`] table; this module only maps guest
//! arguments to table operations and table results to guest codes. Timeouts
//! are relative monotonic nanoseconds (`u64::MAX` is infinite, 0 polls), as
//! FreeBSD's umtx operations take them without `UMTX_ABSTIME`.
use super::errno::Errno;
use super::threads::Threads;
use super::waits::{Handle, Kind, Limits, Outcome, Timeout, Wait, WaitError, Waits, deadline};
use crate::Error;
use crate::coordinator::{ParticipantId, WaitToken};
use nw_kernel::{Error as KernelError, GuestClock, Reset};
use nw_memory::GuestVa;
use std::time::Duration;

/// The timeout argument that never expires.
pub const INFINITE: u64 = u64::MAX;
/// The `reset` argument of event creation.
pub const RESET_MANUAL: u64 = 0;
pub const RESET_AUTO: u64 = 1;

/// The guest code of a refused table operation. `Overflow` and a failed
/// `block` are host failures, never guest codes.
pub(super) fn refused(error: WaitError) -> Result<Errno, Error> {
    Ok(match error {
        WaitError::InvalidHandle | WaitError::WrongKind | WaitError::Count => Errno::EINVAL,
        WaitError::Deadlock => Errno::EDEADLK,
        WaitError::NotOwner => Errno::EPERM,
        WaitError::Busy => Errno::EBUSY,
        WaitError::Limit => Errno::EAGAIN,
        WaitError::Overflow => return Err(Error::Host),
        WaitError::Block(error) => return Err(error),
    })
}

/// The guest code of a finished event or queue wait, mutex lock or sleep. A
/// join's value is delivered by the dispatcher: seeing one here is a host
/// failure.
pub(super) fn finished(outcome: Outcome) -> Result<Result<u64, Errno>, Error> {
    Ok(match outcome {
        Outcome::Signaled | Outcome::Acquired | Outcome::Slept => Ok(0),
        Outcome::Timeout => Err(Errno::ETIMEDOUT),
        Outcome::Deleted => Err(Errno::ECANCELED),
        Outcome::Abandoned => Err(Errno::ENOTRECOVERABLE),
        Outcome::Joined(_) => return Err(Error::Host),
    })
}

/// The wait table, the guest threads and the clock.
pub(super) struct Objects {
    pub(super) waits: Waits<WaitToken>,
    pub(super) threads: Threads,
    pub(super) clock: GuestClock,
}

/// What a sync call asks the dispatcher to do next.
pub(super) enum Step {
    /// Answer now.
    Answer(Result<u64, Errno>),
    /// The participant is blocked; [`Waits::complete_ready`] answers later.
    Blocked,
}

impl Objects {
    pub(super) fn new(clock: GuestClock, limits: Limits) -> Self {
        Self {
            waits: Waits::new(limits),
            threads: Threads::new(),
            clock,
        }
    }

    /// Gives `participant` a guest thread: the caller identity of its
    /// waits and of mutex ownership, with `errno` as its errno word.
    pub(super) fn attach(
        &mut self,
        participant: ParticipantId,
        errno: GuestVa,
        joinable: bool,
        main: bool,
    ) -> Result<Handle, WaitError> {
        self.threads
            .attach(&mut self.waits, participant, errno, joinable, main)
    }
    fn caller(&self, participant: ParticipantId) -> Result<Handle, Error> {
        self.threads.caller(participant)
    }

    /// A handle argument of the expected kind, else EINVAL. O(log N).
    fn object(&self, raw: u64, kind: Kind) -> Result<Handle, Errno> {
        Handle::from_raw(raw)
            .filter(|&handle| self.waits.kind(handle) == Some(kind))
            .ok_or(Errno::EINVAL)
    }

    /// Creates an event; `reset` is RESET_MANUAL or RESET_AUTO, else
    /// EINVAL. O(log N).
    pub(super) fn event(&mut self, reset: u64, signaled: bool) -> Guest<Handle> {
        let reset = match reset {
            RESET_MANUAL => Reset::Manual,
            RESET_AUTO => Reset::Auto,
            _ => return Ok(Err(Errno::EINVAL)),
        };
        table(self.waits.event(reset, signaled))
    }
    /// Creates an unowned error-checking mutex. O(log N).
    pub(super) fn mutex(&mut self) -> Guest<Handle> {
        table(self.waits.mutex())
    }
    /// Creates an event queue with no pending event. O(log N).
    pub(super) fn queue(&mut self) -> Guest<Handle> {
        table(self.waits.queue())
    }
    /// An event queue argument, else EINVAL. O(log N).
    pub(super) fn queue_handle(&self, raw: u64) -> Result<Handle, Errno> {
        self.object(raw, Kind::Queue)
    }
    /// Undoes a creation whose handle could not be delivered.
    pub(super) fn undo(&mut self, handle: Handle) -> Result<(), Error> {
        self.waits.close(handle).map(drop).map_err(|_| Error::Host)
    }
    /// Signals an event (see [`Waits::signal`]). O(log N + k log W).
    pub(super) fn signal(&mut self, raw: u64) -> Guest<u64> {
        match self.object(raw, Kind::Event) {
            Ok(event) => table(self.waits.signal(event).map(|_| 0)),
            Err(errno) => Ok(Err(errno)),
        }
    }
    /// Closes an event (its waiters get ECANCELED) or an unowned mutex
    /// (an owned one is EBUSY). The handle is invalid afterward and never
    /// reused. O(log N + k log W).
    pub(super) fn close(&mut self, raw: u64, kind: Kind) -> Guest<u64> {
        match self.object(raw, kind) {
            Ok(handle) => table(self.waits.close(handle).map(|_| 0)),
            Err(errno) => Ok(Err(errno)),
        }
    }
    /// Unlocks a mutex the caller owns, handing it to the longest waiter.
    /// O(log N + log W).
    pub(super) fn unlock(&mut self, participant: ParticipantId, raw: u64) -> Guest<u64> {
        let caller = self.caller(participant)?;
        match self.object(raw, Kind::Mutex) {
            Ok(mutex) => table(self.waits.unlock(mutex, caller).map(|_| 0)),
            Err(errno) => Ok(Err(errno)),
        }
    }

    /// Joins the thread `raw` with no timeout, in FreeBSD `join_common`
    /// order: EINVAL for 0 (NULL), EDEADLK for a self-join, ESRCH unless it
    /// names a started thread (live, or exited and joinable), EINVAL for a
    /// detached thread, EOPNOTSUPP (FreeBSD's ENOTSUP) while another thread
    /// joins it. An exited thread answers at once with its value (and is
    /// released); otherwise `block` parks the caller until its exit.
    /// O(log N + log T + log W + P).
    pub(super) fn join(
        &mut self,
        participant: ParticipantId,
        raw: u64,
        cookie: u64,
        block: impl FnOnce() -> Result<WaitToken, Error>,
    ) -> Result<Step, Error> {
        let caller = self.caller(participant)?;
        if raw == 0 {
            return Ok(Step::Answer(Err(Errno::EINVAL)));
        }
        if raw == caller.raw() {
            return Ok(Step::Answer(Err(Errno::EDEADLK)));
        }
        let Some(thread) = Handle::from_raw(raw)
            .filter(|&t| self.waits.kind(t) == Some(Kind::Thread) && !self.threads.unstarted(t))
        else {
            return Ok(Step::Answer(Err(Errno::ESRCH)));
        };
        if self.threads.detached(thread) {
            return Ok(Step::Answer(Err(Errno::EINVAL)));
        }
        let now = match super::waits::now(&self.clock) {
            Ok(now) => now,
            Err(_) => return Err(Error::Host),
        };
        Ok(Step::Answer(
            match self
                .waits
                .wait(caller, Wait::Join(thread), None, now, cookie, block)
            {
                Ok(None) => return Ok(Step::Blocked),
                Ok(Some(Outcome::Joined(value))) => Ok(value),
                Ok(Some(_)) => return Err(Error::Host),
                Err(WaitError::Busy) => Err(Errno::EOPNOTSUPP),
                Err(error) => Err(refused(error)?),
            },
        ))
    }

    /// Sleeps the caller for `micros` microseconds of guest monotonic time,
    /// the clock every wait deadline uses: 0 answers at once; otherwise
    /// `block` parks the participant and the deadline's expiry in a later
    /// sealed epoch answers it (`Slept`, 0). No host thread spins or sleeps
    /// for it. O(log N + log W).
    pub(super) fn sleep(
        &mut self,
        participant: ParticipantId,
        micros: u32,
        cookie: u64,
        block: impl FnOnce() -> Result<WaitToken, Error>,
    ) -> Result<Step, Error> {
        let caller = self.caller(participant)?;
        let after = Timeout::After(Duration::from_micros(micros.into()));
        let (now, deadline) = match deadline(&self.clock, after) {
            Ok(times) => times,
            Err(KernelError::Overflow) => return Ok(Step::Answer(Err(Errno::EINVAL))),
            Err(_) => return Err(Error::Host),
        };
        Ok(Step::Answer(
            match self
                .waits
                .wait(caller, Wait::Sleep, deadline, now, cookie, block)
            {
                Ok(None) => return Ok(Step::Blocked),
                Ok(Some(outcome)) => finished(outcome)?,
                Err(error) => Err(refused(error)?),
            },
        ))
    }

    /// Waits for an event or an event queue or locks a mutex, with a
    /// relative timeout in nanoseconds (`INFINITE` never expires), or tries a
    /// mutex once (`timeout == None`: EBUSY when owned, by anyone). Answers at once
    /// when ready, polled or expired; otherwise `block` parks the
    /// participant and the answer comes from [`Waits::complete_ready`].
    /// O(log N + log W).
    pub(super) fn wait(
        &mut self,
        participant: ParticipantId,
        kind: Kind,
        raw: u64,
        timeout: Option<u64>,
        cookie: u64,
        block: impl FnOnce() -> Result<WaitToken, Error>,
    ) -> Result<Step, Error> {
        let caller = self.caller(participant)?;
        let handle = match self.object(raw, kind) {
            Ok(handle) => handle,
            Err(errno) => return Ok(Step::Answer(Err(errno))),
        };
        let on = match kind {
            Kind::Mutex => Wait::Lock(handle),
            _ => Wait::Event(handle),
        };
        let trylock = timeout.is_none();
        let timeout = match timeout {
            None => Timeout::After(Duration::ZERO),
            Some(INFINITE) => Timeout::Infinite,
            Some(ns) => Timeout::After(Duration::from_nanos(ns)),
        };
        let (now, deadline) = match deadline(&self.clock, timeout) {
            Ok(times) => times,
            Err(KernelError::Overflow) => return Ok(Step::Answer(Err(Errno::EINVAL))),
            Err(_) => return Err(Error::Host),
        };
        Ok(Step::Answer(
            match self.waits.wait(caller, on, deadline, now, cookie, block) {
                Ok(None) => return Ok(Step::Blocked),
                Ok(Some(Outcome::Timeout)) if trylock => Err(Errno::EBUSY),
                Err(WaitError::Deadlock) if trylock => Err(Errno::EBUSY),
                Ok(Some(outcome)) => finished(outcome)?,
                Err(error) => Err(refused(error)?),
            },
        ))
    }
}

/// A guest result inside a host result.
pub(super) type Guest<T> = Result<Result<T, Errno>, Error>;

/// A table result as a guest result.
fn table<T>(result: Result<T, WaitError>) -> Guest<T> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(error) => refused(error).map(Err),
    }
}
