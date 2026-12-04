//! Queued reads (#132): a second read path that names files by read id and
//! runs reads from command buffers.
//!
//! Two halves are served here. The kernel half resolves paths to read ids
//! and file sizes, refuses stat, and submits command buffers and waits for
//! them; it answers errors under the POSIX convention (`-1` and the
//! caller's errno word). The library half keeps command buffer objects and
//! encodes records into the guest buffer each one was given. Both halves
//! are host imports, so the record encoding is this module's own: fixed
//! [`RECORD`]-byte records (see `record`). A submission reads its records
//! back, checks every one, and runs them in order on the existing read path
//! (`reads`, `Owner::Submission`). A label is written in a sealed epoch,
//! only after every earlier read's bytes are in guest memory: completion
//! comes from the reads themselves, never from a timer. A read file is
//! pinned in `files` for the session, with no descriptor. The library half
//! has no known error status, so each of its refusals ends the session, as
//! does any case whose answer is not proven (see STARTUP_SERVICES.md).
use super::dispatch::int;
use super::errno::{self, Convention, Errno};
use super::files::{Files, IOSIZE_MAX, PATH_MAX, ReadCall, normalize};
use super::marshal::{checked, string};
use super::reads::{Owner, Reads};
use super::{ArgError, Args, Service, decode};
use crate::Error;
use crate::coordinator::{
    Coordinator, MemoryPort, Notifier, ParticipantId, Request, Sealed, ServiceAccess, WaitToken,
};
use nw_memory::GuestVa;
use std::collections::{BTreeMap, VecDeque};

/// Bytes of one encoded record: kind (u32), then a read's id (u32),
/// destination, length and file offset (u64 each), or a label's value
/// (u32), address (u64) and two zero words.
pub const RECORD: u64 = 32;
const READ: u32 = 1;
const LABEL: u32 = 2;
/// Paths one resolve call may name; more is a host cap (`Limit`).
pub const MAX_RESOLVE: u32 = 1 << 16;
/// Live command buffer objects; one more is `Limit`.
pub const MAX_COMMAND_BUFFERS: usize = 1024;
/// Submissions not yet run; one more is `Limit`.
pub const MAX_SUBMISSIONS: usize = 256;
/// One submitted snapshot stages at most the ordinary service copy budget.
pub(super) const MAX_COMMAND_BYTES: u64 = super::MAX_COPY as u64;
/// Total records charged to live submissions, including their consumed records
/// while the command deque still holds its allocation.
pub(super) const MAX_QUEUED_RECORDS: usize = 32_768;
/// Every case without a proven answer ends the session.
const REFUSED: Error = Error::UnsupportedProfile;

/// One command buffer object, keyed by its guest address (never read or
/// written: its layout is not this module's to define).
#[derive(Clone, Copy, Default)]
struct Buffer {
    base: u64,
    /// 0 until a buffer is set.
    size: u64,
    /// Bytes of records written, a multiple of RECORD.
    used: u64,
    /// The read object was constructed on it.
    reads: bool,
}

/// One checked record of a submission.
enum Command {
    Read(ReadCall),
    Label { at: GuestVa, value: u32 },
}

struct Submission {
    commands: VecDeque<Command>,
    records: usize,
    /// A read of it is on the read path.
    reading: bool,
    /// Calls blocked until it has run.
    waiters: Vec<WaitToken>,
}

/// One queued-read call, as `Dispatcher::serve` hands it over.
pub(super) struct Call<'a> {
    pub(super) participant: ParticipantId,
    pub(super) service: Service,
    pub(super) request: &'a Request,
    /// The caller's errno word, for the kernel half's errors.
    pub(super) errno: GuestVa,
}

/// The queued-read state of one dispatcher.
#[derive(Default)]
pub(super) struct Queued {
    /// Read ids by normalized path; id `i + 1` is `files[i]`. A path keeps
    /// its id for the session, so ids are never stale.
    ids: BTreeMap<String, u32>,
    /// (file key in `Files`, size) of each read id.
    files: Vec<(u64, u64)>,
    buffers: BTreeMap<u64, Buffer>,
    /// The last submission id issued; 0 before the first. Never reused.
    last: u32,
    /// Submissions that have not run to their end.
    submissions: BTreeMap<u32, Submission>,
    /// Sum of the live submissions' charged records.
    records: usize,
    /// Submissions with a record to run in this epoch.
    runnable: VecDeque<u32>,
    /// Waits whose submission has run, to complete.
    woken: VecDeque<WaitToken>,
}

