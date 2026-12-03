// SPDX-License-Identifier: GPL-2.0-only

//! Single-flight compile jobs over a shared [`ModuleCache`].
//!
//! [`SharedModuleCache::request`] answers from the retained modules, or
//! returns a [`Ticket`] for the one compile job of its key: the code bytes,
//! their range, the translation options and the lowering. Concurrent
//! requests for one key join one job, and every requester receives the same
//! result: the same module, or the same [`JobError`]. A caller can request
//! early and [`Ticket::wait`] only before the first operation that needs the
//! module. Waiting never returns a placeholder: it returns the module or an
//! error, and [`Ticket::poll`] reports the typed [`JobState`] without
//! blocking.
//!
//! **Where jobs run.** A small fixed pool of workers runs queued jobs in the
//! background, so a request started early makes progress before its wait. A
//! waiter whose job is still queued claims it and runs it on its own thread,
//! so a wait never queues behind other jobs and never depends on a worker.
//! With zero workers every job runs on the thread that first waits for it.
//!
//! **Code changes.** A job compiles the bytes captured when it was created,
//! and its requesters, who all captured equal bytes, receive that module, as
//! [`ModuleCache::module`] returns the module of the bytes it captured. A
//! request that captures other bytes never joins that job. After compiling,
//! the job captures its code again without waiting and retains the result
//! with that fresh snapshot only if the bytes are unchanged, as a lookup
//! revalidates; otherwise (changed bytes, a backing busy with a writer, or
//! newer code already retained) nothing is published and the result counts
//! as [`JobStatistics::stale`]. An older capture never evicts code retained
//! from a newer one of the same backing. A write after the recapture
//! changes the backing version, so the next lookup recaptures and compares
//! the bytes, as for any snapshot.
//!
//! **Cancellation and shutdown.** Dropping a ticket withdraws its requester.
//! A queued job whose last requester withdraws is cancelled and never
//! compiles; a running job finishes, and its result is retained if current.
//! [`SharedModuleCache::shutdown`] (also run on drop) fails new requests and
//! queued jobs with [`JobError::ShutDown`], releases the retained modules,
//! and joins the workers after their current jobs; requesters of a running
//! job receive its result. A compiler panic fails the job with
//! [`JobError::Panicked`] instead of leaving its requesters waiting.
//!
//! **Locks.** One mutex guards all state: the retained modules, the jobs,
//! the queue and the statistics. Each job has a condition variable on that
//! mutex, and the workers share one. No other lock is taken while it is held:
//! memory leases and compilation run outside it, so there is no lock order
//! to violate. [`SharedModuleCache::request`] captures and checks code with
//! a waiting read lease, so, like [`ModuleCache::module`], it must not be
//! called while this thread holds an exclusive lease on the code's backing.
//! Jobs only try a lease and never wait for one, so [`Ticket::wait`] and
//! [`SharedModuleCache::shutdown`] are safe while holding any lease. Mutex
//! poisoning is ignored: the state is never left inconsistent across code
//! that can panic.
//!
//! **Cost.** For n code bytes, k variants at the address, o option entries
//! and j pending jobs at the address: a current hit takes O(k * o) under the
//! lock and one lease outside it; otherwise a request captures the code in
//! O(n) outside the lock and takes O(n + (k + j) * o + j * n) under it. A
//! job adds one O(n) recapture outside the lock and O(n + k * o) under it to
//! publish. Queue insertion, claim and cancellation take O(log q) for q
//! queued jobs. A finished job wakes only its own requesters. Retention is
//! bounded by the [`ModuleCache`] capacity. At most [`MAX_JOBS`] jobs are
//! admitted at once, counting completed results still held by tickets; this
//! also bounds concurrent inline compilation.

use crate::hash::HashMap;
use crate::memory::{self, Snapshot};
use crate::module_cache::{self, Error, Lowered, Lowering, ModuleCache, ModuleCacheStatistics};
use crate::translate::TranslateOptions;
use nw_memory::{ByteRange, Mapping, Memory};
use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

/// Why a job, or a request, produced no module. Every requester of a job
/// receives the same value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobError {
    /// Capture or compilation failed, as [`ModuleCache::module`] would.
    Compile(Error),
    /// The cache shut down before the job ran.
    ShutDown,
    /// The cache is at its live job limit. Collect or drop tickets and retry.
    AtCapacity,
    /// The compiler panicked.
    Panicked,
}

/// Maximum distinct queued, running or ticket-held jobs per cache.
pub const MAX_JOBS: usize = 128;

