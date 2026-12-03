//! Driver for already prepared canonical scalar Machine sessions.
use super::{Dispatcher, Service, Started, waits};
use crate::{
    Error,
    coordinator::{Call, CheckedCanonicalPort, Coordinator, MAX_PARTICIPANTS, Notifier, Sealed},
    init,
    machine::Machine,
    thread::GuestThread,
    tls::{Arg, EntryKind, EntryRequest, ThreadPool},
};
use nw_memory::GuestVa;
use std::{
    collections::BTreeMap,
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, mpsc},
    thread::{self, Scope, ScopedJoinHandle},
    time::{Duration, Instant},
};

type Guest = GuestThread<CheckedCanonicalPort>;

/// Explicit containment limits for a prepared scalar execution session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunLimits {
    pub steps_per_thread: u64,
    pub timeout: Duration,
    pub quiescence_timeout: Duration,
}

/// Initializers and root entry of a prepared process.
pub struct InitializedEntry<'a> {
    pub entry: EntryRequest<'a>,
    pub lifecycle: &'a mut init::Lifecycle,
    /// Explicit arguments for each constructor's selected ABI.
    pub constructor_args: [u64; 6],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StartupError {
    Execution(Error),
    Initialization(init::Error),
}

impl StartupError {
    fn execution_error(&self) -> Error {
        match self {
            Self::Execution(error) => *error,
            Self::Initialization(init::Error::Failed(failure)) => failure.error,
            Self::Initialization(init::Error::Unadmitted(_)) => Error::MissingFunction,
            Self::Initialization(_) => Error::Host,
        }
    }
}

impl From<Error> for StartupError {
    fn from(error: Error) -> Self {
        Self::Execution(error)
    }
}

impl fmt::Display for StartupError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Execution(error) => error.code(),
            Self::Initialization(error) => error.code(),
        })
    }
}

impl std::error::Error for StartupError {}

/// Run a prepared root entry and service its imports over canonical memory.
///
/// The coordinator must be fresh and dedicated to this call. Its Machine,
/// thread pool and dispatcher must belong to the same address space/session.
/// The caller provides the guest import address table when building the
/// Machine. This driver closes the coordinator on a root return/timeout,
/// preserves terminal failures, and joins its guest workers before returning.
/// Only a function-call root entry that returns normally is supported;
/// explicit thread exit is supported for created workers. The deadline bounds
/// scheduling and cooperative guest execution, subject to host provider I/O.
pub fn run_machine_session(
    machine: &Machine,
    coordinator: &Coordinator<CheckedCanonicalPort>,
    dispatcher: Dispatcher,
    pool: &Arc<Mutex<ThreadPool>>,
    entry: &EntryRequest<'_>,
    limits: RunLimits,
) -> Result<u64, Error> {
    run_session(machine, coordinator, dispatcher, pool, entry, limits, None)
        .map_err(|error| error.execution_error())
}

/// Run the initializers and root entry on one retained canonical thread.
/// Constructor imports use the same dispatcher and bounds as the root entry.
/// A failed constructor prevents the root entry from starting.
pub fn run_initialized_machine_session(
    machine: &Machine,
    coordinator: &Coordinator<CheckedCanonicalPort>,
    dispatcher: Dispatcher,
    pool: &Arc<Mutex<ThreadPool>>,
    startup: InitializedEntry<'_>,
    limits: RunLimits,
) -> Result<u64, StartupError> {
    run_session(
        machine,
        coordinator,
        dispatcher,
        pool,
        &startup.entry,
        limits,
        Some((startup.lifecycle, startup.constructor_args)),
    )
}

type Initializers<'a> = (&'a mut init::Lifecycle, [u64; 6]);

