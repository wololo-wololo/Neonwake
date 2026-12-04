//! Asynchronous file reads (#67 slice 7).
//!
//! A read too large to copy inside one sealed epoch blocks its caller with
//! [`Coordinator::block`]. A small fixed pool of host threads reads it into
//! pooled host buffers, up to two slices of one read at a time, while guest
//! code runs, and wakes the driver with the coordinator's [`Notifier`] as
//! each slice lands. Each later sealed epoch copies at most one slice's
//! worth of bytes into guest memory, in file order (prefix semantics, see
//! `files::copy_prefix`), queues the next slice, and completes the read
//! with [`Coordinator::complete`] once it is whole, at the end of the file,
//! or at the first unwritable byte. Seeks that wait behind a read at the
//! descriptor offset are answered here too. A read can instead belong to a
//! queued submission (`queued`), whose caller is not blocked: when it is
//! whole, the submission is handed back to run its next record.
use super::errno::{self, Convention, Errno};
use super::files::{Files, ReadCall, copy_prefix, fill};
use super::{Ret, Width};
use crate::Error;
use crate::coordinator::{Coordinator, MemoryPort, Notifier, Sealed, WaitToken};
use nw_kernel::{FileHandle, Services};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

/// Sizes of the read path. Every cap is fixed at dispatcher creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadLimits {
    /// Reads of at most this many bytes copy inside the sealed epoch of the
    /// call, without blocking.
    pub sync_max: u64,
    /// Bytes per host read and the most bytes all reads copy into guest
    /// memory in one sealed epoch.
    pub slice: usize,
    /// Host reader threads.
    pub workers: usize,
    /// Pooled host buffers of `slice` bytes, allocated on first use.
    pub buffers: usize,
}
impl ReadLimits {
    /// 64 KiB synchronous, 4 MiB slices, 2 readers and 4 buffers (16 MiB of
    /// host memory at most). See STARTUP_SERVICES.md for the measurements.
    pub const DEFAULT: Self = Self {
        sync_max: 64 << 10,
        slice: 4 << 20,
        workers: 2,
        buffers: 4,
    };
    pub(super) fn valid(&self) -> bool {
        self.slice > 0 && self.workers > 0 && self.buffers > 0
    }
}

/// How a dispatcher reads files: its limits, and the coordinator's
/// notifier its host readers wake the driver with.
#[derive(Clone)]
pub struct ReadPath {
    pub limits: ReadLimits,
    pub notifier: Notifier,
}

/// `ssize_t` and `off_t`: the read and seek results.
const SIZE: Ret = Ret::Int {
    width: Width::W64,
    signed: true,
};

/// Slices of one read in the pool at once: the next slice is read while
/// the current one waits for its epoch, so host I/O overlaps the copy.
const DEPTH: u32 = 2;