/// A ticket's state, without waiting.
#[derive(Clone, Debug)]
pub enum JobState {
    Ready(Arc<Lowered>),
    /// Queued or compiling.
    Pending,
    Failed(JobError),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JobStatistics {
    /// Retained-module lookups. `misses` counts the job results whose code
    /// was unchanged after compiling, offered for retention (at capacity,
    /// not retained).
    pub cache: ModuleCacheStatistics,
    /// Jobs created: one per distinct pending key.
    pub started: u64,
    /// Requests that joined a pending job instead of starting one.
    pub joined: u64,
    /// Queued jobs whose requesters all withdrew before they ran.
    pub cancelled: u64,
    /// Compiled modules not offered for retention: their code changed
    /// meanwhile, its backing was busy with a writer, or newer code is
    /// retained at the address.
    pub stale: u64,
}

type JobResult = Result<Arc<Lowered>, JobError>;

/// What a job compiles. Immutable once created.
struct Input {
    memory: Memory,
    source: Snapshot,
    options: TranslateOptions,
    lowering: Lowering,
}

enum Status {
    Queued,
    Running,
    Done(JobResult),
}

struct Job {
    input: Arc<Input>,
    wake: Arc<Condvar>,
    status: Status,
    /// Live tickets.
    requesters: usize,
}

struct State {
    cache: ModuleCache,
    jobs: HashMap<u64, Job>,
    /// Queued and running jobs by code address, for joining.
    pending: HashMap<u64, Vec<u64>>,
    /// Jobs for the workers, in submission order. Only queued jobs appear.
    queue: BTreeSet<u64>,
    next: u64,
    shut_down: bool,
    workers: Vec<JoinHandle<()>>,
    statistics: JobStatistics,
}

struct Shared {
    state: Mutex<State>,
    /// Signals the workers: a queued job, or shutdown.
    work: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A [`ModuleCache`] shared between threads, with single-flight compile
/// jobs. See the module documentation.
pub struct SharedModuleCache {
    shared: Arc<Shared>,
}

impl SharedModuleCache {
    /// Retain at most `capacity` variants ([`ModuleCache::with_capacity`])
    /// and run queued jobs on `workers` background threads. Zero workers run
    /// every job on a waiting thread. A worker that cannot be started is
    /// skipped: waiters still run its jobs. Worker count is capped at
    /// [`MAX_JOBS`], since each worker can run at most one admitted job.
    pub fn new(capacity: usize, workers: usize) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                cache: ModuleCache::with_capacity(capacity),
                jobs: HashMap::default(),
                pending: HashMap::default(),
                queue: BTreeSet::new(),
                next: 0,
                shut_down: false,
                workers: Vec::new(),
                statistics: JobStatistics::default(),
            }),
            work: Condvar::new(),
        });
        let handles = (0..workers.min(MAX_JOBS))
            .filter_map(|i| {
                let shared = shared.clone();
                std::thread::Builder::new()
                    .name(format!("nw-shader-compile-{i}"))
                    // One large stack per worker, which its compilations
                    // share instead of starting one each.
                    .spawn(move || {
                        crate::stack::with_large_stack(|| work(&shared))
                            .unwrap_or_else(|_| work(&shared));
                    })
                    .ok()
            })
            .collect();
        shared.lock().workers = handles;
        Self { shared }
    }

    /// The module for the code at `range` of `mapping`, compiled with
    /// `options` and lowered as `lowering`: ready if retained and current,
    /// else a ticket for the one job of its key. See the module
    /// documentation for the cost.
    pub fn request(
        &self,
        memory: &Memory,
        mapping: Mapping,
        range: ByteRange,
        options: &TranslateOptions,
        lowering: Lowering,
    ) -> Ticket {
        let candidate = {
            let state = self.shared.lock();
            if state.shut_down {
                return Ticket::done(Err(JobError::ShutDown));
            }
            state.cache.candidate(mapping, range, options, lowering)
        };
        if let Some((identity, lowered)) = candidate
            && identity.is_current(memory).unwrap_or(false)
        {
            self.shared.lock().cache.count_hit();
            return Ticket::done(Ok(lowered));
        }
        let source = match Snapshot::capture(memory, mapping, range) {
            Ok(source) => source,
            Err(error) => return Ticket::done(Err(JobError::Compile(Error::Memory(error)))),
        };
        let admissibility = memory::check_compile_input(&source, options);
        let mut state = self.shared.lock();
        if state.shut_down {
            return Ticket::done(Err(JobError::ShutDown));
        }
        if let Err(error) = admissibility {
            return Ticket::done(Err(JobError::Compile(Error::Memory(error))));
        }
        let source = match state.cache.revalidate(source, options, lowering) {
            Ok(lowered) => return Ticket::done(Ok(lowered)),
            Err(source) => source,
        };
        let start = range.start().0;
        let State {
            jobs,
            pending,
            statistics,
            ..
        } = &mut *state;
        let joined = pending.get(&start).and_then(|ids| {
            ids.iter().copied().find(|id| {
                let input = &jobs[id].input;
                input.lowering == lowering
                    && input.options == *options
                    && input.source.bytes() == source.bytes()
            })
        });
        if let Some(id) = joined {
            let job = jobs.get_mut(&id).expect("pending job");
            job.requesters += 1;
            statistics.joined += 1;
            return Ticket::job(&self.shared, id, &job.wake);
        }
        if jobs.len() == MAX_JOBS {
            return Ticket::done(Err(JobError::AtCapacity));
        }
        let id = state.next;
        state.next += 1;
        let wake = Arc::new(Condvar::new());
        state.jobs.insert(
            id,
            Job {
                input: Arc::new(Input {
                    memory: memory.clone(),
                    source,
                    options: options.clone(),
                    lowering,
                }),
                wake: wake.clone(),
                status: Status::Queued,
                requesters: 1,
            },
        );
        state.pending.entry(start).or_default().push(id);
        state.statistics.started += 1;
        if !state.workers.is_empty() {
            state.queue.insert(id);
            self.shared.work.notify_one();
        }
        Ticket::job(&self.shared, id, &wake)
    }

    /// Fail new requests and queued jobs with [`JobError::ShutDown`],
    /// release the retained modules, and join the workers once their current
    /// jobs finish. Requesters of a running job receive its result.
    /// Idempotent.
    pub fn shutdown(&self) {
        let workers = {
            let mut state = self.shared.lock();
            if !state.shut_down {
                state.shut_down = true;
                state.cache.clear();
                state.queue.clear();
                let State { jobs, pending, .. } = &mut *state;
                for id in pending.drain().flat_map(|(_, ids)| ids) {
                    let job = jobs.get_mut(&id).expect("pending job");
                    if matches!(job.status, Status::Queued) {
                        job.status = Status::Done(Err(JobError::ShutDown));
                        job.wake.notify_all();
                    }
                }
            }
            std::mem::take(&mut state.workers)
        };
        self.shared.work.notify_all();
        for worker in workers {
            // A worker catches compiler panics, so it ends normally.
            let _ = worker.join();
        }
    }

    pub fn statistics(&self) -> JobStatistics {
        let state = self.shared.lock();
        JobStatistics {
            cache: state.cache.statistics(),
            ..state.statistics
        }
    }

    /// Retained variants.
    pub fn len(&self) -> usize {
        self.shared.lock().cache.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Jobs still held: queued, running, or finished with a live ticket.
    pub fn jobs(&self) -> usize {
        self.shared.lock().jobs.len()
    }
}

