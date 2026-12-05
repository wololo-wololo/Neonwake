//! Two-phase blocking waits for startup services (#67 slice 5).
//!
//! The driver owns one [`Waits`] table. Inside a sealed service call a wait
//! either answers at once (signalled object, zero or expired deadline) or
//! parks the participant with [`Coordinator::block`] and records the move-only
//! token here. Signals, unlocks, thread exits, deletions and deadline expiry
//! resolve waiters in the table; [`Waits::complete_ready`] delivers them with
//! [`Coordinator::complete`] in a later sealed epoch. The table keeps no guest
//! pointer: results are revalidated and copied only at completion. See
//! docs/STARTUP_SERVICES.md for the contract, costs and open decisions.
use crate::Error;
use crate::coordinator::{
    Coordinator, MAX_PARTICIPANTS, MemoryPort, Reply, Sealed, ServiceAccess, WaitToken,
};
use nw_kernel::{Domain, GuestClock, Reset};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::NonZeroU64;
use std::time::Duration;

/// Default cap on live objects (events, mutexes and threads together).
pub const MAX_OBJECTS: usize = 4096;
/// Default cap on recorded waiters: one blocked wait per participant slot.
pub const MAX_WAITERS: usize = MAX_PARTICIPANTS;

/// Caps checked before a wait or an object is recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub objects: usize,
    pub waiters: usize,
}
impl Limits {
    pub const DEFAULT: Self = Self {
        objects: MAX_OBJECTS,
        waiters: MAX_WAITERS,
    };
}

/// An event, mutex or thread of one table. Never zero and never reused, so a
/// closed handle cannot reach a later object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Handle(NonZeroU64);
impl Handle {
    pub(super) const MIN: Self = Self(NonZeroU64::MIN);
    pub(super) const MAX: Self = Self(NonZeroU64::MAX);
    /// The guest-visible value.
    pub fn raw(self) -> u64 {
        self.0.get()
    }
    /// A guest value; zero is no handle.
    pub fn from_raw(raw: u64) -> Option<Self> {
        NonZeroU64::new(raw).map(Self)
    }
}

/// The kind of object a live handle names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A bounded counting semaphore.
    Semaphore,
    Event,
    Mutex,
    Thread,
    /// An event queue: one pending event at most, which a wait consumes.
    Queue,
}

/// What a wait is for. `caller` (a thread handle) is passed separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    /// Acquire one unit from a counting semaphore, FIFO when blocked.
    Semaphore(Handle),
    /// Ready while signalled; an auto-reset event consumes the signal. An
    /// event queue is waited on the same way: it is ready while an event is
    /// pending, which the wait consumes.
    Event(Handle),
    /// Acquire a mutex; recursive locking is refused (`Deadlock`).
    Lock(Handle),
    /// The exit value of a thread; a successful join releases its handle.
    Join(Handle),
    /// Ends only at its deadline (or by cancellation, close or failure).
    Sleep,
}
impl Wait {
    fn target(self) -> Option<Handle> {
        match self {
            Self::Semaphore(h) | Self::Event(h) | Self::Lock(h) | Self::Join(h) => Some(h),
            Self::Sleep => None,
        }
    }
}

/// How a wait ended. Every variant is a guest-visible result; the service
/// maps it to the guest's return code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Signaled,
    /// The caller now owns the mutex.
    Acquired,
    Joined(u64),
    /// A sleep reached its deadline.
    Slept,
    Timeout,
    /// The object was closed while the caller waited.
    Deleted,
    /// The mutex owner exited while holding it; nobody owns it now.
    Abandoned,
}

/// A wait or object operation refused at once. Guest-visible except `Block`
/// and `Overflow`, which are host failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitError {
    /// Invalid semaphore counts, including a signal above its maximum.
    Count,
    /// Unknown, closed or (for threads) already exited handle.
    InvalidHandle,
    /// The handle names another kind of object.
    WrongKind,
    /// Relocking an owned mutex, or a thread joining itself.
    Deadlock,
    /// Unlocking a mutex the caller does not own.
    NotOwner,
    /// Closing an owned mutex or a running thread, a second concurrent join,
    /// or a thread that already has a pending wait.
    Busy,
    /// A cap in [`Limits`]; checked before anything is recorded.
    Limit,
    /// A handle or waiter counter would overflow.
    Overflow,
    /// [`Coordinator::block`] failed; nothing was recorded.
    Block(Error),
}

