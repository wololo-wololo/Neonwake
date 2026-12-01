#![forbid(unsafe_code)]
//! Synthetic M0 service semantics, not console ABI entry points.
mod filesystem;
#[cfg(test)]
mod tests;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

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
    tls: BTreeMap<TlsKey, u64>,
}
struct State {
    closing: bool,
    waiters: usize,
    active_io: usize,
    manual: Option<Duration>,
    events: BTreeMap<EventHandle, Event>,
    mutexes: BTreeMap<MutexHandle, GuestMutex>,
    cancelled: BTreeMap<CancelHandle, bool>,
    workers: BTreeMap<ThreadHandle, Worker>,
    keys: BTreeSet<TlsKey>,
    mounts: BTreeMap<String, BTreeMap<String, Arc<File>>>,
    files: BTreeMap<FileHandle, Arc<File>>,
}
struct Hub {
    state: Mutex<State>,
    wake: Condvar,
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
    pub fn stopping(&self) -> bool {
        self.services.0.state.lock().map_or(true, |s| s.closing)
    }
    pub fn tls_set(&self, key: TlsKey, value: u64) -> Result<(), Error> {
        let mut s = lock(&self.services.0.state)?;
        if !s.keys.contains(&key) {
            return Err(Error::InvalidHandle);
        }
        s.workers
            .get_mut(&self.id)
            .ok_or(Error::InvalidHandle)?
            .tls
            .insert(key, value);
        Ok(())
    }
    pub fn tls_get(&self, key: TlsKey) -> Result<Option<u64>, Error> {
        let s = lock(&self.services.0.state)?;
        if !s.keys.contains(&key) {
            return Err(Error::InvalidHandle);
        }
        Ok(s.workers
            .get(&self.id)
            .ok_or(Error::InvalidHandle)?
            .tls
            .get(&key)
            .copied())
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
                    waiters: 0,
                    active_io: 0,
                    manual: manual_clock.then_some(Duration::ZERO),
                    events: BTreeMap::new(),
                    mutexes: BTreeMap::new(),
                    cancelled: BTreeMap::new(),
                    workers: BTreeMap::new(),
                    keys: BTreeSet::new(),
                    mounts: BTreeMap::new(),
                    files: BTreeMap::new(),
                }),
                wake: Condvar::new(),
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
        let mut s = lock(&self.services.0.state)?;
        Services::open(&s)?;
        let id = ThreadHandle(next()?);
        s.workers.insert(
            id,
            Worker {
                state: ThreadState::Created,
                native: None,
                join: None,
                result: None,
                tls: BTreeMap::new(),
            },
        );
        let services = self.services.clone();
        let spawned = thread::Builder::new()
            .name("nw-worker".into())
            .spawn(move || {
                if let Ok(mut s) = services.0.state.lock()
                    && let Some(w) = s.workers.get_mut(&id)
                {
                    w.state = ThreadState::Running;
                    w.native = Some(thread::current().id());
                }
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    task(ThreadContext {
                        services: services.clone(),
                        id,
                        _owner: std::marker::PhantomData,
                    })
                }))
                .unwrap_or(Err(Error::ThreadPanicked));
                if let Ok(mut s) = services.0.state.lock() {
                    for m in s.mutexes.values_mut() {
                        if m.owner == Some(id) {
                            m.owner = None;
                            m.died = true;
                        }
                    }
                    if let Some(w) = s.workers.get_mut(&id) {
                        w.tls.clear();
                        w.result = Some(result);
                        w.state = ThreadState::Exited;
                    }
                    services.0.wake.notify_all();
                }
            });
        match spawned {
            Ok(join) => {
                s.workers.get_mut(&id).ok_or(Error::InvalidHandle)?.join = Some(join);
                Ok(id)
            }
            Err(e) => {
                s.workers.remove(&id);
                Err(host(e))
            }
        }
    }
    /// Timeout is real monotonic time even when the service clock is manual.
    /// On timeout the owner retains every outstanding join; retry after release.
    pub fn shutdown(&self, timeout: Duration) -> Result<(), Error> {
        let deadline = Instant::now().checked_add(timeout).ok_or(Error::Overflow)?;
        let mut s = lock(&self.services.0.state)?;
        s.closing = true;
        self.services.0.wake.notify_all();
        while s.active_io != 0 || s.workers.values().any(|w| w.state != ThreadState::Exited) {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or(Error::Timeout)?;
            s = self
                .services
                .0
                .wake
                .wait_timeout(s, remaining)
                .map_err(|_| Error::Poisoned)?
                .0;
        }
        let joins: Vec<_> = s
            .workers
            .values_mut()
            .filter_map(|w| w.join.take())
            .collect();
        s.workers.clear();
        s.events.clear();
        s.mutexes.clear();
        let files = std::mem::take(&mut s.files);
        let mounts = std::mem::take(&mut s.mounts);
        s.keys.clear();
        s.cancelled.clear();
        drop(s);
        drop(files);
        drop(mounts);
        for join in joins {
            join.join().map_err(|_| Error::ThreadPanicked)?;
        }
        Ok(())
    }
}
impl Drop for Kernel {
    fn drop(&mut self) {
        let joins = {
            let mut s = self
                .services
                .0
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            s.closing = true;
            self.services.0.wake.notify_all();
            s.workers
                .values_mut()
                .filter_map(|w| w.join.take())
                .collect::<Vec<_>>()
        };
        for join in joins {
            // Kernel is !Send: its owner cannot run inside a managed worker.
            let _ = join.join();
        }
        let mut s = self
            .services
            .0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while s.active_io != 0 {
            s = self
                .services
                .0
                .wake
                .wait(s)
                .unwrap_or_else(|e| e.into_inner());
        }
        let files = std::mem::take(&mut s.files);
        let mounts = std::mem::take(&mut s.mounts);
        s.workers.clear();
        s.events.clear();
        s.mutexes.clear();
        s.keys.clear();
        s.cancelled.clear();
        drop(s);
        drop(files);
        drop(mounts);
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
        self.0.wake.notify_all();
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
    fn wait<'a>(
        &self,
        mut s: MutexGuard<'a, State>,
        deadline: Option<Duration>,
    ) -> Result<MutexGuard<'a, State>, Error> {
        let remaining = if let Some(d) = deadline {
            Some(
                d.checked_sub(self.now_locked(&s))
                    .filter(|r| !r.is_zero())
                    .ok_or(Error::Timeout)?,
            )
        } else {
            None
        };
        s.waiters += 1;
        #[cfg(test)]
        self.0.changed.notify_all();
        let mut s = if s.manual.is_some() || remaining.is_none() {
            self.0.wake.wait(s).map_err(|_| Error::Poisoned)?
        } else {
            self.0
                .wake
                .wait_timeout(s, remaining.unwrap_or_default())
                .map_err(|_| Error::Poisoned)?
                .0
        };
        s.waiters -= 1;
        Ok(s)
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
        self.0.wake.notify_all();
        Ok(())
    }
    pub fn close_cancel(&self, id: CancelHandle) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        s.cancelled.remove(&id).ok_or(Error::InvalidHandle)?;
        self.0.wake.notify_all();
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
        s.events.get_mut(&id).ok_or(Error::InvalidHandle)?.signaled = true;
        self.0.wake.notify_all();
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
        self.0.wake.notify_all();
        Ok(())
    }
    pub fn wait_event(
        &self,
        id: EventHandle,
        deadline: Option<Duration>,
        cancel: Option<CancelHandle>,
    ) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        if !s.events.contains_key(&id) {
            return Err(Error::InvalidHandle);
        }
        loop {
            Self::interrupt(&s, cancel)?;
            let e = s.events.get_mut(&id).ok_or(Error::Closed)?;
            if e.signaled {
                if e.reset == Reset::Auto {
                    e.signaled = false;
                }
                return Ok(());
            }
            s = self.wait(s, deadline)?;
        }
    }
    pub fn sleep_until(
        &self,
        deadline: Duration,
        cancel: Option<CancelHandle>,
    ) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        loop {
            Self::interrupt(&s, cancel)?;
            if self.now_locked(&s) >= deadline {
                return Ok(());
            }
            match self.wait(s, Some(deadline)) {
                Ok(next) => s = next,
                Err(Error::Timeout) => return Ok(()),
                Err(e) => return Err(e),
            }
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
        self.0.wake.notify_all();
        Ok(())
    }
    fn mutex_lock(
        &self,
        owner: ThreadHandle,
        id: MutexHandle,
        deadline: Option<Duration>,
        cancel: Option<CancelHandle>,
    ) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        if !s.mutexes.contains_key(&id) {
            return Err(Error::InvalidHandle);
        }
        loop {
            Self::interrupt(&s, cancel)?;
            let m = s.mutexes.get_mut(&id).ok_or(Error::Closed)?;
            if m.died {
                return Err(Error::OwnerDied);
            }
            if m.owner == Some(owner) {
                return Err(Error::RecursiveLock);
            }
            if m.owner.is_none() {
                m.owner = Some(owner);
                return Ok(());
            }
            s = self.wait(s, deadline)?;
        }
    }
    fn mutex_unlock(&self, owner: ThreadHandle, id: MutexHandle) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        let m = s.mutexes.get_mut(&id).ok_or(Error::InvalidHandle)?;
        if m.owner != Some(owner) {
            return Err(Error::NotOwner);
        }
        m.owner = None;
        self.0.wake.notify_all();
        Ok(())
    }
    pub fn tls_key(&self) -> Result<TlsKey, Error> {
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        let id = TlsKey(next()?);
        s.keys.insert(id);
        Ok(id)
    }
    pub fn free_tls_key(&self, id: TlsKey) -> Result<(), Error> {
        let mut s = lock(&self.0.state)?;
        if !s.keys.remove(&id) {
            return Err(Error::InvalidHandle);
        }
        for w in s.workers.values_mut() {
            w.tls.remove(&id);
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
        let mut s = lock(&self.0.state)?;
        loop {
            let w = s.workers.get(&id).ok_or(Error::InvalidHandle)?;
            if w.native == Some(thread::current().id()) {
                return Err(Error::SelfJoin);
            }
            if w.state == ThreadState::Exited {
                break;
            }
            Self::open(&s)?;
            s = self.wait(s, deadline)?;
        }
        let mut w = s.workers.remove(&id).ok_or(Error::InvalidHandle)?;
        drop(s);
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
    Memory,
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
        "nw.memory" => Ok(Service::Memory),
        "nw.thread" => Ok(Service::Thread),
        "nw.tls" => Ok(Service::Tls),
        "nw.event" => Ok(Service::Event),
        "nw.mutex" => Ok(Service::Mutex),
        "nw.clock" => Ok(Service::Clock),
        "nw.file" => Ok(Service::File),
        _ => Err(Error::UnsupportedService),
    }
}