fn run_session(
    machine: &Machine,
    coordinator: &Coordinator<CheckedCanonicalPort>,
    dispatcher: Dispatcher,
    pool: &Arc<Mutex<ThreadPool>>,
    entry: &EntryRequest<'_>,
    limits: RunLimits,
    initializers: Option<Initializers<'_>>,
) -> Result<u64, StartupError> {
    let now = Instant::now();
    if limits.steps_per_thread == 0
        || limits.timeout.is_zero()
        || limits.quiescence_timeout.is_zero()
        || now.checked_add(limits.quiescence_timeout).is_none()
    {
        return Err(Error::Limit.into());
    }
    let deadline = now.checked_add(limits.timeout).ok_or(Error::Limit)?;
    if entry.kind != EntryKind::Call {
        return Err(Error::UnsupportedProfile.into());
    }
    machine.check_entry(entry.target)?;
    machine.check_session(coordinator)?;
    dispatcher.check_start(coordinator)?;
    coordinator.check_memory(pool.lock().map_err(|_| Error::Thread)?.memory())?;

    let mut session = Session {
        machine,
        coordinator,
        dispatcher,
        pool,
        limits,
        deadline,
    };
    thread::scope(|scope| {
        let cancel = CancelWorkers(coordinator);
        let mut workers = Workers::new(
            coordinator.notifier(),
            scope,
            machine,
            limits.steps_per_thread,
        );
        let outcome = session
            .start(entry, &mut workers, initializers)
            .map_err(StartupError::from)
            .and_then(|root| session.drive(root, &mut workers));
        // Also wakes threads blocked in a wait, import or callback. Stop before
        // joining, including on an error during worker launch or normal return.
        drop(cancel);
        let reaped = workers.finish(&mut session.dispatcher);
        let result = outcome.and_then(|outcome| reaped.map(|()| outcome));
        let reason = result.as_ref().err().map(StartupError::execution_error);
        let stopped = session.stop(reason);
        let closed = session.dispatcher.shutdown();
        result.and_then(|outcome| {
            stopped?;
            closed?;
            outcome.ok_or_else(|| Error::Limit.into())
        })
    })
}

struct CancelWorkers<'a>(&'a Coordinator<CheckedCanonicalPort>);

impl Drop for CancelWorkers<'_> {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct Session<'a> {
    machine: &'a Machine,
    coordinator: &'a Coordinator<CheckedCanonicalPort>,
    dispatcher: Dispatcher,
    pool: &'a Arc<Mutex<ThreadPool>>,
    limits: RunLimits,
    deadline: Instant,
}