/// A resolved wait handed to the driver for completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    /// The waiting thread.
    pub thread: Handle,
    pub outcome: Outcome,
    /// Driver data recorded with the wait (for example an output address,
    /// revalidated at completion). The table never interprets it.
    pub cookie: u64,
}

/// Lock behavior selected by the pthread adapter; authored mutexes stay error-checking.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MutexKind {
    ErrorChecking,
    Recursive,
    Normal,
}

enum Object {
    Semaphore {
        count: u32,
        max: u32,
    },
    Event {
        reset: Reset,
        signaled: bool,
    },
    Mutex {
        owner: Option<Handle>,
        abandoned: bool,
        kind: MutexKind,
        depth: u32,
    },
    Thread {
        exit: Option<u64>,
        /// The thread has a recorded wait that is not completed yet.
        waiting: bool,
        /// Another thread is joining it.
        joined: bool,
    },
    /// An event queue: signalled like an auto-reset event, but its own kind,
    /// so no event service reaches it.
    Queue {
        pending: bool,
    },
}
struct Waiter<T> {
    thread: Handle,
    on: Wait,
    deadline: Option<Duration>,
    cookie: u64,
    token: T,
    /// Set once, when the wait is resolved; its outcome then sits in `ready`.
    resolved: bool,
}

/// The driver-side wait table. `T` is the parked participant's token:
/// [`WaitToken`] in a session, any value in pure tests. Every operation runs
/// on the driver thread inside a sealed epoch, so `&mut self` orders them and
/// no wake-up can fall between a readiness check and the record.
pub struct Waits<T> {
    limits: Limits,
    next_handle: u64,
    next_waiter: u64,
    objects: BTreeMap<Handle, Object>,
    waiters: BTreeMap<u64, Waiter<T>>,
    /// Pending waiters per object, in arrival order (FIFO wake order).
    queue: BTreeSet<(Handle, u64)>,
    /// Pending deadlines, earliest first.
    deadlines: BTreeSet<(Duration, u64)>,
    /// Resolved waiters and their outcomes in resolution order, awaiting
    /// completion. The outcome is stored only here, so completion never
    /// has to invent one.
    ready: VecDeque<(u64, Outcome)>,
    /// (thread, mutex) for every owned mutex, so an exit visits only its own.
    owned: BTreeSet<(Handle, Handle)>,
}