struct Job {
    id: u64,
    handle: FileHandle,
    offset: u64,
    /// A pooled buffer of any length, with capacity for `len`; the reader
    /// sizes it off the seal and overwrites every byte (`fill`).
    buffer: Vec<u8>,
    len: usize,
}
struct Finished {
    id: u64,
    offset: u64,
    buffer: Vec<u8>,
    result: Result<(), Error>,
}
#[derive(Default)]
struct PoolState {
    jobs: VecDeque<Job>,
    done: VecDeque<Finished>,
    stop: bool,
}
struct Shared {
    state: Mutex<PoolState>,
    work: Condvar,
    notifier: Notifier,
    /// Tests: a delay before each host read, to catch a reader mid-job.
    #[cfg(test)]
    delay: std::time::Duration,
    /// Tests: reader threads still running.
    #[cfg(test)]
    live: std::sync::atomic::AtomicUsize,
}
impl Shared {
    /// Every update leaves the queues valid, so a poisoned lock is usable.
    fn lock(&self) -> std::sync::MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The host reader threads. Dropping the pool stops and joins them.
struct Pool {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}
impl Pool {
    fn new(
        services: &Services,
        workers: usize,
        notifier: Notifier,
        #[cfg(test)] delay: std::time::Duration,
    ) -> Result<Self, Error> {
        let shared = Arc::new(Shared {
            state: Mutex::new(PoolState::default()),
            work: Condvar::new(),
            notifier,
            #[cfg(test)]
            delay,
            #[cfg(test)]
            live: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut pool = Self {
            shared,
            threads: Vec::new(),
        };
        for _ in 0..workers {
            let (shared, services) = (pool.shared.clone(), services.clone());
            #[cfg(test)]
            shared
                .live
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let thread = thread::Builder::new()
                .name("nw-reader".into())
                .spawn(move || work(&shared, &services))
                .map_err(|_| Error::Thread)?;
            pool.threads.push(thread);
        }
        Ok(pool)
    }
    fn submit(&self, job: Job) {
        self.shared.lock().jobs.push_back(job);
        self.shared.work.notify_one();
    }
    fn take_done(&self) -> VecDeque<Finished> {
        std::mem::take(&mut self.shared.lock().done)
    }
    fn has_done(&self) -> bool {
        !self.shared.lock().done.is_empty()
    }

    fn stop(&mut self) -> Result<(), Error> {
        if self.threads.is_empty() {
            return Ok(());
        }
        self.shared.lock().stop = true;
        self.shared.work.notify_all();
        let mut failed = false;
        for thread in self.threads.drain(..) {
            failed |= thread.join().is_err();
        }
        if failed { Err(Error::Thread) } else { Ok(()) }
    }
}
impl Drop for Pool {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
fn work(shared: &Shared, services: &Services) {
    loop {
        let mut state = shared.lock();
        let mut job = loop {
            if state.stop {
                #[cfg(test)]
                shared
                    .live
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                return;
            }
            match state.jobs.pop_front() {
                Some(job) => break job,
                None => {
                    state = shared
                        .work
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner)
                }
            }
        };
        drop(state);
        #[cfg(test)]
        thread::sleep(shared.delay);
        // Sizing (zeroing only what the buffer never held) happens here,
        // not in the seal; `fill` then overwrites all `len` bytes or fails.
        job.buffer.resize(job.len, 0);
        let result = fill(services, job.handle, job.offset, &mut job.buffer);
        shared.lock().done.push_back(Finished {
            id: job.id,
            offset: job.offset,
            buffer: job.buffer,
            result,
        });
        // The driver may be waiting: a landed slice is work for an epoch.
        shared.notifier.notify();
    }
}

/// Who a read answers when it ends.
pub(super) enum Owner {
    /// A blocked call, answered with its error convention (with its errno
    /// word under POSIX).
    Call {
        token: WaitToken,
        convention: Convention,
    },
    /// A queued submission, by id. Its reads were checked when submitted,
    /// so one that ends short ends the session (no answer is known).
    Submission(u32),
}

struct Read {
    owner: Owner,
    call: ReadCall,
    /// Start offset, once known (a descriptor-offset read may wait).
    start: u64,
    /// Bytes to copy: min(len, size - start).
    total: u64,
    /// Bytes copied to the guest.
    done: u64,
    /// Bytes handed to the pool.
    submitted: u64,
    /// Slices in the pool or awaiting their copy.
    outstanding: u32,
    /// Whether the read is in `pending`.
    queued: bool,
}
impl Read {
    fn wants_slice(&self) -> bool {
        self.submitted < self.total && self.outstanding < DEPTH
    }
}

/// A finished slice: read id, file offset, bytes (`None`: nothing to copy)
/// and the host read's result.
type Slice = (u64, u64, Option<Vec<u8>>, Result<(), Error>);

/// Test hooks, all off by default.
#[cfg(test)]
#[derive(Default)]
pub(super) struct Hooks {
    /// Copies are held: a read stays in flight at a chosen point.
    pub(super) held: bool,
    /// `start` waits for the first slice to land, so it is ready inside the
    /// epoch that blocked its caller.
    pub(super) land_in_start: bool,
    /// Buffer allocation fails.
    pub(super) no_memory: bool,
    /// Queuing a seek releases held copies, so the read it waits for can
    /// end in the epoch that blocked the seek.
    pub(super) release_on_seek: bool,
}

/// The asynchronous reads (and seeks queued behind them) of one dispatcher.
pub(super) struct Reads {
    limits: ReadLimits,
    pool: Pool,
    next: u64,
    reads: BTreeMap<u64, Read>,
    /// Reads that can take another slice, in order.
    pending: VecDeque<u64>,
    /// Finished slices (or reads with nothing to copy) awaiting a sealed
    /// epoch. A read's slices may land out of order; they copy in order.
    ready: VecDeque<Slice>,
    free: Vec<Vec<u8>>,
    allocated: usize,
    /// Blocked seeks waiting behind a read, by id, with the caller's error
    /// convention.
    seeks: BTreeMap<u64, (WaitToken, Convention)>,
    /// Submissions whose read became whole in this epoch, for `queued`.
    finished: Vec<u32>,
    /// Seeks that ran, awaiting their answer in a sealed epoch.
    seeks_ready: VecDeque<(u64, Result<u64, Errno>)>,
    #[cfg(test)]
    pub(super) slices: u64,
    /// The most bytes one sealed epoch copied.
    #[cfg(test)]
    pub(super) max_copied: usize,
    #[cfg(test)]
    pub(super) hooks: Hooks,
}

impl Reads {
    pub(super) fn new(
        limits: ReadLimits,
        services: &Services,
        notifier: Notifier,
    ) -> Result<Self, Error> {
        Self::with_pool(
            limits,
            Pool::new(
                services,
                limits.workers,
                notifier,
                #[cfg(test)]
                std::time::Duration::ZERO,
            )?,
        )
    }
    /// Tests: readers that sleep `delay` before each host read.
    #[cfg(test)]
    pub(super) fn delayed(
        limits: ReadLimits,
        services: &Services,
        notifier: Notifier,
        delay: std::time::Duration,
    ) -> Result<Self, Error> {
        Self::with_pool(
            limits,
            Pool::new(services, limits.workers, notifier, delay)?,
        )
    }
    fn with_pool(limits: ReadLimits, pool: Pool) -> Result<Self, Error> {
        Ok(Self {
            limits,
            pool,
            next: 0,
            reads: BTreeMap::new(),
            pending: VecDeque::new(),
            ready: VecDeque::new(),
            free: Vec::new(),
            allocated: 0,
            seeks: BTreeMap::new(),
            seeks_ready: VecDeque::new(),
            finished: Vec::new(),
            #[cfg(test)]
            slices: 0,
            #[cfg(test)]
            max_copied: 0,
            #[cfg(test)]
            hooks: Hooks::default(),
        })
    }
    pub(super) fn sync_max(&self) -> u64 {
        self.limits.sync_max
    }
    /// Reads in flight.
    pub(super) fn len(&self) -> usize {
        self.reads.len()
    }
    /// Slices handed to the pool and not yet copied, over every read.
    #[cfg(test)]
    pub(super) fn outstanding(&self) -> u32 {
        self.reads.values().map(|read| read.outstanding).sum()
    }
    /// Whether a host reader has finished a slice not yet taken.
    #[cfg(test)]
    pub(super) fn landed(&self) -> bool {
        self.pool.has_done()
    }
    /// Seeks blocked behind a read.
    #[cfg(test)]
    pub(super) fn seeks_waiting(&self) -> usize {
        self.seeks.len()
    }
    /// Reader threads still running.
    #[cfg(test)]
    pub(super) fn live_readers(&self) -> Box<dyn Fn() -> usize + Send + Sync> {
        let shared = self.pool.shared.clone();
        Box::new(move || shared.live.load(std::sync::atomic::Ordering::SeqCst))
    }
    /// Whether a sealed epoch has read work to do: a landed slice not yet
    /// sorted, a sorted one that can be copied or recycled now, or a seek
    /// to answer. O(buffers).
    pub(super) fn has_ready(&self) -> bool {
        #[cfg(test)]
        if self.hooks.held {
            return false;
        }
        !self.seeks_ready.is_empty()
            || self.pool.has_done()
            || self
                .ready
                .iter()
                .any(|slice| self.next_in_order(slice) != Some(false))
    }
    /// `None` for a slice of a read that ended (to recycle), else whether it
    /// is the next one its read copies.
    fn next_in_order(&self, (id, offset, buffer, _): &Slice) -> Option<bool> {
        let read = self.reads.get(id)?;
        Some(buffer.is_none() || *offset == read.start + read.done)
    }

    /// Starts a read for `owner`. O(log R + log D).
    pub(super) fn start(
        &mut self,
        files: &mut Files,
        call: ReadCall,
        owner: Owner,
    ) -> Result<(), Error> {
        let id = self.next;
        self.next += 1;
        let start = files.begin(id, call)?;
        self.reads.insert(
            id,
            Read {
                owner,
                call,
                start: 0,
                total: 0,
                done: 0,
                submitted: 0,
                outstanding: 0,
                queued: false,
            },
        );
        if let Some(start) = start {
            self.begin(files, id, start)?;
        }
        self.submit(files)?;
        #[cfg(test)]
        if self.hooks.land_in_start && self.reads[&id].outstanding > 0 {
            while !self.pool.has_done() {
                thread::yield_now();
            }
        }
        Ok(())
    }
    /// Queues a seek whose caller is blocked with `token` behind the read
    /// holding `file`'s offset. O(log R + log D).
    pub(super) fn start_seek(
        &mut self,
        files: &mut Files,
        file: u64,
        offset: i64,
        whence: i64,
        token: WaitToken,
        convention: Convention,
    ) -> Result<(), Error> {
        let id = self.next;
        self.next += 1;
        files.queue_seek(file, id, offset, whence)?;
        self.seeks.insert(id, (token, convention));
        #[cfg(test)]
        if self.hooks.release_on_seek {
            self.hooks.held = false;
        }
        Ok(())
    }
    /// Fixes a read's start offset and queues its first slices.
    fn begin(&mut self, files: &Files, id: u64, start: u64) -> Result<(), Error> {
        let read = self.reads.get_mut(&id).ok_or(Error::Host)?;
        read.start = start;
        read.total = files.span(ReadCall {
            at: Some(start),
            ..read.call
        });
        if read.total == 0 {
            self.ready.push_back((id, start, None, Ok(())));
        } else {
            read.queued = true;
            self.pending.push_back(id);
        }
        Ok(())
    }
    /// Hands slices of pending reads to the pool, in order, while buffers
    /// are free. A buffer that cannot be allocated while none exists would
    /// leave the read blocked forever: that is a host failure. O(slices
    /// submitted + reads dequeued).
    fn submit(&mut self, files: &Files) -> Result<(), Error> {
        while let Some(&id) = self.pending.front() {
            let read = self.reads.get_mut(&id).ok_or(Error::Host)?;
            if !read.wants_slice() {
                read.queued = false;
                self.pending.pop_front();
                continue;
            }
            let open = files.files.get(&read.call.file).ok_or(Error::Host)?;
            let mut buffer = match self.free.pop() {
                Some(buffer) => buffer,
                None if self.allocated < self.limits.buffers => {
                    let mut buffer = Vec::new();
                    #[cfg(test)]
                    let failed = self.hooks.no_memory;
                    #[cfg(not(test))]
                    let failed = false;
                    if failed || buffer.try_reserve_exact(self.limits.slice).is_err() {
                        // Buffers in use come back; with none, nothing will.
                        return if self.allocated == 0 {
                            Err(Error::Host)
                        } else {
                            Ok(())
                        };
                    }
                    self.allocated += 1;
                    buffer
                }
                None => return Ok(()),
            };
            let len = (read.total - read.submitted).min(self.limits.slice as u64) as usize;
            // Not cleared: the reader resizes it and `fill` overwrites it.
            buffer.truncate(len);
            let offset = read.start + read.submitted;
            read.submitted += len as u64;
            read.outstanding += 1;
            self.pool.submit(Job {
                id,
                handle: open.handle,
                offset,
                buffer,
                len,
            });
        }
        Ok(())
    }
    /// Queues a read for more slices if it wants them and is not queued.
    fn requeue(&mut self, id: u64) {
        if let Some(read) = self.reads.get_mut(&id)
            && !read.queued
            && read.wants_slice()
        {
            read.queued = true;
            self.pending.push_back(id);
        }
    }

    /// In a sealed epoch: copies finished slices in file order (at most
    /// `slice` bytes in all), queues next slices, completes finished reads
    /// and answers seeks that ran. A call blocked in this epoch waits for
    /// the next. Returns the calls completed; a host failure (the source
    /// changed, a copy failed) comes back with the count so far for
    /// `Coordinator::abort`. O(B + C * Q + R log R) for B bytes copied, C
    /// slices copied, Q <= `buffers` + R slices ready and R calls touched.
    pub(super) fn pump<P: MemoryPort>(
        &mut self,
        files: &mut Files,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
    ) -> Result<usize, (usize, Error)> {
        #[cfg(test)]
        if self.hooks.held {
            return Ok(0);
        }
        for finished in self.pool.take_done() {
            self.ready.push_back((
                finished.id,
                finished.offset,
                Some(finished.buffer),
                finished.result,
            ));
        }
        let fresh = sealed
            .requests()
            .fold(0u64, |set, (id, _)| set | 1 << id.index());
        let (mut index, mut copied, mut completed) = (0, 0, 0);
        while let Some(slice) = self.ready.get(index) {
            let (id, len) = (slice.0, slice.2.as_ref().map_or(0, Vec::len));
            match self.next_in_order(slice) {
                // A slice of a read that already ended: recycle its buffer.
                None => {
                    if let Some((_, _, Some(buffer), _)) = self.ready.remove(index) {
                        self.free.push(buffer);
                    }
                    continue;
                }
                Some(false) => {
                    index += 1;
                    continue;
                }
                Some(true) => {}
            }
            if let Owner::Call { token, .. } = &self.reads[&id].owner
                && fresh & 1 << token.participant().index() != 0
            {
                index += 1;
                continue;
            }
            if copied > 0 && copied + len > self.limits.slice {
                break;
            }
            let Some((id, _, buffer, result)) = self.ready.remove(index) else {
                break;
            };
            match self.copy(files, coordinator, sealed, id, buffer, result) {
                Ok((bytes, finished)) => {
                    copied += bytes;
                    completed += usize::from(finished);
                }
                Err(error) => return Err((completed, error)),
            }
            // This copy may make a skipped slice next in its read.
            index = 0;
        }
        #[cfg(test)]
        {
            self.max_copied = self.max_copied.max(copied);
        }
        match self.answer_seeks(coordinator, sealed, fresh) {
            Ok(seeks) => completed += seeks,
            Err(error) => return Err((completed, error)),
        }
        self.submit(files).map_err(|error| (completed, error))?;
        Ok(completed)
    }
    /// Answers the seeks that ran, except those blocked in this epoch.
    fn answer_seeks<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        fresh: u64,
    ) -> Result<usize, Error> {
        let mut answered = 0;
        let mut index = 0;
        while let Some(&(id, result)) = self.seeks_ready.get(index) {
            let (token, _) = self.seeks.get(&id).ok_or(Error::Host)?;
            if fresh & 1 << token.participant().index() != 0 {
                index += 1;
                continue;
            }
            self.seeks_ready.remove(index);
            let (token, convention) = self.seeks.remove(&id).ok_or(Error::Host)?;
            // Revalidate before the errno write, as `copy` does before its
            // copy: a session cancelled since the seek ran writes nothing.
            coordinator.check_completion(sealed, &token)?;
            let answer = errno::answer(coordinator, sealed, convention, result)?;
            coordinator
                .complete(sealed, token, SIZE.reply(answer))
                .map_err(|(_, error)| error)?;
            answered += 1;
        }
        Ok(answered)
    }
    /// Copies one finished slice, then queues the next or completes the read.
    /// Returns the bytes copied and whether the read completed.
    fn copy<P: MemoryPort>(
        &mut self,
        files: &mut Files,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        id: u64,
        buffer: Option<Vec<u8>>,
        result: Result<(), Error>,
    ) -> Result<(usize, bool), Error> {
        let read = self.reads.get(&id).ok_or(Error::Host)?;
        match &read.owner {
            Owner::Call { token, .. } => coordinator.check_completion(sealed, token)?,
            // No caller to revalidate: the session itself must be live.
            Owner::Submission(_) => {
                coordinator.check_service(sealed, &self.pool.shared.notifier)?
            }
        }
        let (address, done) = (read.call.address, read.done);
        let copied = match (&buffer, result) {
            (_, Err(error)) => Err(error),
            (Some(bytes), Ok(())) => {
                coordinator.service(sealed, |access| copy_prefix(access, address, done, bytes))
            }
            (None, Ok(())) => Ok(0),
        };
        let len = buffer.as_ref().map_or(0, Vec::len);
        if let Some(buffer) = buffer {
            self.free.push(buffer);
        }
        let copied = copied?;
        #[cfg(test)]
        {
            self.slices += u64::from(len > 0);
        }
        let read = self.reads.get_mut(&id).ok_or(Error::Host)?;
        read.done += copied as u64;
        read.outstanding = read.outstanding.saturating_sub(u32::from(len > 0));
        if copied == len && read.done < read.total {
            self.requeue(id);
            return Ok((copied, false));
        }
        let read = self.reads.remove(&id).ok_or(Error::Host)?;
        // Short of the span means a fault: the prefix stays written and
        // counted in the offset, and the answer is EFAULT (dofileread).
        let result = if read.done < read.total {
            Err(Errno::EFAULT)
        } else {
            Ok(read.done)
        };
        let next = files.finish(read.call, read.start + read.done)?;
        self.seeks_ready.extend(files.seeks_done.drain(..));
        if let Some((next, start)) = next {
            self.begin(files, next, start)?;
        }
        match read.owner {
            Owner::Call { token, convention } => {
                let answer = errno::answer(coordinator, sealed, convention, result)?;
                coordinator
                    .complete(sealed, token, SIZE.reply(answer))
                    .map_err(|(_, error)| error)?;
            }
            Owner::Submission(submission) => {
                result.map_err(|_| Error::UnsupportedProfile)?;
                self.finished.push(submission);
            }
        }
        Ok((copied, true))
    }

    /// The submissions whose read became whole since the last call.
    pub(super) fn take_finished(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.finished)
    }

    pub(super) fn stop(&mut self) -> Result<(), Error> {
        self.pool.stop()
    }

    /// Removes every read and queued seek and returns the tokens, for after
    /// `Coordinator::cancel` or `close` (see `Waits::drain`). Slices still
    /// in a host reader come back later and are dropped unread: nothing is
    /// written after this. O(R + D).
    pub(super) fn drain(&mut self, files: &mut Files) -> Result<Vec<WaitToken>, Error> {
        self.pending.clear();
        self.seeks_ready.clear();
        for (_, _, buffer, _) in self.ready.drain(..) {
            if let Some(buffer) = buffer {
                self.free.push(buffer);
            }
        }
        files.abandon_reads()?;
        self.finished.clear();
        let mut tokens: Vec<_> = std::mem::take(&mut self.reads)
            .into_values()
            .filter_map(|read| match read.owner {
                Owner::Call { token, .. } => Some(token),
                Owner::Submission(_) => None,
            })
            .collect();
        tokens.extend(
            std::mem::take(&mut self.seeks)
                .into_values()
                .map(|(token, _)| token),
        );
        Ok(tokens)
    }
}