impl Drop for SharedModuleCache {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A request's result, now or once its job finishes. Dropping it withdraws
/// the requester.
#[must_use = "dropping a ticket withdraws its request"]
pub struct Ticket(Inner);

enum Inner {
    Done(JobResult),
    Job(JobRef),
}

struct JobRef {
    shared: Arc<Shared>,
    id: u64,
    wake: Arc<Condvar>,
}

impl Ticket {
    fn done(result: JobResult) -> Self {
        Self(Inner::Done(result))
    }

    fn job(shared: &Arc<Shared>, id: u64, wake: &Arc<Condvar>) -> Self {
        Self(Inner::Job(JobRef {
            shared: shared.clone(),
            id,
            wake: wake.clone(),
        }))
    }

    /// The state now, without waiting. O(1).
    pub fn poll(&self) -> JobState {
        let result = match &self.0 {
            Inner::Done(result) => result.clone(),
            Inner::Job(job) => {
                let state = job.shared.lock();
                match &state.jobs[&job.id].status {
                    Status::Queued | Status::Running => return JobState::Pending,
                    Status::Done(result) => result.clone(),
                }
            }
        };
        match result {
            Ok(lowered) => JobState::Ready(lowered),
            Err(error) => JobState::Failed(error),
        }
    }

    /// The module or the job's error: runs the job on this thread if it is
    /// still queued, else waits for it to finish.
    pub fn wait(self) -> Result<Arc<Lowered>, JobError> {
        match self.0 {
            Inner::Done(result) => result,
            Inner::Job(job) => job.wait(),
        }
    }
}

impl JobRef {
    fn wait(&self) -> JobResult {
        let mut state = self.shared.lock();
        loop {
            match &state.jobs[&self.id].status {
                Status::Done(result) => return result.clone(),
                Status::Running => {
                    state = self
                        .wake
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                Status::Queued => {
                    let input = claim(&mut state, self.id);
                    drop(state);
                    let outcome = run(&input);
                    state = self.shared.lock();
                    finish(&mut state, self.id, outcome);
                }
            }
        }
    }
}

impl Drop for JobRef {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        let job = state.jobs.get_mut(&self.id).expect("held by this ticket");
        job.requesters -= 1;
        if job.requesters > 0 {
            return;
        }
        match job.status {
            // The runner removes the job when it finishes.
            Status::Running => {}
            Status::Done(_) => {
                state.jobs.remove(&self.id);
            }
            Status::Queued => {
                let job = state.jobs.remove(&self.id).expect("present");
                state.queue.remove(&self.id);
                unpend(&mut state, &job.input, self.id);
                state.statistics.cancelled += 1;
            }
        }
    }
}

/// A finished compilation: its result, and its source if the result should
/// be retained (the compilation succeeded and the source is still current).
struct Outcome {
    result: JobResult,
    publish: Option<Snapshot>,
}

/// Marks a queued job running and returns its input.
fn claim(state: &mut State, id: u64) -> Arc<Input> {
    let job = state.jobs.get_mut(&id).expect("queued job");
    debug_assert!(matches!(job.status, Status::Queued));
    job.status = Status::Running;
    state.queue.remove(&id);
    job.input.clone()
}

/// Compiles a job's input, outside the lock, then captures its code again
/// without waiting: the result is published with that fresh snapshot if the
/// bytes are unchanged. A backing busy with a writer (possibly the waiting
/// thread itself) publishes nothing rather than waiting for it.
fn run(input: &Input) -> Outcome {
    catch_unwind(AssertUnwindSafe(|| {
        let result =
            module_cache::lower(input.source.clone(), &input.options, input.lowering, None)
                .map(Arc::new)
                .map_err(JobError::Compile);
        let identity = input.source.identity();
        let publish = result
            .is_ok()
            .then(|| Snapshot::try_capture(&input.memory, identity.mapping, identity.range).ok())
            .flatten()
            .filter(|fresh| fresh.bytes() == input.source.bytes());
        Outcome { result, publish }
    }))
    .unwrap_or(Outcome {
        result: Err(JobError::Panicked),
        publish: None,
    })
}

/// Publishes a running job's outcome and wakes its requesters.
fn finish(state: &mut State, id: u64, outcome: Outcome) {
    let input = state.jobs[&id].input.clone();
    unpend(state, &input, id);
    if let Ok(lowered) = &outcome.result
        && !state.shut_down
    {
        let published = outcome.publish.is_some_and(|source| {
            state
                .cache
                .publish(source, &input.options, input.lowering, lowered.clone())
        });
        if !published {
            state.statistics.stale += 1;
        }
    }
    let job = state.jobs.get_mut(&id).expect("running job");
    job.status = Status::Done(outcome.result);
    job.wake.notify_all();
    if job.requesters == 0 {
        state.jobs.remove(&id);
    }
}

/// Removes a job from the pending index. O(j).
fn unpend(state: &mut State, input: &Input, id: u64) {
    let start = input.source.identity().range.start().0;
    if let Some(ids) = state.pending.get_mut(&start) {
        ids.retain(|&other| other != id);
        if ids.is_empty() {
            state.pending.remove(&start);
        }
    }
}

/// A worker: runs queued jobs until shutdown.
fn work(shared: &Shared) {
    let mut state = shared.lock();
    loop {
        if state.shut_down {
            return;
        }
        let Some(&id) = state.queue.first() else {
            state = shared
                .work
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        let input = claim(&mut state, id);
        drop(state);
        let outcome = run(&input);
        state = shared.lock();
        finish(&mut state, id, outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_memory::{GuestVa, Protection};

    #[test]
    fn cancelled_and_inline_claimed_jobs_leave_no_worker_queue_entries() {
        let memory = Memory::new(4);
        let backing = memory.allocate(4).unwrap();
        let range = ByteRange::new(GuestVa(0x1000), 4).unwrap();
        let mapping = memory
            .map(range, backing, 0, Protection::ReadWrite)
            .unwrap();
        memory
            .write_exact(range.start(), &crate::testing::asm::S_ENDPGM.to_le_bytes())
            .unwrap();
        let mut options = TranslateOptions::compute(32, 0);
        options.strict_mode_writes = true;
        let cache = SharedModuleCache::new(0, 0);
        // Keep the worker queue active while no thread drains it. All work
        // either cancels or is claimed inline, independently of scheduling.
        cache.shared.lock().workers.push(std::thread::spawn(|| {}));
        let request = || {
            cache.request(
                &memory,
                mapping,
                range,
                &options,
                Lowering::Compute {
                    local_size: [32, 1, 1],
                    lds_bytes: 0,
                    wave: crate::wave::WaveLowering::Native { subgroup: 32 },
                },
            )
        };
        for attempts in [1, 16, 128] {
            for _ in 0..attempts {
                drop(request());
            }
            assert_eq!(cache.jobs(), 0);
            assert!(cache.shared.lock().queue.is_empty());
        }
        request().wait().unwrap();
        assert_eq!(cache.jobs(), 0);
        assert!(cache.shared.lock().queue.is_empty());
    }
}