impl Queued {
    /// Whether a sealed epoch has queued work: a submission to run or a
    /// wait to complete. O(1).
    pub(super) fn has_ready(&self) -> bool {
        !self.runnable.is_empty() || !self.woken.is_empty()
    }

    /// Calls blocked until a submission has run.
    #[cfg(test)]
    pub(super) fn waits(&self) -> usize {
        self.submissions.values().map(|s| s.waiters.len()).sum()
    }

    /// Retained command allocations and their logical record charge.
    #[cfg(test)]
    pub(super) fn snapshot_storage(&self) -> (usize, usize) {
        let allocations = self
            .submissions
            .values()
            .filter(|s| s.commands.capacity() > 0)
            .count();
        (allocations, self.records)
    }

    /// The (file key, size) of read id `id`. O(1).
    fn file(&self, id: u32) -> Option<(u64, u64)> {
        let index = usize::try_from(id).ok()?.checked_sub(1)?;
        self.files.get(index).copied()
    }

    /// Serves one queued-read call in a sealed epoch: answers it, or blocks
    /// a wait. `Err` is a host failure or a refusal that ends the session.
    pub(super) fn serve<P: MemoryPort + 'static>(
        &mut self,
        files: &mut Files,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        call: Call<'_>,
    ) -> Result<(), Error> {
        let service = call.service;
        let signature = service.signature();
        let decoded =
            coordinator.service(sealed, |access| decode(access, &signature, call.request))?;
        let result = match (service, decoded) {
            (_, Err(fault)) => Err(Errno::of_fault(fault, service.path_arg(fault.arg))),
            (Service::QueuedResolve | Service::QueuedResolveEach, Ok(args)) => {
                let each = service == Service::QueuedResolveEach;
                coordinator.service(sealed, |access| self.resolve(access, files, &args, each))?
            }
            // The record layout is not proven, and the manifest keeps no
            // time to put in it: refused, and nothing is written.
            (Service::QueuedStat, Ok(args)) => match self.file(int(&args, 0)? as u32) {
                Some(_) => Err(Errno::EOPNOTSUPP),
                None => Err(Errno::EBADF),
            },
            (Service::QueuedSubmit | Service::QueuedSubmitResult, Ok(args)) => {
                let result = service == Service::QueuedSubmitResult;
                coordinator.service(sealed, |access| self.submit(access, &args, result))?
            }
            (Service::QueuedWait, Ok(args)) => {
                let id = int(&args, 0)? as u32;
                match self.submissions.get_mut(&id) {
                    Some(submission) => {
                        let token = coordinator.block(sealed, call.participant)?;
                        submission.waiters.push(token);
                        return Ok(());
                    }
                    None if id == 0 || id > self.last => Err(Errno::EINVAL),
                    // Issued and run to its end.
                    None => Ok(0),
                }
            }
            (_, Ok(args)) => {
                coordinator.service(sealed, |access| self.library(access, service, &args))?;
                Ok(0)
            }
        };
        let rax = errno::answer(coordinator, sealed, Convention::Posix(call.errno), result)?;
        coordinator.respond(sealed, call.participant, signature.ret.reply(rax))
    }

    /// The library half: every refusal ends the session. O(log B) for B
    /// command buffers, plus one checked record write.
    fn library<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        service: Service,
        args: &Args,
    ) -> Result<(), Error> {
        let key = int(args, 0)? as u64;
        if service == Service::CommandsCreate {
            if key == 0 || self.buffers.contains_key(&key) {
                return Err(REFUSED);
            }
            if self.buffers.len() >= MAX_COMMAND_BUFFERS {
                return Err(Error::Limit);
            }
            self.buffers.insert(key, Buffer::default());
            return Ok(());
        }
        let buffer = self.buffers.get_mut(&key).ok_or(REFUSED)?;
        let word = |i| int(args, i).map(|value| value as u64);
        match service {
            Service::CommandsDestroy if !buffer.reads => {
                self.buffers.remove(&key);
            }
            Service::CommandsReset => buffer.used = 0,
            Service::CommandsSetBuffer => {
                let (base, size) = (word(1)?, word(2)?);
                let len = usize::try_from(size).map_err(|_| REFUSED)?;
                if base == 0
                    || size == 0
                    || checked(access.check(GuestVa(base), len, true))?.is_err()
                {
                    return Err(REFUSED);
                }
                *buffer = Buffer {
                    base,
                    size,
                    used: 0,
                    reads: buffer.reads,
                };
            }
            Service::CommandsWriteLabel => {
                let (at, value, flags) = (word(1)?, word(2)?, word(3)?);
                let value = u32::try_from(value).map_err(|_| REFUSED)?;
                if at == 0 || flags != 0 {
                    return Err(REFUSED);
                }
                encode(access, buffer, LABEL, value, [at, 0, 0])?;
            }
            Service::ReadCommandsCreate if !buffer.reads => buffer.reads = true,
            Service::ReadCommandsDestroy if buffer.reads => buffer.reads = false,
            Service::ReadCommandsFile if buffer.reads => {
                let id = word(3)? as u32;
                encode(access, buffer, READ, id, [word(4)?, word(5)?, word(6)?])?;
            }
            _ => return Err(REFUSED),
        }
        Ok(())
    }

    /// Resolves `count` paths, each `prefix + path`, to read ids and sizes,
    /// written to the two arrays only when every path resolved. A failure
    /// of a one-path call is its guest error; any other failure ends the
    /// session, since the meaning of the opaque last word in a failed or
    /// per-path answer is not proven. O(count (L + log F)) for paths of L
    /// bytes over F distinct files.
    fn resolve<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        files: &mut Files,
        args: &Args,
        each: bool,
    ) -> Result<Result<u64, Errno>, Error> {
        let prefix = args.input(0).ok_or(Error::Host)?;
        let word = |i| int(args, i).map(|value| value as u64);
        let (paths, count, ids, sizes) = (word(1)?, word(2)? as u32, word(3)?, word(4)?);
        let fail = |errno| {
            if each || count != 1 {
                Err(REFUSED)
            } else {
                Ok(Err(errno))
            }
        };
        if count == 0 {
            return Err(REFUSED);
        }
        if count > MAX_RESOLVE {
            return Err(Error::Limit);
        }
        let n = count as usize;
        for (at, len, write) in [
            (ids, 4 * n, true),
            (sizes, 8 * n, true),
            (paths, 8 * n, false),
        ] {
            if at == 0 || checked(access.check(GuestVa(at), len, write))?.is_err() {
                return fail(Errno::EFAULT);
            }
        }
        let mut pointers = Vec::new();
        pointers
            .try_reserve_exact(8 * n)
            .map_err(|_| Error::Limit)?;
        pointers.resize(8 * n, 0);
        access.read(GuestVa(paths), &mut pointers)?;
        let (mut id_bytes, mut size_bytes) = (Vec::new(), Vec::new());
        id_bytes
            .try_reserve_exact(4 * n)
            .map_err(|_| Error::Limit)?;
        size_bytes
            .try_reserve_exact(8 * n)
            .map_err(|_| Error::Limit)?;
        let mut path = Vec::new();
        for pointer in pointers.as_chunks::<8>().0 {
            let at = u64::from_le_bytes(*pointer);
            if at == 0 {
                return fail(Errno::EFAULT);
            }
            path.clear();
            path.extend_from_slice(prefix);
            match string(access, GuestVa(at), PATH_MAX as usize, &mut path)? {
                Ok(_) => {}
                Err(ArgError::Unterminated) => return fail(Errno::ENAMETOOLONG),
                Err(_) => return fail(Errno::EFAULT),
            }
            // Joined with or without a separator, the two must name the
            // same path: which one the call means is not proven.
            if !prefix.ends_with(b"/") && !path[prefix.len()..].starts_with(b"/") {
                return Err(REFUSED);
            }
            if path.len() >= PATH_MAX as usize {
                return fail(Errno::ENAMETOOLONG);
            }
            match self.id(files, &path)? {
                Ok((id, size)) => {
                    id_bytes.extend_from_slice(&id.to_le_bytes());
                    size_bytes.extend_from_slice(&size.to_le_bytes());
                }
                Err(errno) => return fail(errno),
            }
        }
        // Both ranges were checked above, in this sealed epoch.
        access.write(GuestVa(ids), &id_bytes)?;
        access.write(GuestVa(sizes), &size_bytes)?;
        Ok(Ok(0))
    }

    /// The read id of a guest path, pinning its file on first use.
    /// O(L + log F).
    fn id(&mut self, files: &mut Files, path: &[u8]) -> Result<Result<(u32, u64), Errno>, Error> {
        let path = match normalize(path) {
            Ok(path) => path,
            Err(errno) => return Ok(Err(errno)),
        };
        if let Some(&id) = self.ids.get(&path) {
            return Ok(Ok((id, self.file(id).ok_or(Error::Host)?.1)));
        }
        let id = u32::try_from(self.files.len() + 1).map_err(|_| Error::Limit)?;
        let (file, size) = match files.pin(&path)? {
            Ok(found) => found,
            Err(errno) => return Ok(Err(errno)),
        };
        self.files.push((file, size));
        self.ids.insert(path, id);
        Ok(Ok((id, size)))
    }

    /// Reads a command buffer's records back, checks each one and queues
    /// the submission; with `result`, writes the result (0) and the new
    /// submission id first. O(log B + R + log S) for B command buffers, R
    /// records and S submissions, plus O(log M + K) per canonical range
    /// check over M mappings crossing K spans.
    fn submit<P: MemoryPort>(
        &mut self,
        access: &mut ServiceAccess<'_, P>,
        args: &Args,
        result: bool,
    ) -> Result<Result<u64, Errno>, Error> {
        let Some(&buffer) = self.buffers.get(&(int(args, 0)? as u64)) else {
            return Ok(Err(Errno::EINVAL));
        };
        if self.submissions.len() >= MAX_SUBMISSIONS || buffer.used > MAX_COMMAND_BYTES {
            return Err(Error::Limit);
        }
        let id = self.last.checked_add(1).ok_or(Error::Limit)?;
        let used = usize::try_from(buffer.used).map_err(|_| Error::Host)?;
        let records = used / RECORD as usize;
        if self.records + records > MAX_QUEUED_RECORDS {
            return Err(Error::Limit);
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(used).map_err(|_| Error::Limit)?;
        bytes.resize(used, 0);
        if used > 0 {
            if checked(access.check(GuestVa(buffer.base), used, false))?.is_err() {
                return Ok(Err(Errno::EFAULT));
            }
            access.read(GuestVa(buffer.base), &mut bytes)?;
        }
        let mut commands = VecDeque::new();
        commands
            .try_reserve_exact(records)
            .map_err(|_| Error::Limit)?;
        for record in bytes.as_chunks::<{ RECORD as usize }>().0 {
            match self.record(access, record)? {
                Ok(command) => commands.push_back(command),
                Err(errno) => return Ok(Err(errno)),
            }
        }
        if result {
            let outputs = [&0u32.to_le_bytes()[..], &id.to_le_bytes()];
            if let Err(fault) = args.write(access, &outputs)? {
                return Ok(Err(Errno::of_fault(fault, false)));
            }
        }
        self.last = id;
        self.records += records;
        self.submissions.insert(
            id,
            Submission {
                commands,
                records,
                reading: false,
                waiters: Vec::new(),
            },
        );
        self.runnable.push_back(id);
        Ok(Ok(0))
    }

    /// Checks one record: a known kind, a known read id, a read inside its
    /// file (past the end has no proven answer: refused) and writable
    /// destinations. O(log M) range checks.
    fn record<P: MemoryPort>(
        &self,
        access: &ServiceAccess<'_, P>,
        record: &[u8; RECORD as usize],
    ) -> Result<Result<Command, Errno>, Error> {
        let (words, _) = record.as_chunks::<4>();
        let word = |i: usize| u32::from_le_bytes(words[i]);
        let (quads, _) = record[8..].as_chunks::<8>();
        let [at, len, offset] = [0, 1, 2].map(|i| u64::from_le_bytes(quads[i]));
        let writable = |at: u64, len: u64| -> Result<bool, Error> {
            let len = usize::try_from(len).map_err(|_| Error::UnsupportedHost)?;
            Ok(len == 0 || checked(access.check(GuestVa(at), len, true))?.is_ok())
        };
        match word(0) {
            READ => {
                let Some((file, size)) = self.file(word(1)) else {
                    return Ok(Err(Errno::EBADF));
                };
                if len > IOSIZE_MAX || offset.checked_add(len).is_none_or(|end| end > size) {
                    return Err(REFUSED);
                }
                if !writable(at, len)? {
                    return Ok(Err(Errno::EFAULT));
                }
                Ok(Ok(Command::Read(ReadCall {
                    file,
                    address: at,
                    len,
                    at: Some(offset),
                })))
            }
            LABEL if len == 0 && offset == 0 => {
                if !writable(at, 4)? {
                    return Ok(Err(Errno::EFAULT));
                }
                Ok(Ok(Command::Label {
                    at: GuestVa(at),
                    value: word(1),
                }))
            }
            _ => Ok(Err(Errno::EINVAL)),
        }
    }

    /// In a sealed epoch, after `Reads::pump`: runs every submission that
    /// can run (records in order, each read to its end before the next
    /// record), then completes the waits of submissions that ran, except
    /// waits blocked in this epoch. Returns the waits completed; a host
    /// failure comes back with the count so far. O(C + W) for C records
    /// run and W waits, plus their reads and label writes.
    pub(super) fn pump<P: MemoryPort>(
        &mut self,
        files: &mut Files,
        reads: &mut Reads,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        owner: &Notifier,
    ) -> Result<usize, (usize, Error)> {
        for id in reads.take_finished() {
            let submission = self.submissions.get_mut(&id).ok_or((0, Error::Host))?;
            submission.reading = false;
            self.runnable.push_back(id);
        }
        while let Some(id) = self.runnable.pop_front() {
            self.run(files, reads, coordinator, sealed, owner, id)
                .map_err(|error| (0, error))?;
        }
        let fresh = sealed
            .requests()
            .fold(0u64, |set, (id, _)| set | 1 << id.index());
        let reply = Service::QueuedWait.signature().ret.reply(0);
        let (mut index, mut completed) = (0, 0);
        while let Some(token) = self.woken.get(index) {
            if fresh & 1 << token.participant().index() != 0 {
                index += 1;
                continue;
            }
            let token = self.woken.remove(index).ok_or((completed, Error::Host))?;
            coordinator
                .complete(sealed, token, reply)
                .map_err(|(_, error)| (completed, error))?;
            completed += 1;
        }
        Ok(completed)
    }

    /// Runs submission `id` until a read is in flight or it has run.
    fn run<P: MemoryPort>(
        &mut self,
        files: &mut Files,
        reads: &mut Reads,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        owner: &Notifier,
        id: u32,
    ) -> Result<(), Error> {
        let submission = self.submissions.get_mut(&id).ok_or(Error::Host)?;
        while !submission.reading
            && let Some(command) = submission.commands.pop_front()
        {
            match command {
                Command::Label { at, value } => {
                    // A cancelled session writes nothing.
                    coordinator.check_service(sealed, owner)?;
                    coordinator.service(sealed, |access| {
                        // Checked at submit; no answer is known if the guest
                        // took the label away since.
                        if checked(access.check(at, 4, true))?.is_err() {
                            return Err(REFUSED);
                        }
                        access.write(at, &value.to_le_bytes())
                    })?;
                }
                Command::Read(call) => {
                    reads.start(files, call, Owner::Submission(id))?;
                    submission.reading = true;
                }
            }
        }
        if !submission.reading
            && let Some(done) = self.submissions.remove(&id)
        {
            self.records -= done.records;
            self.woken.extend(done.waiters);
        }
        Ok(())
    }

    /// Forgets every submission and returns the blocked waits' tokens, for
    /// after `Coordinator::cancel` or `close` (see `Waits::drain`). Read ids
    /// and command buffers stay. O(S + W).
    pub(super) fn drain(&mut self) -> Vec<WaitToken> {
        self.runnable.clear();
        self.records = 0;
        let mut tokens: Vec<_> = self.woken.drain(..).collect();
        for submission in std::mem::take(&mut self.submissions).into_values() {
            tokens.extend(submission.waiters);
        }
        tokens
    }
}

/// Appends one record at the buffer's end; a buffer that is not set, full
/// or no longer writable is refused. O(log M).
fn encode<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    buffer: &mut Buffer,
    kind: u32,
    word: u32,
    quads: [u64; 3],
) -> Result<(), Error> {
    if buffer.size == 0 || buffer.size - buffer.used < RECORD {
        return Err(REFUSED);
    }
    let at = GuestVa(buffer.base + buffer.used);
    if checked(access.check(at, RECORD as usize, true))?.is_err() {
        return Err(REFUSED);
    }
    let mut record = [0; RECORD as usize];
    record[..4].copy_from_slice(&kind.to_le_bytes());
    record[4..8].copy_from_slice(&word.to_le_bytes());
    for (slot, quad) in record[8..].as_chunks_mut::<8>().0.iter_mut().zip(quads) {
        slot.copy_from_slice(&quad.to_le_bytes());
    }
    access.write(at, &record)?;
    buffer.used += RECORD;
    Ok(())
}
