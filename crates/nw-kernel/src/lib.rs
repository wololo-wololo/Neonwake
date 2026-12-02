#![forbid(unsafe_code)]
//! Synthetic M0 service semantics, not console ABI entry points.
mod filesystem;
#[cfg(test)]
mod tests;
mod waits;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use waits::{WaitKey, Waits};

static NEXT: AtomicU64 = AtomicU64::new(1);
fn next() -> Result<u64, Error> {
    NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .map_err(|_| Error::Overflow)
}
macro_rules! handle {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        pub struct $name(u64);
    };
}
handle!(EventHandle);
handle!(MutexHandle);
handle!(ThreadHandle);
handle!(TlsKey);
handle!(CancelHandle);
handle!(FileHandle);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidHandle,
    Closed,
    Shutdown,
    Cancelled,
    Timeout,
    Overflow,
    Busy,
    NotOwner,
    RecursiveLock,
    OwnerDied,
    SelfJoin,
    ThreadPanicked,
    UnsupportedService,
    InvalidPath,
    AlreadyExists,
    TooLarge,
    Host(i32),
    Poisoned,
}
fn host(e: std::io::Error) -> Error {
    Error::Host(e.raw_os_error().unwrap_or(-1))
}
fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, Error> {
    m.lock().map_err(|_| Error::Poisoned)
}
/// For cleanup that must finish even if another thread panicked. Only use it
/// where each update is valid without any interrupted one.
fn recover<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
fn start_thread(body: impl FnOnce() + Send + 'static) -> std::io::Result<JoinHandle<()>> {
    #[cfg(test)]
    if tests::FAIL_SPAWN.get() {
        return Err(std::io::Error::other("injected spawn failure"));
    }
    thread::Builder::new().name("nw-worker".into()).spawn(body)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reset {
    Manual,
    Auto,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadState {
    Created,
    Running,
    Exited,
}
struct Event {
    reset: Reset,
    signaled: bool,
}
struct GuestMutex {
    owner: Option<ThreadHandle>,
    died: bool,
}
struct Worker {
    state: ThreadState,
    native: Option<thread::ThreadId>,
    join: Option<JoinHandle<()>>,
    result: Option<Result<u64, Error>>,
    /// TLS keys it has a value for. The values are in `State::keys`.
    tls: BTreeSet<TlsKey>,
    /// Mutexes it holds, so that its exit doesn't have to check them all.
    owned: BTreeSet<MutexHandle>,
}
struct State {
    closing: bool,
    waits: Waits,
    /// Workers that haven't exited yet, including any removed from `workers`.
    running: usize,
    active_io: usize,
    manual: Option<Duration>,
    events: BTreeMap<EventHandle, Event>,
    mutexes: BTreeMap<MutexHandle, GuestMutex>,
    cancelled: BTreeMap<CancelHandle, bool>,
    workers: BTreeMap<ThreadHandle, Worker>,
    /// Each TLS key's values, so that freeing one only visits their threads.
    keys: BTreeMap<TlsKey, BTreeMap<ThreadHandle, u64>>,
    mounts: BTreeMap<String, BTreeMap<String, Arc<File>>>,
    files: BTreeMap<FileHandle, Arc<File>>,
}
impl State {
    /// Call when a woken thread gives up. If what it waited for is still
    /// available, the next thread must get the wake-up instead.
    fn pass_on(&mut self, key: Option<WaitKey>) {
        let available = match key {
            Some(WaitKey::Event(id)) => self.events.get(&id).is_some_and(|e| e.signaled),
            Some(WaitKey::Mutex(id)) => self.mutexes.get(&id).is_some_and(|m| m.owner.is_none()),
            // Every waiter for these is woken at once.
            Some(WaitKey::Worker(_) | WaitKey::Cancel(_)) | None => false,
        };
        if let Some(key) = key.filter(|_| available) {
            self.waits.wake_one(key);
        }
    }
}
struct Hub {
    state: Mutex<State>,
    /// Wakes only the kernel's owner, when a worker or file operation finishes.
    idle: Condvar,
    start: Instant,
    #[cfg(test)]
    changed: Condvar,
}

/// Owns worker joins. Explicit shutdown supports deadlines; Drop requests stop and
/// joins remaining workers. Workers must obey cooperative cancellation; no force kill.
pub struct Kernel {
    services: Services,
    _owner: std::marker::PhantomData<std::rc::Rc<()>>,
}
#[derive(Clone)]
pub struct Services(Arc<Hub>);
pub struct ThreadContext {
    services: Services,
    id: ThreadHandle,
    _owner: std::marker::PhantomData<std::rc::Rc<()>>,
}
impl ThreadContext {
    pub fn id(&self) -> ThreadHandle {
        self.id
    }
    pub fn services(&self) -> &Services {
        &self.services
    }
    /// Starts another worker, owned by the same kernel. Fails after shutdown starts.
    pub fn spawn(
        &self,
        task: impl FnOnce(ThreadContext) -> Result<u64, Error> + Send + 'static,
    ) -> Result<ThreadHandle, Error> {
        self.services.spawn(task)
    }
    pub fn stopping(&self) -> bool {
        self.services.0.state.lock().map_or(true, |s| s.closing)
    }
    pub fn tls_set(&self, key: TlsKey, value: u64) -> Result<(), Error> {
        let mut guard = lock(&self.services.0.state)?;
        let s = &mut *guard;
        let values = s.keys.get_mut(&key).ok_or(Error::InvalidHandle)?;
        let worker = s.workers.get_mut(&self.id).ok_or(Error::InvalidHandle)?;
        worker.tls.insert(key);
        values.insert(self.id, value);
        Ok(())
    }
    pub fn tls_get(&self, key: TlsKey) -> Result<Option<u64>, Error> {
        let s = lock(&self.services.0.state)?;
        let values = s.keys.get(&key).ok_or(Error::InvalidHandle)?;
        if !s.workers.contains_key(&self.id) {
            return Err(Error::InvalidHandle);
        }
        Ok(values.get(&self.id).copied())
    }
    pub fn mutex_lock(
        &self,
        h: MutexHandle,
        deadline: Option<Duration>,
        cancel: Option<CancelHandle>,
    ) -> Result<(), Error> {
        self.services.mutex_lock(self.id, h, deadline, cancel)
    }
    pub fn mutex_unlock(&self, h: MutexHandle) -> Result<(), Error> {
        self.services.mutex_unlock(self.id, h)
    }
}

impl Default for Kernel {
    fn default() -> Self {
        Self::new(false)
    }
}
impl Kernel {
    pub fn new(manual_clock: bool) -> Self {
        Self {
            services: Services(Arc::new(Hub {
                state: Mutex::new(State {
                    closing: false,
                    waits: Waits::default(),
                    running: 0,
                    active_io: 0,
                    manual: manual_clock.then_some(Duration::ZERO),
                    events: BTreeMap::new(),
                    mutexes: BTreeMap::new(),
                    cancelled: BTreeMap::new(),
                    workers: BTreeMap::new(),
                    keys: BTreeMap::new(),
                    mounts: BTreeMap::new(),
                    files: BTreeMap::new(),
                }),
                idle: Condvar::new(),
                start: Instant::now(),
                #[cfg(test)]
                changed: Condvar::new(),
            })),
            _owner: std::marker::PhantomData,
        }
    }
    pub fn services(&self) -> Services {
        self.services.clone()
    }
    pub fn spawn(
        &self,
        task: impl FnOnce(ThreadContext) -> Result<u64, Error> + Send + 'static,
    ) -> Result<ThreadHandle, Error> {
        self.services.spawn(task)
    }
    /// Timeout is real monotonic time even when the service clock is manual.
    /// On timeout the owner retains every outstanding join; retry after release.
    pub fn shutdown(&self, timeout: Duration) -> Result<(), Error> {
        let deadline = Instant::now().checked_add(timeout).ok_or(Error::Overflow)?;
        drop(lock(&self.services.0.state)?);
        self.stop(Some(deadline))
    }
    /// Stops new work and waits until every worker and file operation finishes.
    /// Only then does it take any worker, so exited ones stay joinable until then.
    fn stop(&self, deadline: Option<Instant>) -> Result<(), Error> {
        let hub = &self.services.0;
        let mut s = recover(&hub.state);
        s.closing = true;
        s.waits.wake_everyone();
        while s.active_io != 0 || s.running != 0 {
            s = match deadline {
                None => hub.idle.wait(s).unwrap_or_else(PoisonError::into_inner),
                Some(deadline) => {
                    let remaining = deadline
                        .checked_duration_since(Instant::now())
                        .ok_or(Error::Timeout)?;
                    hub.idle
                        .wait_timeout(s, remaining)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
        let workers = std::mem::take(&mut s.workers);
        let files = std::mem::take(&mut s.files);
        let mounts = std::mem::take(&mut s.mounts);
        s.events.clear();
        s.mutexes.clear();
        s.keys.clear();
        s.cancelled.clear();
        drop(s);
        drop(files);
        drop(mounts);
        // Kernel is !Send, so this never runs inside a managed worker. Join every
        // thread before reporting a failure, so that none is detached.
        let mut result = Ok(());
        for join in workers.into_values().filter_map(|worker| worker.join) {
            if join.join().is_err() {
                result = Err(Error::ThreadPanicked);
            }
        }
        result
    }
}
impl Drop for Kernel {
    fn drop(&mut self) {
        let _ = self.stop(None);
    }
}

impl Services {
    fn open(s: &State) -> Result<(), Error> {
        if s.closing {
            Err(Error::Shutdown)
        } else {
            Ok(())
        }
    }
    fn spawn(
        &self,
        task: impl FnOnce(ThreadContext) -> Result<u64, Error> + Send + 'static,
    ) -> Result<ThreadHandle, Error> {
        // If the thread can't start, dropping the task may run code that uses
        // the kernel. This copy is declared before `s`, so it's dropped after
        // the lock is released. Otherwise, the worker takes the task from it.
        let task = Arc::new(Mutex::new(Some(task)));
        // Held until the join handle is stored, so the worker can't exit first
        // and shutdown can't miss it.
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        let id = ThreadHandle(next()?);
        let services = self.clone();
        let slot = task.clone();
        let join = start_thread(move || {
            let task = recover(&slot).take();
            if let Some(task) = task {
                services.run(id, task);
            }
        })
        .map_err(host)?;
        s.running += 1;
        s.workers.insert(
            id,
            Worker {
                state: ThreadState::Created,
                native: None,
                join: Some(join),
                result: None,
                tls: BTreeSet::new(),
                owned: BTreeSet::new(),
            },
        );
        Ok(id)
    }
    /// Body of a worker thread. Nothing in it can unwind past the exit record.
    fn run(self, id: ThreadHandle, task: impl FnOnce(ThreadContext) -> Result<u64, Error>) {
        if let Some(worker) = recover(&self.0.state).workers.get_mut(&id) {
            worker.state = ThreadState::Running;
            worker.native = Some(thread::current().id());
        }
        let context = ThreadContext {
            services: self.clone(),
            id,
            _owner: std::marker::PhantomData,
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task(context)))
            .unwrap_or_else(|payload| {
                // Dropping the payload could panic again and skip the exit record.
                std::mem::forget(payload);
                Err(Error::ThreadPanicked)
            });
        let mut guard = recover(&self.0.state);
        let s = &mut *guard;
        if let Some(worker) = s.workers.get_mut(&id) {
            for key in std::mem::take(&mut worker.tls) {
                if let Some(values) = s.keys.get_mut(&key) {
                    values.remove(&id);
                }
            }
            worker.result = Some(result);
            worker.state = ThreadState::Exited;
            for id in std::mem::take(&mut worker.owned) {
                if let Some(mutex) = s.mutexes.get_mut(&id) {
                    mutex.owner = None;
                    mutex.died = true;
                }
                s.waits.wake_all(WaitKey::Mutex(id));
            }
        }
        s.waits.wake_all(WaitKey::Worker(id));
        s.running -= 1;
        self.0.idle.notify_all();
    }
    fn now_locked(&self, s: &State) -> Duration {
        s.manual.unwrap_or_else(|| self.0.start.elapsed())
    }
    pub fn now(&self) -> Result<Duration, Error> {
        Ok(self.now_locked(&*lock(&self.0.state)?))
    }
    pub fn deadline_after(&self, duration: Duration) -> Result<Duration, Error> {
        self.now()?.checked_add(duration).ok_or(Error::Overflow)
    }
    pub fn advance(&self, duration: Duration) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        let time = s.manual.as_mut().ok_or(Error::UnsupportedService)?;
        *time = time.checked_add(duration).ok_or(Error::Overflow)?;
        let now = *time;
        s.waits.wake_due(now);
        Ok(())
    }
    fn interrupt(s: &State, cancel: Option<CancelHandle>) -> Result<(), Error> {
        Self::open(s)?;
        if let Some(id) = cancel
            && *s.cancelled.get(&id).ok_or(Error::InvalidHandle)?
        {
            return Err(Error::Cancelled);
        }
        Ok(())
    }
    /// Blocks until `ready` returns a value or an error. It is checked before
    /// the deadline, so readiness wins over an expired one.
    fn wait_until<'a, T>(
        &'a self,
        mut s: MutexGuard<'a, State>,
        key: Option<WaitKey>,
        deadline: Option<Duration>,
        cancel: Option<CancelHandle>,
        mut ready: impl FnMut(&mut State) -> Result<Option<T>, Error>,
    ) -> Result<T, Error> {
        let keys = [key, cancel.map(WaitKey::Cancel)];
        loop {
            let remaining = match ready(&mut s) {
                Ok(Some(value)) => return Ok(value),
                Ok(None) => deadline
                    .map(|time| {
                        time.checked_sub(self.now_locked(&s))
                            .filter(|left| !left.is_zero())
                            .ok_or(Error::Timeout)
                    })
                    .transpose(),
                Err(error) => Err(error),
            };
            let remaining = match remaining {
                Ok(remaining) => remaining,
                Err(error) => {
                    s.pass_on(key);
                    return Err(error);
                }
            };
            let manual = s.manual.is_some();
            let waiter = s.waits.register(keys, deadline.filter(|_| manual))?;
            #[cfg(test)]
            self.0.changed.notify_all();
            s = match remaining.filter(|_| !manual) {
                Some(left) => {
                    let result = waiter.wake.wait_timeout(s, left);
                    result.map_err(|_| Error::Poisoned)?.0
                }
                None => waiter.wake.wait(s).map_err(|_| Error::Poisoned)?,
            };
            s.waits.unregister(&waiter);
        }
    }
    pub fn cancel_token(&self) -> Result<CancelHandle, Error> {
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        let id = CancelHandle(next()?);
        s.cancelled.insert(id, false);
        Ok(id)
    }
    pub fn cancel(&self, id: CancelHandle) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        *s.cancelled.get_mut(&id).ok_or(Error::InvalidHandle)? = true;
        s.waits.wake_all(WaitKey::Cancel(id));
        Ok(())
    }
    pub fn close_cancel(&self, id: CancelHandle) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        s.cancelled.remove(&id).ok_or(Error::InvalidHandle)?;
        s.waits.wake_all(WaitKey::Cancel(id));
        Ok(())
    }
    pub fn event(&self, reset: Reset, signaled: bool) -> Result<EventHandle, Error> {
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        let id = EventHandle(next()?);
        s.events.insert(id, Event { reset, signaled });
        Ok(id)
    }
    pub fn signal(&self, id: EventHandle) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        let event = s.events.get_mut(&id).ok_or(Error::InvalidHandle)?;
        event.signaled = true;
        match event.reset {
            Reset::Manual => s.waits.wake_all(WaitKey::Event(id)),
            Reset::Auto => {
                s.waits.wake_one(WaitKey::Event(id));
            }
        }
        Ok(())
    }
    pub fn reset(&self, id: EventHandle) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        s.events.get_mut(&id).ok_or(Error::InvalidHandle)?.signaled = false;
        Ok(())
    }
    pub fn close_event(&self, id: EventHandle) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        s.events.remove(&id).ok_or(Error::InvalidHandle)?;
        s.waits.wake_all(WaitKey::Event(id));
        Ok(())
    }
    pub fn wait_event(
        &self,
        id: EventHandle,
        deadline: Option<Duration>,
        cancel: Option<CancelHandle>,
    ) -> Result<(), Error> {
        let s = lock(&self.0.state)?;
        Self::open(&s)?;
        if !s.events.contains_key(&id) {
            return Err(Error::InvalidHandle);
        }
        self.wait_until(s, Some(WaitKey::Event(id)), deadline, cancel, |s| {
            Self::interrupt(s, cancel)?;
            let e = s.events.get_mut(&id).ok_or(Error::Closed)?;
            if !e.signaled {
                return Ok(None);
            }
            e.signaled = e.reset == Reset::Manual;
            Ok(Some(()))
        })
    }
    pub fn sleep_until(
        &self,
        deadline: Duration,
        cancel: Option<CancelHandle>,
    ) -> Result<(), Error> {
        let s = lock(&self.0.state)?;
        let result = self.wait_until(s, None, Some(deadline), cancel, |s| {
            Self::interrupt(s, cancel)?;
            Ok((self.now_locked(s) >= deadline).then_some(()))
        });
        match result {
            // The deadline passed just after it was checked.
            Err(Error::Timeout) => Ok(()),
            other => other,
        }
    }
    pub fn mutex(&self) -> Result<MutexHandle, Error> {
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        let id = MutexHandle(next()?);
        s.mutexes.insert(
            id,
            GuestMutex {
                owner: None,
                died: false,
            },
        );
        Ok(id)
    }
    pub fn close_mutex(&self, id: MutexHandle) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        if s.mutexes
            .get(&id)
            .ok_or(Error::InvalidHandle)?
            .owner
            .is_some()
        {
            return Err(Error::Busy);
        }
        s.mutexes.remove(&id);
        s.waits.wake_all(WaitKey::Mutex(id));
        Ok(())
    }
    fn mutex_lock(
        &self,
        owner: ThreadHandle,
        id: MutexHandle,
        deadline: Option<Duration>,
        cancel: Option<CancelHandle>,
    ) -> Result<(), Error> {
        let s = lock(&self.0.state)?;
        Self::open(&s)?;
        if !s.mutexes.contains_key(&id) {
            return Err(Error::InvalidHandle);
        }
        self.wait_until(s, Some(WaitKey::Mutex(id)), deadline, cancel, |s| {
            Self::interrupt(s, cancel)?;
            let m = s.mutexes.get_mut(&id).ok_or(Error::Closed)?;
            if m.died {
                return Err(Error::OwnerDied);
            }
            if m.owner == Some(owner) {
                return Err(Error::RecursiveLock);
            }
            if m.owner.is_some() {
                return Ok(None);
            }
            let worker = s.workers.get_mut(&owner).ok_or(Error::InvalidHandle)?;
            worker.owned.insert(id);
            m.owner = Some(owner);
            Ok(Some(()))
        })
    }
    fn mutex_unlock(&self, owner: ThreadHandle, id: MutexHandle) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        let m = s.mutexes.get_mut(&id).ok_or(Error::InvalidHandle)?;
        if m.owner != Some(owner) {
            return Err(Error::NotOwner);
        }
        m.owner = None;
        if let Some(worker) = s.workers.get_mut(&owner) {
            worker.owned.remove(&id);
        }
        s.waits.wake_one(WaitKey::Mutex(id));
        Ok(())
    }
    pub fn tls_key(&self) -> Result<TlsKey, Error> {
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        let id = TlsKey(next()?);
        s.keys.insert(id, BTreeMap::new());
        Ok(id)
    }
    pub fn free_tls_key(&self, id: TlsKey) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        let values = s.keys.remove(&id).ok_or(Error::InvalidHandle)?;
        for thread in values.keys() {
            if let Some(worker) = s.workers.get_mut(thread) {
                worker.tls.remove(&id);
            }
        }
        Ok(())
    }
    pub fn thread_state(&self, id: ThreadHandle) -> Result<ThreadState, Error> {
        Ok(lock(&self.0.state)?
            .workers
            .get(&id)
            .ok_or(Error::InvalidHandle)?
            .state)
    }
    pub fn join(&self, id: ThreadHandle, deadline: Option<Duration>) -> Result<u64, Error> {
        let s = lock(&self.0.state)?;
        let mut w = self.wait_until(s, Some(WaitKey::Worker(id)), deadline, None, |s| {
            let Some(w) = s.workers.get(&id) else {
                // Shutdown may have removed it while this thread was blocked.
                Self::open(s)?;
                return Err(Error::InvalidHandle);
            };
            if w.native == Some(thread::current().id()) {
                return Err(Error::SelfJoin);
            }
            if w.state != ThreadState::Exited {
                Self::open(s)?;
                return Ok(None);
            }
            Ok(s.workers.remove(&id))
        })?;
        w.join
            .take()
            .ok_or(Error::InvalidHandle)?
            .join()
            .map_err(|_| Error::ThreadPanicked)?;
        w.result.ok_or(Error::ThreadPanicked)?
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    Thread,
    Tls,
    Event,
    Mutex,
    Clock,
    File,
}
/// Synthetic dispatch namespace. Console import names are deliberately unsupported.
pub fn lookup_import(name: &str) -> Result<Service, Error> {
    match name {
        "nw.thread" => Ok(Service::Thread),
        "nw.tls" => Ok(Service::Tls),
        "nw.event" => Ok(Service::Event),
        "nw.mutex" => Ok(Service::Mutex),
        "nw.clock" => Ok(Service::Clock),
        "nw.file" => Ok(Service::File),
        _ => Err(Error::UnsupportedService),
    }
}