impl<T> Waits<T> {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            next_handle: 1,
            next_waiter: 0,
            objects: BTreeMap::new(),
            waiters: BTreeMap::new(),
            queue: BTreeSet::new(),
            deadlines: BTreeSet::new(),
            ready: VecDeque::new(),
            owned: BTreeSet::new(),
        }
    }

    /// Creates a counting semaphore. O(log N), bounded by the shared object cap.
    pub fn semaphore(&mut self, count: u32, max: u32) -> Result<Handle, WaitError> {
        if max == 0 || max > i32::MAX as u32 || count > max {
            return Err(WaitError::Count);
        }
        self.insert(Object::Semaphore { count, max })
    }

    /// Adds units without exceeding the maximum, then resolves unit waiters in
    /// FIFO order. Overflow leaves both counts and waiters unchanged.
    /// O(log N + k (log N + log W)) for k <= W awakened waiters, fixed storage.
    pub fn semaphore_signal(&mut self, handle: Handle, units: u32) -> Result<usize, WaitError> {
        let Object::Semaphore { count, max } = self.entry(handle)? else {
            return Err(WaitError::WrongKind);
        };
        if units == 0 || units > *max - *count {
            return Err(WaitError::Count);
        }
        *count += units;
        let mut woken = 0;
        while let Some(id) = self.first(handle) {
            let Object::Semaphore { count, .. } = self.entry(handle)? else {
                return Err(WaitError::WrongKind);
            };
            if *count == 0 {
                break;
            }
            *count -= 1;
            self.wake(id, Outcome::Acquired);
            woken += 1;
        }
        Ok(woken)
    }

    /// O(log N) for N live objects; the object cap is checked first.
    pub fn event(&mut self, reset: Reset, signaled: bool) -> Result<Handle, WaitError> {
        self.insert(Object::Event { reset, signaled })
    }
    pub fn mutex(&mut self) -> Result<Handle, WaitError> {
        self.mutex_with_kind(MutexKind::ErrorChecking)
    }
    pub(crate) fn mutex_with_kind(&mut self, kind: MutexKind) -> Result<Handle, WaitError> {
        self.insert(Object::Mutex {
            owner: None,
            abandoned: false,
            kind,
            depth: 0,
        })
    }
    /// An event queue with no pending event. O(log N).
    pub fn queue(&mut self) -> Result<Handle, WaitError> {
        self.insert(Object::Queue { pending: false })
    }
    /// A guest thread: the caller identity of waits and mutex ownership, and
    /// a join target.
    pub fn thread(&mut self) -> Result<Handle, WaitError> {
        self.insert(Object::Thread {
            exit: None,
            waiting: false,
            joined: false,
        })
    }
    fn insert(&mut self, object: Object) -> Result<Handle, WaitError> {
        if self.objects.len() >= self.limits.objects {
            return Err(WaitError::Limit);
        }
        let handle = Handle::from_raw(self.next_handle).ok_or(WaitError::Overflow)?;
        self.next_handle = self.next_handle.checked_add(1).ok_or(WaitError::Overflow)?;
        self.objects.insert(handle, object);
        Ok(handle)
    }
    fn entry(&mut self, handle: Handle) -> Result<&mut Object, WaitError> {
        self.objects
            .get_mut(&handle)
            .ok_or(WaitError::InvalidHandle)
    }

    /// Signals an event and returns how many waiters it woke, in FIFO order:
    /// a manual event wakes all and stays signalled; an auto event wakes one
    /// and stays unsignalled, or stores the signal if nobody waits (repeated
    /// signals coalesce). An event queue is signalled as an auto event.
    /// O(log N + k log W) for k woken.
    pub fn signal(&mut self, event: Handle) -> Result<usize, WaitError> {
        match &mut *self.entry(event)? {
            Object::Event {
                reset: Reset::Manual,
                signaled,
            } => {
                *signaled = true;
                return Ok(self.wake_all(event, Outcome::Signaled));
            }
            Object::Event { .. } | Object::Queue { .. } => {}
            _ => return Err(WaitError::WrongKind),
        }
        match self.first(event) {
            Some(id) => {
                self.wake(id, Outcome::Signaled);
                Ok(1)
            }
            None => {
                if let Object::Event { signaled: set, .. } | Object::Queue { pending: set } =
                    &mut *self.entry(event)?
                {
                    *set = true;
                }
                Ok(0)
            }
        }
    }
    /// Clears an event's signal or a queue's pending event. O(log N).
    pub fn reset(&mut self, event: Handle) -> Result<(), WaitError> {
        match &mut *self.entry(event)? {
            Object::Event { signaled: set, .. } | Object::Queue { pending: set } => {
                *set = false;
                Ok(())
            }
            _ => Err(WaitError::WrongKind),
        }
    }
    /// Releases a mutex the caller owns and hands it to the longest waiter,
    /// which owns it from now on (exactly one owner at any time). Returns
    /// whether a waiter was woken. O(log N + log W).
    pub fn unlock(&mut self, mutex: Handle, caller: Handle) -> Result<bool, WaitError> {
        let Object::Mutex { owner, .. } = &*self.entry(mutex)? else {
            return Err(WaitError::WrongKind);
        };
        if *owner != Some(caller) {
            return Err(WaitError::NotOwner);
        }
        if let Object::Mutex { depth, .. } = self.entry(mutex)?
            && *depth > 1
        {
            *depth -= 1;
            return Ok(false);
        }
        self.owned.remove(&(caller, mutex));
        let next = self.first(mutex).map(|id| (id, self.waiters[&id].thread));
        if let Some((_, thread)) = next {
            self.owned.insert((thread, mutex));
        }
        if let Object::Mutex { owner, depth, .. } = &mut *self.entry(mutex)? {
            *owner = next.map(|(_, thread)| thread);
            *depth = u32::from(next.is_some());
        }
        if let Some((id, _)) = next {
            self.wake(id, Outcome::Acquired);
        }
        Ok(next.is_some())
    }
    /// Records a thread's exit with its value. Every mutex it owns becomes
    /// permanently abandoned and wakes its waiters with `Abandoned`; a pending
    /// joiner receives the value and the thread handle is released. A thread
    /// with a pending wait cannot exit (`Busy`). Returns the waiters woken.
    /// O(log N + m (log N + k log W)) for m owned mutexes.
    pub fn exit(&mut self, thread: Handle, value: u64) -> Result<usize, WaitError> {
        match &mut *self.entry(thread)? {
            Object::Thread { exit: Some(_), .. } => return Err(WaitError::InvalidHandle),
            Object::Thread { waiting: true, .. } => return Err(WaitError::Busy),
            Object::Thread { exit, .. } => *exit = Some(value),
            _ => return Err(WaitError::WrongKind),
        }
        let mut woken = 0;
        while let Some(&(_, mutex)) = self
            .owned
            .range((thread, Handle::MIN)..=(thread, Handle::MAX))
            .next()
        {
            self.owned.remove(&(thread, mutex));
            if let Some(Object::Mutex {
                owner,
                abandoned,
                depth,
                ..
            }) = self.objects.get_mut(&mutex)
            {
                *owner = None;
                *abandoned = true;
                *depth = 0;
            }
            woken += self.wake_all(mutex, Outcome::Abandoned);
        }
        if let Some(id) = self.first(thread) {
            self.wake(id, Outcome::Joined(value));
            self.objects.remove(&thread);
            woken += 1;
        }
        Ok(woken)
    }
    /// Removes a thread object that never ran: no exit is recorded and no
    /// value invented. `Busy` if anyone waits on or joins it, `WrongKind`
    /// for another object or an exited thread. O(log N).
    pub fn discard(&mut self, thread: Handle) -> Result<(), WaitError> {
        match *self.entry(thread)? {
            Object::Thread {
                exit: None,
                waiting: false,
                joined: false,
            } => {}
            Object::Thread { exit: None, .. } => return Err(WaitError::Busy),
            _ => return Err(WaitError::WrongKind),
        }
        if self.first(thread).is_some() {
            return Err(WaitError::Busy);
        }
        self.objects.remove(&thread);
        Ok(())
    }
    /// Deletes an object. Waiters on an event or a queue wake with
    /// `Deleted`. An owned mutex and a running thread are `Busy` (detach is
    /// unsupported); an exited thread that was never joined is reaped.
    /// Returns the waiters woken. O(log N + k log W).
    pub fn close(&mut self, handle: Handle) -> Result<usize, WaitError> {
        match *self.entry(handle)? {
            Object::Semaphore { .. } | Object::Event { .. } | Object::Queue { .. } => {}
            Object::Mutex { owner: Some(_), .. } | Object::Thread { exit: None, .. } => {
                return Err(WaitError::Busy);
            }
            Object::Mutex { .. } | Object::Thread { .. } => {}
        }
        let woken = self.wake_all(handle, Outcome::Deleted);
        self.objects.remove(&handle);
        Ok(woken)
    }

    /// Starts a wait for `caller` at monotonic time `now`. Readiness wins
    /// over an expired deadline; a deadline at or before `now` that is not
    /// ready is `Timeout` (`Slept` for a sleep). Both answer at once
    /// (`Ok(Some(outcome))`) and `block` is not called. Otherwise the caps are
    /// checked, `block` parks the participant and its token is recorded
    /// (`Ok(None)`); the participant gets its answer from
    /// [`Waits::complete_ready`] in a later epoch. Any `Err` records nothing.
    /// O(log N + log W).
    pub fn wait(
        &mut self,
        caller: Handle,
        on: Wait,
        deadline: Option<Duration>,
        now: Duration,
        cookie: u64,
        block: impl FnOnce() -> Result<T, Error>,
    ) -> Result<Option<Outcome>, WaitError> {
        match *self.entry(caller)? {
            Object::Thread { exit: Some(_), .. } => return Err(WaitError::InvalidHandle),
            Object::Thread { waiting: true, .. } => return Err(WaitError::Busy),
            Object::Thread { .. } => {}
            _ => return Err(WaitError::WrongKind),
        }
        if let Some(outcome) = self.poll(caller, on)? {
            return Ok(Some(outcome));
        }
        if deadline.is_some_and(|deadline| deadline <= now) {
            return Ok(Some(if on == Wait::Sleep {
                Outcome::Slept
            } else {
                Outcome::Timeout
            }));
        }
        if self.waiters.len() >= self.limits.waiters {
            return Err(WaitError::Limit);
        }
        let target = on.target();
        let id = self.next_waiter;
        let next = id.checked_add(1).ok_or(WaitError::Overflow)?;
        let token = block().map_err(WaitError::Block)?;
        self.next_waiter = next;
        self.waiters.insert(
            id,
            Waiter {
                thread: caller,
                on,
                deadline,
                cookie,
                token,
                resolved: false,
            },
        );
        if let Some(target) = target {
            self.queue.insert((target, id));
            if let (Wait::Join(_), Object::Thread { joined, .. }) = (on, self.entry(target)?) {
                *joined = true;
            }
        }
        if let Some(deadline) = deadline {
            self.deadlines.insert((deadline, id));
        }
        if let Object::Thread { waiting, .. } = &mut *self.entry(caller)? {
            *waiting = true;
        }
        Ok(None)
    }
    /// The immediate answer of a wait, if it has one; consumes what it takes
    /// (an auto signal, a free mutex, an exited thread).
    fn poll(&mut self, caller: Handle, on: Wait) -> Result<Option<Outcome>, WaitError> {
        let Some(target) = on.target() else {
            return Ok(None);
        };
        if matches!(on, Wait::Join(_)) && target == caller {
            return Err(WaitError::Deadlock);
        }
        let entry = self
            .objects
            .get_mut(&target)
            .ok_or(WaitError::InvalidHandle)?;
        match (on, entry) {
            (Wait::Semaphore(_), Object::Semaphore { count, .. }) => {
                if *count == 0 {
                    return Ok(None);
                }
                *count -= 1;
                Ok(Some(Outcome::Acquired))
            }
            (Wait::Event(_), Object::Event { reset, signaled }) => {
                if !*signaled {
                    return Ok(None);
                }
                *signaled = *reset == Reset::Manual;
                Ok(Some(Outcome::Signaled))
            }
            (Wait::Event(_), Object::Queue { pending }) => {
                Ok(std::mem::take(pending).then_some(Outcome::Signaled))
            }
            (
                Wait::Lock(_),
                Object::Mutex {
                    abandoned: true, ..
                },
            ) => Ok(Some(Outcome::Abandoned)),
            (
                Wait::Lock(_),
                Object::Mutex {
                    owner, kind, depth, ..
                },
            ) => match *owner {
                Some(owner) if owner == caller => match kind {
                    MutexKind::Recursive => {
                        if *depth == i32::MAX as u32 {
                            return Err(WaitError::Limit);
                        }
                        *depth += 1;
                        Ok(Some(Outcome::Acquired))
                    }
                    MutexKind::Normal => Ok(None),
                    MutexKind::ErrorChecking => Err(WaitError::Deadlock),
                },
                Some(_) => Ok(None),
                None => {
                    *owner = Some(caller);
                    *depth = 1;
                    self.owned.insert((caller, target));
                    Ok(Some(Outcome::Acquired))
                }
            },
            (
                Wait::Join(_),
                Object::Thread {
                    exit: Some(value), ..
                },
            ) => {
                let value = *value;
                self.objects.remove(&target);
                Ok(Some(Outcome::Joined(value)))
            }
            (Wait::Join(_), Object::Thread { joined: true, .. }) => Err(WaitError::Busy),
            (Wait::Join(_), Object::Thread { .. }) => Ok(None),
            _ => Err(WaitError::WrongKind),
        }
    }

    /// Resolves every pending wait whose deadline is at or before `now`
    /// (`Timeout`, or `Slept` for a sleep). Call it with the clock reading of
    /// the sealed epoch before serving its requests. O(log W) per waiter.
    pub fn expire(&mut self, now: Duration) -> usize {
        let mut expired = 0;
        while let Some(&(deadline, id)) = self.deadlines.first()
            && deadline <= now
        {
            self.deadlines.pop_first();
            let sleep = self.waiters.get(&id).is_some_and(|w| w.on == Wait::Sleep);
            let outcome = if sleep {
                Outcome::Slept
            } else {
                Outcome::Timeout
            };
            expired += usize::from(self.wake(id, outcome));
        }
        expired
    }
    /// The earliest pending deadline: when the driver must next seal an epoch
    /// to expire waits. O(log W).
    pub fn next_deadline(&self) -> Option<Duration> {
        self.deadlines.first().map(|&(deadline, _)| deadline)
    }
    /// Whether resolved waits await completion: the driver must seal another
    /// epoch even if no participant calls an import.
    pub fn has_ready(&self) -> bool {
        !self.ready.is_empty()
    }
    /// The kind of a live object; `None` for an unknown or closed handle.
    /// O(log N).
    pub fn kind(&self, handle: Handle) -> Option<Kind> {
        self.objects.get(&handle).map(|object| match object {
            Object::Semaphore { .. } => Kind::Semaphore,
            Object::Event { .. } => Kind::Event,
            Object::Mutex { .. } => Kind::Mutex,
            Object::Thread { .. } => Kind::Thread,
            Object::Queue { .. } => Kind::Queue,
        })
    }
    /// Whether another thread is joining `thread`; false for any other
    /// object. O(log N).
    pub fn joined(&self, thread: Handle) -> bool {
        matches!(
            self.objects.get(&thread),
            Some(Object::Thread { joined: true, .. })
        )
    }
    /// Recorded waits, pending or resolved, not yet completed.
    pub fn waiting(&self) -> usize {
        self.waiters.len()
    }

    /// Hands every resolved waiter not refused by `skip` to `finish`, in
    /// resolution order, and returns how many completed. A waiter `finish`
    /// refuses (handing its token back) stays first in line and the error is
    /// returned with the count completed before it; skipped ones stay in
    /// order. Each resolved waiter is handed over until one `finish` succeeds,
    /// and never again. O(R log W) map work for R resolved, plus O(F) queue
    /// removal per completion for F skipped waiters ahead of it.
    pub fn complete_with<E>(
        &mut self,
        skip: impl Fn(&T) -> bool,
        mut finish: impl FnMut(T, Completion) -> Result<(), (T, E)>,
    ) -> Result<usize, (usize, E)> {
        let mut index = 0;
        let mut done = 0;
        while let Some(&(id, outcome)) = self.ready.get(index) {
            if self.waiters.get(&id).is_some_and(|w| skip(&w.token)) {
                index += 1;
                continue;
            }
            self.ready.remove(index);
            // Every ready id keeps its waiter until it completes or is drained.
            let Some(mut waiter) = self.waiters.remove(&id) else {
                debug_assert!(false, "resolved wait without a waiter");
                continue;
            };
            let completion = Completion {
                thread: waiter.thread,
                outcome,
                cookie: waiter.cookie,
            };
            match finish(waiter.token, completion) {
                Ok(()) => {
                    if let Some(Object::Thread { waiting, .. }) =
                        self.objects.get_mut(&completion.thread)
                    {
                        *waiting = false;
                    }
                    done += 1;
                }
                Err((token, error)) => {
                    waiter.token = token;
                    self.waiters.insert(id, waiter);
                    self.ready.insert(index, (id, outcome));
                    return Err((done, error));
                }
            }
        }
        Ok(done)
    }

    /// Removes every recorded wait and returns the tokens. For after
    /// [`Coordinator::cancel`], `close` or `abort` only: a live session ends
    /// with `ParticipantLost` when an uncompleted token is dropped. Object
    /// state stays (a mutex handed to a resolved waiter stays owned). O(N + W).
    pub fn drain(&mut self) -> Vec<T> {
        self.queue.clear();
        self.deadlines.clear();
        self.ready.clear();
        for object in self.objects.values_mut() {
            if let Object::Thread {
                waiting, joined, ..
            } = object
            {
                *waiting = false;
                *joined = false;
            }
        }
        std::mem::take(&mut self.waiters)
            .into_values()
            .map(|w| w.token)
            .collect()
    }

    fn first(&self, target: Handle) -> Option<u64> {
        self.queue
            .range((target, 0)..=(target, u64::MAX))
            .next()
            .map(|&(_, id)| id)
    }
    fn wake_all(&mut self, target: Handle, outcome: Outcome) -> usize {
        let mut woken = 0;
        // `wake` removes each entry it resolves; an entry it cannot resolve
        // would be stale, and stopping there can never spin.
        while let Some(id) = self.first(target)
            && self.wake(id, outcome)
        {
            woken += 1;
        }
        woken
    }
    /// Resolves one pending waiter exactly once: removes it from its queue
    /// and the deadlines and appends it to `ready`. Returns whether it did;
    /// a resolved waiter is never resolved again. O(log W + log N).
    fn wake(&mut self, id: u64, outcome: Outcome) -> bool {
        let Some(waiter) = self.waiters.get_mut(&id) else {
            return false;
        };
        if waiter.resolved {
            return false;
        }
        waiter.resolved = true;
        let (target, deadline, on) = (waiter.on.target(), waiter.deadline, waiter.on);
        if let Some(deadline) = deadline {
            self.deadlines.remove(&(deadline, id));
        }
        if let Some(target) = target {
            self.queue.remove(&(target, id));
            if let (Wait::Join(_), Some(Object::Thread { joined, .. })) =
                (on, self.objects.get_mut(&target))
            {
                *joined = false;
            }
        }
        self.ready.push_back((id, outcome));
        true
    }
}

