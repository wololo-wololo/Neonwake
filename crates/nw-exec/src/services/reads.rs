//! Asynchronous file reads (#67 slice 7).
//!
//! A read too large to copy inside one sealed epoch blocks its caller with
//! [`Coordinator::block`]. A small fixed pool of host threads reads it into
//! pooled host buffers, one slice at a time, while guest code runs. Each
//! later sealed epoch copies at most one slice's worth of bytes into guest
//! memory (prefix semantics, see `files::copy_prefix`), queues the next
//! slice, and completes the read with [`Coordinator::complete`] once it is
//! whole, at the end of the file, or at the first unwritable byte.
use super::errno::Errno;
use super::files::{Files, ReadCall, copy_prefix, fill};
use super::{Ret, Width};
use crate::Error;
use crate::coordinator::{Coordinator, MemoryPort, Sealed, WaitToken};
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

/// `ssize_t`: the read result.
const SIZE: Ret = Ret::Int {
    width: Width::W64,
    signed: true,
};

struct Job {
    id: u64,
    handle: FileHandle,
    offset: u64,
    buffer: Vec<u8>,
}
struct Finished {
    id: u64,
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
    fn new(services: &Services, workers: usize) -> Result<Self, Error> {
        let shared = Arc::new(Shared {
            state: Mutex::new(PoolState::default()),
            work: Condvar::new(),
        });
        let mut pool = Self {
            shared,
            threads: Vec::new(),
        };
        for _ in 0..workers {
            let (shared, services) = (pool.shared.clone(), services.clone());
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
}
impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.lock().stop = true;
        self.shared.work.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}
fn work(shared: &Shared, services: &Services) {
    loop {
        let mut state = shared.lock();
        let mut job = loop {
            if state.stop {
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
        let result = fill(services, job.handle, job.offset, &mut job.buffer);
        shared.lock().done.push_back(Finished {
            id: job.id,
            buffer: job.buffer,
            result,
        });
    }
}

struct Read {
    token: WaitToken,
    call: ReadCall,
    /// Start offset, once known (a descriptor-offset read may wait).
    start: u64,
    /// Bytes to copy: min(len, size - start).
    total: u64,
    done: u64,
}

/// A read id with its finished slice (`None`: nothing to copy) and the host
/// read's result.
type Slice = (u64, Option<Vec<u8>>, Result<(), Error>);

/// The asynchronous reads of one dispatcher.
pub(super) struct Reads {
    limits: ReadLimits,
    pool: Pool,
    next: u64,
    reads: BTreeMap<u64, Read>,
    /// Reads that need their next slice submitted, in order.
    pending: VecDeque<u64>,
    /// Finished slices (or reads with nothing to copy) awaiting a sealed
    /// epoch, in order.
    ready: VecDeque<Slice>,
    free: Vec<Vec<u8>>,
    allocated: usize,
    #[cfg(test)]
    pub(super) slices: u64,
    /// The most bytes one sealed epoch copied.
    #[cfg(test)]
    pub(super) max_copied: usize,
}

impl Reads {
    pub(super) fn new(limits: ReadLimits, services: &Services) -> Result<Self, Error> {
        Ok(Self {
            limits,
            pool: Pool::new(services, limits.workers)?,
            next: 0,
            reads: BTreeMap::new(),
            pending: VecDeque::new(),
            ready: VecDeque::new(),
            free: Vec::new(),
            allocated: 0,
            #[cfg(test)]
            slices: 0,
            #[cfg(test)]
            max_copied: 0,
        })
    }
    pub(super) fn sync_max(&self) -> u64 {
        self.limits.sync_max
    }
    /// Reads in flight.
    pub(super) fn len(&self) -> usize {
        self.reads.len()
    }
    /// Whether a sealed epoch has read work to finish.
    pub(super) fn has_ready(&self) -> bool {
        !self.ready.is_empty() || self.pool.has_done()
    }

    /// Starts a read whose caller is blocked with `token`. O(log R + log D).
    pub(super) fn start(&mut self, files: &mut Files, call: ReadCall, token: WaitToken) {
        let id = self.next;
        self.next += 1;
        let start = files.begin(id, call);
        self.reads.insert(
            id,
            Read {
                token,
                call,
                start: 0,
                total: 0,
                done: 0,
            },
        );
        if let Some(start) = start {
            self.begin(files, id, start);
        }
        self.submit(files);
    }
    /// Fixes a read's start offset and queues its first slice.
    fn begin(&mut self, files: &Files, id: u64, start: u64) {
        let Some(read) = self.reads.get_mut(&id) else {
            return;
        };
        read.start = start;
        read.total = files.span(ReadCall {
            at: Some(start),
            ..read.call
        });
        if read.total == 0 {
            self.ready.push_back((id, None, Ok(())));
        } else {
            self.pending.push_back(id);
        }
    }
    /// Hands pending slices to the pool while buffers are free.
    fn submit(&mut self, files: &Files) {
        while let Some(&id) = self.pending.front() {
            let Some(read) = self.reads.get(&id) else {
                self.pending.pop_front();
                continue;
            };
            let mut buffer = match self.free.pop() {
                Some(buffer) => buffer,
                None if self.allocated < self.limits.buffers => {
                    let mut buffer = Vec::new();
                    if buffer.try_reserve_exact(self.limits.slice).is_err() {
                        return;
                    }
                    self.allocated += 1;
                    buffer
                }
                None => return,
            };
            self.pending.pop_front();
            let len = (read.total - read.done).min(self.limits.slice as u64) as usize;
            buffer.clear();
            buffer.resize(len, 0);
            let Some(open) = files.files.get(&read.call.file) else {
                self.free.push(buffer);
                continue;
            };
            self.pool.submit(Job {
                id,
                handle: open.handle,
                offset: read.start + read.done,
                buffer,
            });
        }
    }

    /// In a sealed epoch: copies finished slices (at most `slice` bytes in
    /// all), queues next slices and completes finished reads, in order.
    /// A read blocked in this epoch waits for the next. Returns the reads
    /// completed; a host failure (the source changed, a copy failed) comes
    /// back with the count so far for `Coordinator::abort`. O(B + R log R)
    /// for B bytes copied and R reads touched.
    pub(super) fn pump<P: MemoryPort>(
        &mut self,
        files: &mut Files,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
    ) -> Result<usize, (usize, Error)> {
        for finished in self.pool.take_done() {
            if self.reads.contains_key(&finished.id) {
                self.ready
                    .push_back((finished.id, Some(finished.buffer), finished.result));
            } else {
                self.free.push(finished.buffer);
            }
        }
        let fresh = sealed
            .requests()
            .fold(0u64, |set, (id, _)| set | 1 << id.index());
        let (mut index, mut copied, mut completed) = (0, 0, 0);
        while let Some((id, buffer, _)) = self.ready.get(index) {
            let Some(read) = self.reads.get(id) else {
                index += 1;
                continue;
            };
            let len = buffer.as_ref().map_or(0, Vec::len);
            if fresh & 1 << read.token.participant().index() != 0 {
                index += 1;
                continue;
            }
            if copied > 0 && copied + len > self.limits.slice {
                break;
            }
            let Some((id, buffer, result)) = self.ready.remove(index) else {
                break;
            };
            let step = self.copy(files, coordinator, sealed, id, buffer, result);
            match step {
                Ok((bytes, finished)) => {
                    copied += bytes;
                    completed += usize::from(finished);
                }
                Err(error) => return Err((completed, error)),
            }
        }
        #[cfg(test)]
        {
            self.max_copied = self.max_copied.max(copied);
        }
        self.submit(files);
        Ok(completed)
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
        if copied == len && read.done < read.total {
            self.pending.push_back(id);
            return Ok((copied, false));
        }
        let read = self.reads.remove(&id).ok_or(Error::Host)?;
        let answer = if read.done == 0 && read.total > 0 {
            Errno::EFAULT.ret()
        } else {
            read.done
        };
        if let Some((next, start)) = files.finish(read.call, read.start + read.done)? {
            self.begin(files, next, start);
        }
        coordinator
            .complete(sealed, read.token, SIZE.reply(answer))
            .map_err(|(_, error)| error)?;
        Ok((copied, true))
    }

    /// Removes every read and returns the tokens, for after
    /// `Coordinator::cancel` or `close` (see `Waits::drain`). Slices still
    /// in a host reader come back later and are dropped unread: nothing is
    /// written after this. O(R + D).
    pub(super) fn drain(&mut self, files: &mut Files) -> Result<Vec<WaitToken>, Error> {
        self.pending.clear();
        for (_, buffer, _) in self.ready.drain(..) {
            if let Some(buffer) = buffer {
                self.free.push(buffer);
            }
        }
        files.abandon_reads()?;
        Ok(std::mem::take(&mut self.reads)
            .into_values()
            .map(|read| read.token)
            .collect())
    }
}