impl Session<'_> {
    fn start<'scope>(
        &mut self,
        entry: &EntryRequest<'_>,
        workers: &mut Workers<'scope, '_>,
        initializers: Option<Initializers<'scope>>,
    ) -> Result<u64, Error> {
        // The root's dispatcher handle is assigned after admission. The worker
        // ledger uses that handle; the pool's caller tag has no role for root.
        let guest = Guest::start(self.coordinator, self.pool, entry, 0)?;
        let root = self
            .dispatcher
            .attach(guest.id(), guest.errno(), false)
            .map_err(|error| match error {
                waits::WaitError::Limit => Error::Limit,
                _ => Error::Host,
            })?;
        self.dispatcher.bind_tls(&guest)?;
        self.dispatcher.bind_process_main(guest.id(), root)?;
        let tag = root.raw();
        workers.launch(tag, guest, initializers)?;
        Ok(tag)
    }

    fn drive(
        &mut self,
        root: u64,
        workers: &mut Workers<'_, '_>,
    ) -> Result<Option<u64>, StartupError> {
        loop {
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            if let Some(value) = workers.reap(&mut self.dispatcher, root)? {
                return Ok(Some(value));
            }
            let due = self
                .dispatcher
                .waits()
                .next_deadline()
                .map(|deadline| self.dispatcher.clock().host_wait_until(deadline))
                .transpose()
                .map_err(|_| Error::Host)?
                .flatten();
            if self.dispatcher.has_ready()
                || due == Some(Duration::ZERO)
                || self
                    .coordinator
                    .wait_for_request(due.map_or(left, |time| time.min(left)))?
                    .is_request()
            {
                let left = self.deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(None);
                }
                self.epoch(workers, self.limits.quiescence_timeout.min(left))?;
            }
        }
    }

    fn seal(&self, timeout: Duration) -> Result<Sealed, Error> {
        self.coordinator
            .seal(self.coordinator.quiesce(timeout)?)
            .map_err(|(_, error)| error)
    }

    fn epoch(&mut self, workers: &mut Workers<'_, '_>, timeout: Duration) -> Result<(), Error> {
        let mut sealed = self.seal(timeout)?;
        let mut prepared = Vec::new();
        let resumed = match self.serve(&mut sealed, workers.live.len(), &mut prepared) {
            Ok(()) => self.coordinator.resume(sealed),
            Err(error) => Err((sealed, error)),
        };
        if let Err((sealed, error)) = resumed {
            // Return the serving/resume failure. A close failure is also
            // retained by the coordinator even when its caller was cancelled.
            let _ = self.stop_sealed(sealed, Some(error));
            return Err(error);
        }
        for guest in prepared {
            workers.launch(guest.tag(), guest, None)?;
        }
        Ok(())
    }

    fn serve(
        &mut self,
        sealed: &mut Sealed,
        live_workers: usize,
        prepared: &mut Vec<Guest>,
    ) -> Result<(), Error> {
        let now = waits::now(self.dispatcher.clock()).map_err(|_| Error::Host)?;
        self.dispatcher.waits().expire(now);
        let calls: Vec<_> = sealed.calls().collect();
        for (id, call) in calls {
            if let Call::Import(request) = call
                && self.dispatcher.service(request.import) == Some(Service::ThreadExit)
                && self.dispatcher.main_thread(id)?
            {
                return Err(Error::UnsupportedProfile);
            }
            self.dispatcher.answer_in_session(
                self.coordinator,
                sealed,
                id,
                call,
                Some(self.machine),
            )?;
        }

        self.dispatcher
            .start_threads(self.coordinator, sealed, |sealed, spawn| {
                // A participant can exit before the host worker publishes its record.
                // Count retained join handles as well as still-running participants.
                if live_workers + prepared.len() >= MAX_PARTICIPANTS {
                    return Err(Error::Limit);
                }
                let target = GuestVa(spawn.entry);
                self.machine.check_entry(target)?;
                let mut args = [Arg::Value(0); 6];
                args[0] = Arg::Value(spawn.arg);
                let request = EntryRequest {
                    target,
                    kind: EntryKind::Call,
                    args,
                    block: None,
                };
                let guest = Guest::start_reserved(
                    self.coordinator,
                    sealed,
                    self.pool,
                    &request,
                    spawn.handle,
                )?;
                let started = Started {
                    participant: guest.id(),
                    errno: guest.errno(),
                };
                prepared.push(guest);
                Ok(started)
            })?;
        for guest in prepared.iter() {
            self.dispatcher.bind_tls(guest)?;
        }
        self.dispatcher
            .complete_ready(self.coordinator, sealed)
            .map_err(|(_, error)| error)?;
        Ok(())
    }

    fn stop(&self, error: Option<Error>) -> Result<(), Error> {
        if let Some(error) = self.coordinator.failure() {
            return Err(error);
        }
        let sealed = match self.seal(self.limits.quiescence_timeout) {
            Err(Error::Closed) if error == Some(Error::Cancelled) => return Ok(()),
            other => other?,
        };
        self.stop_sealed(sealed, error)
    }

    fn stop_sealed(&self, sealed: Sealed, error: Option<Error>) -> Result<(), Error> {
        if self.coordinator.failure().is_some() {
            return Ok(());
        }
        match error {
            None | Some(Error::Cancelled) => self.coordinator.close(sealed),
            Some(error) => self.coordinator.abort(sealed, error),
        }
        .map_err(|(_, error)| error)
    }
}

struct WorkerExit {
    tag: u64,
    result: Result<u64, StartupError>,
}

impl WorkerExit {
    fn report(&self, dispatcher: &mut Dispatcher) -> Result<usize, Error> {
        dispatcher.exited(
            self.tag,
            self.result
                .as_ref()
                .copied()
                .map_err(StartupError::execution_error),
        )
    }
}

struct Workers<'scope, 'env> {
    notifier: Notifier,
    scope: &'scope Scope<'scope, 'env>,
    machine: &'env Machine,
    budget: u64,
    publish: mpsc::Sender<WorkerExit>,
    exits: mpsc::Receiver<WorkerExit>,
    live: BTreeMap<u64, ScopedJoinHandle<'scope, ()>>,
}