impl Waits<WaitToken> {
    /// Completes every resolved wait whose participant was blocked before
    /// this sealed epoch, in resolution order, and returns how many. For
    /// each, `reply` runs in its own [`Coordinator::service`] call and its
    /// reply goes to [`Coordinator::complete`]. `reply` revalidates the
    /// result destination with `check` and turns a guest fault (a destination
    /// that is no longer mapped or writable) into a guest error code in its
    /// `Ok` reply; it must not return `Err` for that. `Err` from `reply` is a
    /// host failure (for example a copy that failed after a passed check):
    /// completion stops there, the error comes back with the count done so
    /// far, and the driver ends the session with [`Coordinator::abort`].
    /// Waits blocked in this epoch cannot complete yet; they stay resolved
    /// for the next epoch (see [`Waits::has_ready`]). A refused wait keeps its
    /// token; after `Cancelled` or `Closed`, call [`Waits::drain`].
    /// O(P + R log W) plus the services; queue removal is bounded by the at
    /// most `MAX_PARTICIPANTS` waits skipped in this epoch.
    pub fn complete_ready<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        mut reply: impl FnMut(&mut ServiceAccess<'_, P>, Completion) -> Result<Reply, Error>,
    ) -> Result<usize, (usize, Error)> {
        // A participant with a request in this epoch was blocked in it.
        let fresh = sealed
            .requests()
            .fold(0u64, |set, (id, _)| set | 1 << id.index());
        self.complete_with(
            |token| token.belongs_to(coordinator) && fresh & 1 << token.participant().index() != 0,
            |token, completion| match coordinator
                .check_completion(sealed, &token)
                .and_then(|()| coordinator.service(sealed, |access| reply(access, completion)))
            {
                Ok(answer) => coordinator.complete(sealed, token, answer),
                Err(error) => Err((token, error)),
            },
        )
    }
}