impl<'scope, 'env> Workers<'scope, 'env> {
    fn new(
        notifier: Notifier,
        scope: &'scope Scope<'scope, 'env>,
        machine: &'env Machine,
        budget: u64,
    ) -> Self {
        let (publish, exits) = mpsc::channel();
        Self {
            notifier,
            scope,
            machine,
            budget,
            publish,
            exits,
            live: BTreeMap::new(),
        }
    }

    fn launch(
        &mut self,
        tag: u64,
        guest: Guest,
        initializers: Option<Initializers<'scope>>,
    ) -> Result<(), Error> {
        if self.live.contains_key(&tag) {
            return Err(Error::OutOfOrder);
        }
        let machine = self.machine;
        let budget = self.budget;
        let publish = self.publish.clone();
        let notifier = self.notifier.clone();
        let join = thread::Builder::new()
            .spawn_scoped(self.scope, move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    match initializers {
                        Some((lifecycle, args)) => guest
                            .run_initialized(machine, lifecycle, args, budget)
                            .map_err(StartupError::Initialization)?,
                        None => guest.run_machine(machine, budget),
                    }
                    .result
                    .map_err(StartupError::Execution)
                }))
                .unwrap_or_else(|payload| {
                    // A panicking payload destructor must not skip the exit report.
                    std::mem::forget(payload);
                    Err(Error::Thread.into())
                });
                let _ = publish.send(WorkerExit { tag, result });
                notifier.notify();
            })
            .map_err(|_| Error::Thread)?;
        self.live.insert(tag, join);
        Ok(())
    }

    fn reap(
        &mut self,
        dispatcher: &mut Dispatcher,
        root: u64,
    ) -> Result<Option<u64>, StartupError> {
        let mut root_value = None;
        while let Ok(exit) = self.exits.try_recv() {
            self.live
                .remove(&exit.tag)
                .ok_or(Error::Host)?
                .join()
                .map_err(|_| Error::Thread)?;
            let reported = exit.report(dispatcher);
            if exit.tag == root {
                root_value = Some(exit.result?);
            }
            reported?;
        }
        Ok(root_value)
    }

    fn finish(&mut self, dispatcher: &mut Dispatcher) -> Result<(), StartupError> {
        let mut failure = None;
        for (_, join) in std::mem::take(&mut self.live) {
            if join.join().is_err() {
                failure.get_or_insert(Error::Thread.into());
            }
        }
        while let Ok(exit) = self.exits.try_recv() {
            if let Err(error) = exit.report(dispatcher) {
                failure.get_or_insert(exit.result.err().unwrap_or_else(|| error.into()));
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::{AddressMode, ImportId, Request};
    use nw_memory::{Backend, Memory};

    #[test]
    fn driver_unwind_cancels_a_worker_waiting_for_a_reply_before_scope_join() {
        let memory = Memory::with_backend(1 << 20, Backend::Model);
        let coordinator = Coordinator::start(
            CheckedCanonicalPort::new(memory),
            AddressMode::CheckedTranslated,
        )
        .unwrap();
        let bound = Duration::from_secs(3);
        thread::scope(|outer| {
            let (done, finished) = mpsc::channel();
            let stop = &coordinator;
            let watchdog = outer.spawn(move || match finished.recv_timeout(bound) {
                Ok(()) => false,
                Err(_) => {
                    stop.cancel();
                    true
                }
            });
            let unwind = catch_unwind(AssertUnwindSafe(|| {
                thread::scope(|inner| {
                    let _cancel = CancelWorkers(&coordinator);
                    let mut worker = coordinator.enter().unwrap();
                    inner.spawn(move || {
                        let outcome = worker.call(Request {
                            import: ImportId(0),
                            args: [0; 6],
                            rsp: GuestVa(0x1000),
                        });
                        worker.exit();
                        assert_eq!(outcome, Err(Error::Cancelled));
                    });
                    assert!(coordinator.wait_for_request(bound).unwrap().is_request());
                    panic!("authored driver panic");
                });
            }));
            done.send(()).unwrap();
            assert!(unwind.is_err());
            assert!(!watchdog.join().unwrap());
        });
    }
}