/// A guest timeout as the service decoded it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timeout {
    Infinite,
    /// Relative to the wait start, in monotonic time.
    After(Duration),
    /// An absolute wall time in nanoseconds since the Unix epoch, converted
    /// once, at wait start, to a monotonic deadline.
    AtWall(u64),
}

/// The current monotonic time of the guest clock.
pub fn now(clock: &GuestClock) -> Result<Duration, nw_kernel::Error> {
    clock.read(Domain::Monotonic).map(Duration::from_nanos)
}

/// The wait start time and monotonic deadline of `timeout`, read once. Later
/// wall-clock changes never move the result. A relative deadline that does
/// not fit is `Overflow` (never saturated); a wall time already passed is an
/// expired deadline; no wall origin is `NotStarted`. O(1).
pub fn deadline(
    clock: &GuestClock,
    timeout: Timeout,
) -> Result<(Duration, Option<Duration>), nw_kernel::Error> {
    // Convert a wall time before reading `now`, so a passed wall time (clamped
    // to the clock at conversion) is never after `now`.
    let wall = match timeout {
        Timeout::AtWall(ns) => Some(clock.wall_deadline(ns)?),
        _ => None,
    };
    let now = now(clock)?;
    let deadline = match timeout {
        Timeout::Infinite => None,
        Timeout::After(after) => {
            let ns = now
                .as_nanos()
                .checked_add(after.as_nanos())
                .and_then(|ns| u64::try_from(ns).ok())
                .ok_or(nw_kernel::Error::Overflow)?;
            Some(Duration::from_nanos(ns))
        }
        Timeout::AtWall(_) => wall,
    };
    Ok((now, deadline))
}

#[cfg(test)]
#[path = "waits_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "waits_semaphore_tests.rs"]
mod semaphore_tests;
