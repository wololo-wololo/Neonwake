//! Queued reads over the model-port harness of `dispatch_tests`: real
//! participant threads, a real read pool and a generated read-only tree.
use super::*;
use crate::services::queued::{MAX_COMMAND_BYTES, MAX_QUEUED_RECORDS, MAX_RESOLVE, RECORD};

/// The guest buffer records are encoded into, and its length.
const CMD: u64 = BUF + (1 << 20) + 0x8000;
const CMD_LEN: u64 = 0xc0;
const LABEL: u64 = CMD + 0x1000;
const IDS: u64 = CMD + 0x2000;
const SIZES: u64 = CMD + 0x3000;
/// The opaque last word of a resolve: it must never be written.
const EXTRA: u64 = CMD + 0x4000;
const EXTRA_SENTINEL: u64 = 0xe1e2_e3e4_e5e6_e7e8;
/// A command buffer object: a key, never dereferenced (not even mapped).
const OBJECT: u64 = 0x7777_0000;
/// The two opaque words of the read-object calls.
const WORDS: [u64; 2] = [0x5151, 0x5252];
const PATHS: u64 = DATA + 0x100;
const PREFIX: u64 = DATA + 0x200;
const NAMES: u64 = DATA + 0x400;

impl Guest {
    fn put(&mut self, at: u64, bytes: &[u8]) {
        self.participant.write(GuestVa(at), bytes).unwrap();
    }
    fn cstr(&mut self, at: u64, text: &[u8]) {
        let mut bytes = text.to_vec();
        bytes.push(0);
        self.put(at, &bytes);
    }
    fn word32(&mut self, at: u64) -> u32 {
        u32::from_le_bytes(self.read(at, 4).try_into().unwrap())
    }
    /// Stages `prefix` at PREFIX and `names` as C strings with their
    /// pointer array at PATHS; returns resolve arguments into IDS and SIZES.
    fn stage(&mut self, prefix: &[u8], names: &[&[u8]]) -> [u64; 6] {
        self.cstr(PREFIX, prefix);
        for (i, name) in names.iter().enumerate() {
            let at = NAMES + 0x80 * i as u64;
            self.cstr(at, name);
            self.put(PATHS + 8 * i as u64, &at.to_le_bytes());
        }
        [PREFIX, PATHS, names.len() as u64, IDS, SIZES, EXTRA]
    }
    /// A resolve of staged paths: (RAX, errno word).
    fn resolve(&mut self, service: Service, prefix: &[u8], names: &[&[u8]]) -> (i64, u64) {
        let args = self.stage(prefix, names);
        self.bridged(service, &args)
    }
    /// The read id of one path under `/app/`.
    fn id(&mut self, name: &[u8]) -> u64 {
        assert_eq!(self.resolve(Service::QueuedResolve, b"/app/", &[name]).0, 0);
        u64::from(self.word32(IDS))
    }
    /// A library call that must succeed.
    fn library(&mut self, service: Service, args: &[u64]) {
        assert_eq!(self.call(service, args), Ok(0), "{service:?}");
    }
    /// The seven-argument read record call; the last argument is a stack
    /// slot.
    fn read_file(&mut self, id: u64, dst: u64, len: u64, offset: u64) -> Result<i64, Error> {
        self.put(STACK + 8, &offset.to_le_bytes());
        let args = [OBJECT, WORDS[0], WORDS[1], id, dst, len];
        self.raw(import_of(Service::ReadCommandsFile), &args)
    }
    /// A fresh command buffer with read records allowed, over CMD.
    fn commands(&mut self) {
        self.library(Service::CommandsCreate, &[OBJECT]);
        self.library(Service::ReadCommandsCreate, &[OBJECT, WORDS[0], WORDS[1]]);
        self.library(Service::CommandsSetBuffer, &[OBJECT, CMD, CMD_LEN]);
        self.library(Service::CommandsReset, &[OBJECT]);
    }
    /// Records one read and then a label write of `value`, label cleared
    /// and followed by four bytes the label write must leave alone.
    fn read_then_label(&mut self, id: u64, dst: u64, len: u64, value: u64) {
        self.library(Service::CommandsReset, &[OBJECT]);
        self.put(LABEL, &[0, 0, 0, 0, 0x77, 0x77, 0x77, 0x77]);
        assert_eq!(self.read_file(id, dst, len, 0), Ok(0));
        self.library(Service::CommandsWriteLabel, &[OBJECT, LABEL, value, 0]);
    }
    /// A submit with a result: (RAX, errno word, result, submission id).
    fn submit_result(&mut self, priority: u64) -> (i64, u64, u32, u32) {
        self.put(LABEL + 8, &[0xa5; 8]);
        let args = [OBJECT, priority, LABEL + 8, LABEL + 12];
        let (rax, errno) = self.bridged(Service::QueuedSubmitResult, &args);
        (rax, errno, self.word32(LABEL + 8), self.word32(LABEL + 12))
    }
}

fn efault() -> (i64, u64) {
    (-1, errno_word(Errno::EFAULT))
}

const COMMAND_RECORDS: usize = (MAX_COMMAND_BYTES / RECORD) as usize;
const RESULT: u64 = LABEL + 8;

fn record_snapshot(g: &mut Guest, records: usize) {
    let id = g.id(b"small.txt");
    g.commands();
    g.library(
        Service::CommandsSetBuffer,
        &[OBJECT, BUF, MAX_COMMAND_BYTES + RECORD],
    );
    assert_eq!(g.read_file(id, BUF + (1 << 19), 1, 0), Ok(0));
    for _ in 1..records {
        g.library(Service::CommandsWriteLabel, &[OBJECT, LABEL, 7, 0]);
    }
}

#[test]
fn queued_snapshot_limits_refuse_before_writing_result_or_id() {
    // Either one oversized buffer or a legal buffer after the total budget
    // has been charged. Hold the reads so earlier snapshots stay allocated.
    for over_buffer in [true, false] {
        let mut d = Driver::with(false, SLICED, Limits::DEFAULT, 0);
        d.dispatcher.hold_reads(true);
        let guest = d.guests(1).pop().unwrap();
        let worker = d.spawn(guest, move |g| {
            record_snapshot(g, COMMAND_RECORDS + usize::from(over_buffer));
            if !over_buffer {
                for _ in 0..MAX_QUEUED_RECORDS / COMMAND_RECORDS {
                    g.library(Service::QueuedSubmit, &[OBJECT, 0]);
                }
            }
            g.put(RESULT, &[0xa5; 8]);
            g.call(
                Service::QueuedSubmitResult,
                &[OBJECT, 0, RESULT, RESULT + 4],
            )
        });
        assert_eq!(d.run(1), Err(Error::Limit));
        assert_eq!(worker.join().unwrap(), Err(Error::Closed));
        let mut result = [0; 8];
        d.memory.read_exact(GuestVa(RESULT), &mut result).unwrap();
        assert_eq!(result, [0xa5; 8]);
    }
}

#[test]
fn queued_snapshot_budget_is_reusable_after_completion() {
    let mut d = Driver::with(false, SLICED, Limits::DEFAULT, 0);
    d.dispatcher.hold_reads(true);
    let guest = d.guests(1).pop().unwrap();
    let worker = d.spawn(guest, |g| {
        record_snapshot(g, COMMAND_RECORDS);
        let count = (MAX_QUEUED_RECORDS / COMMAND_RECORDS) as u64;
        for id in 1..=count {
            assert_eq!(g.submit_result(0), (0, ERRNO_SENTINEL, 0, id as u32));
        }
        for id in 1..=count {
            assert_eq!(g.call(Service::QueuedWait, &[id])?, 0);
        }
        assert_eq!(g.submit_result(0), (0, ERRNO_SENTINEL, 0, count as u32 + 1));
        assert_eq!(g.call(Service::QueuedWait, &[count + 1])?, 0);
        Ok::<_, Error>(g.word32(LABEL))
    });
    d.run_while(|d| d.dispatcher.queued_waits() == 0).unwrap();
    assert_eq!(
        d.dispatcher.reads_in_flight(),
        MAX_QUEUED_RECORDS / COMMAND_RECORDS
    );
    d.dispatcher.hold_reads(false);
    d.run(1).unwrap();
    assert_eq!(worker.join().unwrap(), Ok(7));
    assert_eq!(d.end(), 0);
}

#[test]
fn queued_snapshot_retains_one_allocation_with_linear_record_charge() {
    for records in [1, 32, COMMAND_RECORDS] {
        let mut d = Driver::with(false, SLICED, Limits::DEFAULT, 0);
        d.dispatcher.hold_reads(true);
        let guest = d.guests(1).pop().unwrap();
        let worker = d.spawn(guest, move |g| {
            record_snapshot(g, records);
            assert_eq!(g.submit_result(0), (0, ERRNO_SENTINEL, 0, 1));
            g.call(Service::QueuedWait, &[1])
        });
        d.run_while(|d| d.dispatcher.queued_waits() == 0).unwrap();
        assert_eq!(d.dispatcher.queued.snapshot_storage(), (1, records));
        d.dispatcher.hold_reads(false);
        d.run(1).unwrap();
        assert_eq!(worker.join().unwrap(), Ok(0));
        assert_eq!(d.dispatcher.queued.snapshot_storage(), (0, 0));
        assert_eq!(d.end(), 0);
    }
}

#[test]
fn queued_resolve_names_each_path_once_and_answers_posix_errors() {
    let mut d = Driver::new(false);
    let (steps, ids, sizes, extra) = d.solo(|g| {
        g.put(EXTRA, &EXTRA_SENTINEL.to_le_bytes());
        let mut steps = vec![g.resolve(Service::QueuedResolve, b"/app/", &[b"small.txt"])];
        let small = g.word32(IDS);
        // The same file through the other separator placement: same id.
        steps.push(g.resolve(Service::QueuedResolve, b"/app", &[b"/small.txt"]));
        let again = g.word32(IDS);
        steps.push(g.resolve(
            Service::QueuedResolveEach,
            b"/app/",
            &[b"sub/big.bin", b"small.txt", b"empty"],
        ));
        let ids: Vec<_> = (0..3).map(|i| g.word32(IDS + 4 * i)).collect();
        let sizes: Vec<_> = (0..3).map(|i| g.word(SIZES + 8 * i)).collect();
        // Failures leave both arrays alone.
        g.fill(IDS, 16, 0xa5);
        g.fill(SIZES, 16, 0xa5);
        steps.push(g.resolve(Service::QueuedResolve, b"/app/", &[b"missing"]));
        steps.push(g.resolve(Service::QueuedResolve, b"/app/", &[b"../app/empty"]));
        steps.push(g.bridged(Service::QueuedResolve, &[0, PATHS, 1, IDS, SIZES, EXTRA]));
        steps.push(g.bridged(Service::QueuedResolve, &[PREFIX, PATHS, 1, IDS, 0, EXTRA]));
        steps.push(g.bridged(
            Service::QueuedResolve,
            &[PREFIX, PATHS, 1, ROM, SIZES, EXTRA],
        ));
        steps.push(g.bridged(
            Service::QueuedResolve,
            &[PREFIX, HOLE, 1, IDS, SIZES, EXTRA],
        ));
        g.put(PATHS, &0u64.to_le_bytes());
        steps.push(g.bridged(
            Service::QueuedResolve,
            &[PREFIX, PATHS, 1, IDS, SIZES, EXTRA],
        ));
        // A name without a NUL within PATH_MAX, then a joined path too long.
        g.put(PATHS, &NAMES.to_le_bytes());
        g.fill(NAMES, PATH_MAX as usize + 8, b'a');
        steps.push(g.bridged(
            Service::QueuedResolve,
            &[PREFIX, PATHS, 1, IDS, SIZES, EXTRA],
        ));
        let mut long = vec![b'a'; 500];
        long[0] = b'/';
        long[499] = b'/';
        steps.push(g.resolve(Service::QueuedResolve, &long, &[&[b'b'; 600][..]]));
        let untouched = (g.read(IDS, 16), g.read(SIZES, 16));
        assert_eq!(untouched, (vec![0xa5; 16], vec![0xa5; 16]));
        // Stat writes nothing: a known id is refused, an unknown one is EBADF.
        g.fill(LABEL, 256, 0x3c);
        for id in [u64::from(small), 0, 99] {
            steps.push(g.bridged(Service::QueuedStat, &[id, LABEL]));
        }
        assert_eq!(g.read(LABEL, 256), vec![0x3c; 256]);
        assert_eq!(again, small);
        (steps, ids, sizes, g.word(EXTRA))
    });
    let ok = (0, ERRNO_SENTINEL);
    let failed = |errno| (-1, errno_word(errno));
    let expected = [
        ok,
        ok,
        ok,
        failed(Errno::ENOENT),
        failed(Errno::ENOTCAPABLE),
        efault(),
        efault(),
        efault(),
        efault(),
        efault(),
        failed(Errno::ENAMETOOLONG),
        failed(Errno::ENAMETOOLONG),
        failed(Errno::EOPNOTSUPP),
        failed(Errno::EBADF),
        failed(Errno::EBADF),
    ];
    assert_eq!(steps, expected);
    // Distinct files have distinct ids; a path keeps its id.
    assert_eq!(ids[1], ids.iter().copied().min().unwrap());
    assert!(ids[0] != ids[1] && ids[0] != ids[2] && ids[1] != ids[2]);
    assert_eq!(sizes, [BIG_LEN as u64, SMALL.len() as u64, 0]);
    assert_eq!(extra, EXTRA_SENTINEL);
    assert_eq!(d.end(), 0);
    // A read id pins its file for the session, never as a descriptor.
    assert_eq!(d.dispatcher.open_files(), 0);
    assert_eq!(d.kernel.services().open_files(), Ok(3));
    let services = d.kernel.services();
    drop(d);
    assert_eq!(services.open_files(), Ok(0));
}

#[test]
fn a_queued_read_writes_its_label_only_after_every_byte_landed() {
    let mut d = Driver::with(true, SLICED, Limits::DEFAULT, 0);
    let released = Arc::new(AtomicBool::new(false));
    let seen = released.clone();
    d.dispatcher.hold_reads(true);
    let done = d.finished.load(Ordering::SeqCst);
    let guest = d.guests(1).pop().unwrap();
    let worker = d.spawn(guest, move |g| {
        let id = g.id(b"sub/big.bin");
        g.commands();
        g.read_then_label(id, BUF, BIG_LEN as u64, 4);
        let submitted = g.bridged(Service::QueuedSubmit, &[OBJECT, 1]);
        // The guest polls guest memory, as the label's reader does.
        let after_release = loop {
            g.participant.safepoint()?;
            if g.word32(LABEL) == 4 {
                break seen.load(Ordering::SeqCst);
            }
            thread::yield_now();
        };
        // The label is never ahead of the bytes it covers.
        let whole = g
            .read(BUF, BIG_LEN)
            .iter()
            .enumerate()
            .all(|(i, &b)| b == big(i));
        Ok::<_, Error>((submitted, whole, after_release))
    });
    d.run_while(|d| d.dispatcher.reads_in_flight() == 0)
        .unwrap();
    // Held: neither epochs nor a long clock advance write the label.
    for _ in 0..4 {
        d.advance(Duration::from_secs(60));
        d.epoch().unwrap();
    }
    assert_eq!(d.dispatcher.reads_in_flight(), 1);
    released.store(true, Ordering::SeqCst);
    d.dispatcher.hold_reads(false);
    d.run(done + 1).unwrap();
    let (submitted, whole, after_release) = worker.join().unwrap().unwrap();
    assert_eq!(submitted, (0, ERRNO_SENTINEL));
    assert!(whole);
    assert!(after_release, "the label appeared while the read was held");
    assert_eq!(d.dispatcher.reads_in_flight(), 0);
    assert_eq!(d.end(), 0);
}

#[test]
fn queued_submissions_have_unique_ids_and_a_wait_blocks_until_its_submission_ran() {
    let mut d = Driver::with(false, SLICED, Limits::DEFAULT, 0);
    d.dispatcher.hold_reads(true);
    let done = d.finished.load(Ordering::SeqCst);
    let guest = d.guests(1).pop().unwrap();
    let worker = d.spawn(guest, move |g| {
        let id = g.id(b"sub/big.bin");
        g.commands();
        g.read_then_label(id, BUF, BIG_LEN as u64, 9);
        let first = g.submit_result(1);
        let wait = g.bridged(Service::QueuedWait, &[u64::from(first.3)]);
        // Waking means the submission ran: label and bytes are there, and
        // the label write is exactly four bytes.
        let label = g.word(LABEL);
        let whole = g
            .read(BUF, BIG_LEN)
            .iter()
            .enumerate()
            .all(|(i, &b)| b == big(i));
        let mut steps = vec![wait];
        // A run submission answers at once; never-issued ids are refused.
        for sid in [u64::from(first.3), u64::from(first.3) + 1, 0, u64::MAX] {
            steps.push(g.bridged(Service::QueuedWait, &[sid]));
        }
        // A failed submit, by a bad record or a faulting output, submits
        // nothing and consumes no id.
        g.library(Service::CommandsReset, &[OBJECT]);
        assert_eq!(g.read_file(99, BUF, 4, 0), Ok(0));
        steps.push(g.bridged(
            Service::QueuedSubmitResult,
            &[OBJECT, 1, LABEL + 8, LABEL + 12],
        ));
        g.read_then_label(id, BUF, BIG_LEN as u64, 9);
        steps.push(g.bridged(Service::QueuedSubmitResult, &[OBJECT, 1, 0, LABEL + 12]));
        steps.push(g.bridged(Service::QueuedSubmitResult, &[OBJECT, 1, LABEL + 8, ROM]));
        steps.push(g.bridged(Service::QueuedSubmit, &[OBJECT + 1, 1]));
        // Priority is a scheduling hint: any value runs the same records.
        let second = g.submit_result(5);
        let wait = g.bridged(Service::QueuedWait, &[u64::from(second.3)]);
        steps.push(wait);
        (first, second, label, whole, steps)
    });
    d.run_while(|d| d.dispatcher.queued_waits() == 0).unwrap();
    // Blocked on the coordinator while its read is held.
    assert_eq!(d.dispatcher.reads_in_flight(), 1);
    d.dispatcher.hold_reads(false);
    d.run(done + 1).unwrap();
    let (first, second, label, whole, steps) = worker.join().unwrap();
    let ok = (0, ERRNO_SENTINEL);
    assert_eq!(first, (0, ERRNO_SENTINEL, 0, 1));
    assert_eq!(second, (0, ERRNO_SENTINEL, 0, 2));
    assert_eq!((label, whole), (0x7777_7777_0000_0009, true));
    let einval = (-1, errno_word(Errno::EINVAL));
    assert_eq!(
        steps,
        [
            ok,
            ok,
            einval,
            einval,
            einval,
            (-1, errno_word(Errno::EBADF)),
            efault(),
            efault(),
            einval,
            ok
        ]
    );
    assert_eq!(d.dispatcher.queued_waits(), 0);
    assert_eq!(d.end(), 0);
}

#[test]
fn submitted_records_are_checked_before_any_of_them_runs() {
    let mut d = Driver::new(false);
    let (steps, label, dst) = d.solo(|g| {
        let small = g.id(b"small.txt");
        g.commands();
        g.fill(BUF, 64, 0x11);
        let mut steps = Vec::new();
        let mut submit = |g: &mut Guest| steps.push(g.bridged(Service::QueuedSubmit, &[OBJECT, 1]));
        // A good label first, then the bad record: neither runs.
        let bad_reads = [(99, BUF), (0, BUF), (small, ROM), (small, HOLE)];
        for (id, dst) in bad_reads {
            g.library(Service::CommandsReset, &[OBJECT]);
            g.library(Service::CommandsWriteLabel, &[OBJECT, LABEL, 5, 0]);
            assert_eq!(g.read_file(id, dst, 4, 0), Ok(0));
            submit(g);
        }
        g.library(Service::CommandsReset, &[OBJECT]);
        g.library(Service::CommandsWriteLabel, &[OBJECT, ROM, 5, 0]);
        submit(g);
        // The guest owns the buffer: a scribbled kind or reserved word is
        // a malformed record.
        for (offset, byte) in [(0, 7), (16, 1), (24, 1)] {
            g.library(Service::CommandsReset, &[OBJECT]);
            g.library(Service::CommandsWriteLabel, &[OBJECT, LABEL, 5, 0]);
            g.put(CMD + offset, &[byte]);
            submit(g);
        }
        (steps, g.word32(LABEL), g.read(BUF, 64))
    });
    let failed = |errno| (-1, errno_word(errno));
    let expected = [
        failed(Errno::EBADF),
        failed(Errno::EBADF),
        efault(),
        efault(),
        efault(),
        failed(Errno::EINVAL),
        failed(Errno::EINVAL),
        failed(Errno::EINVAL),
    ];
    assert_eq!(steps, expected);
    assert_eq!((label, dst), (0, vec![0x11; 64]));
    assert_eq!(d.end(), 0);
}

#[test]
fn records_fit_the_guest_buffer_and_are_this_module_s_own_encoding() {
    // One read and one label take 2 * RECORD bytes of the guest's buffer.
    const { assert!(2 * RECORD <= CMD_LEN) };
    let mut d = Driver::new(false);
    let (records, ok) = d.solo(|g| {
        let small = g.id(b"small.txt");
        g.commands();
        g.fill(CMD, CMD_LEN as usize, 0xee);
        g.read_then_label(small, BUF, 4, 6);
        let records = g.read(CMD, CMD_LEN as usize);
        (records, g.bridged(Service::QueuedSubmit, &[OBJECT, 1]))
    });
    assert_eq!(ok, (0, ERRNO_SENTINEL));
    let quad = |at: usize| u64::from_le_bytes(records[at..at + 8].try_into().unwrap());
    let word = |at: usize| u32::from_le_bytes(records[at..at + 4].try_into().unwrap());
    assert_eq!((word(0), quad(8), quad(16), quad(24)), (1, BUF, 4, 0));
    assert_eq!(
        (word(32), word(36), quad(40), quad(48), quad(56)),
        (2, 6, LABEL, 0, 0)
    );
    assert_eq!(&records[64..], &[0xee; CMD_LEN as usize - 64][..]);
    assert_eq!(d.end(), 0);
}

/// Runs `body` as one guest and returns the error that ended the session.
fn refused(services: impl FnOnce(&mut Guest) -> Result<i64, Error> + Send + 'static) -> Error {
    let mut d = Driver::new(false);
    let done = d.finished.load(Ordering::SeqCst);
    let guest = d.guests(1).pop().unwrap();
    let worker = d.spawn(guest, services);
    let error = d.run(done + 1).unwrap_err();
    assert_eq!(worker.join().unwrap(), Err(Error::Closed));
    assert_eq!(d.coordinator.failure(), Some(error));
    error
}

#[test]
fn queued_calls_without_a_proven_answer_end_the_session() {
    type Body = fn(&mut Guest) -> Result<i64, Error>;
    fn set(g: &mut Guest) {
        g.library(Service::CommandsCreate, &[OBJECT]);
    }
    let cases: [(&str, Body, Error); 17] = [
        (
            "read record before the read object",
            |g| {
                set(g);
                g.library(Service::CommandsSetBuffer, &[OBJECT, CMD, CMD_LEN]);
                g.read_file(1, BUF, 4, 0)
            },
            Error::UnsupportedProfile,
        ),
        (
            "record without a buffer",
            |g| {
                set(g);
                g.call(Service::CommandsWriteLabel, &[OBJECT, LABEL, 1, 0])
            },
            Error::UnsupportedProfile,
        ),
        (
            "full buffer",
            |g| {
                set(g);
                g.library(Service::CommandsSetBuffer, &[OBJECT, CMD, RECORD]);
                g.library(Service::CommandsWriteLabel, &[OBJECT, LABEL, 1, 0]);
                g.call(Service::CommandsWriteLabel, &[OBJECT, LABEL, 1, 0])
            },
            Error::UnsupportedProfile,
        ),
        (
            "buffer not writable",
            |g| {
                set(g);
                g.call(Service::CommandsSetBuffer, &[OBJECT, ROM, CMD_LEN])
            },
            Error::UnsupportedProfile,
        ),
        (
            "label flags",
            |g| {
                g.commands();
                g.call(Service::CommandsWriteLabel, &[OBJECT, LABEL, 1, 1])
            },
            Error::UnsupportedProfile,
        ),
        (
            "label value above 32 bits",
            |g| {
                g.commands();
                g.call(Service::CommandsWriteLabel, &[OBJECT, LABEL, 1 << 32, 0])
            },
            Error::UnsupportedProfile,
        ),
        (
            "object created twice",
            |g| {
                set(g);
                g.call(Service::CommandsCreate, &[OBJECT])
            },
            Error::UnsupportedProfile,
        ),
        (
            "null object",
            |g| g.call(Service::CommandsCreate, &[0]),
            Error::UnsupportedProfile,
        ),
        (
            "unknown object",
            |g| g.call(Service::CommandsReset, &[OBJECT]),
            Error::UnsupportedProfile,
        ),
        (
            "destroyed before its read object",
            |g| {
                g.commands();
                g.call(Service::CommandsDestroy, &[OBJECT])
            },
            Error::UnsupportedProfile,
        ),
        (
            "read object destroyed twice",
            |g| {
                g.commands();
                let words = [OBJECT, WORDS[0], WORDS[1]];
                g.library(Service::ReadCommandsDestroy, &words);
                g.call(Service::ReadCommandsDestroy, &words)
            },
            Error::UnsupportedProfile,
        ),
        (
            "read past the end of its file",
            |g| {
                let small = g.id(b"small.txt");
                g.commands();
                g.read_then_label(small, BUF, SMALL.len() as u64 + 1, 1);
                g.call(Service::QueuedSubmit, &[OBJECT, 1])
            },
            Error::UnsupportedProfile,
        ),
        (
            "no path",
            |g| {
                g.cstr(PREFIX, b"/app/");
                g.call(
                    Service::QueuedResolve,
                    &[PREFIX, PATHS, 0, IDS, SIZES, EXTRA],
                )
            },
            Error::UnsupportedProfile,
        ),
        (
            "separator placement not proven",
            |g| {
                let args = g.stage(b"/app", &[b"small.txt"]);
                g.call(Service::QueuedResolve, &args)
            },
            Error::UnsupportedProfile,
        ),
        (
            "one failed path of many",
            |g| {
                let args = g.stage(b"/app/", &[b"small.txt", b"missing"]);
                g.call(Service::QueuedResolve, &args)
            },
            Error::UnsupportedProfile,
        ),
        (
            "one failed path, answered per path",
            |g| {
                let args = g.stage(b"/app/", &[b"missing"]);
                g.call(Service::QueuedResolveEach, &args)
            },
            Error::UnsupportedProfile,
        ),
        (
            "too many paths",
            |g| {
                let count = u64::from(MAX_RESOLVE) + 1;
                g.call(
                    Service::QueuedResolve,
                    &[PREFIX, PATHS, count, IDS, SIZES, EXTRA],
                )
            },
            Error::Limit,
        ),
    ];
    for (case, body, error) in cases {
        assert_eq!(refused(body), error, "{case}");
    }
}

#[test]
fn a_cancelled_session_drops_its_queued_waits_and_writes_no_label() {
    let mut d = Driver::with(false, SLICED, Limits::DEFAULT, 0);
    d.dispatcher.hold_reads(true);
    let guest = d.guests(1).pop().unwrap();
    let worker = d.spawn(guest, move |g| {
        let id = g.id(b"sub/big.bin");
        g.commands();
        g.read_then_label(id, BUF, BIG_LEN as u64, 3);
        let first = g.submit_result(1);
        assert_eq!(first.0, 0);
        g.call(Service::QueuedWait, &[u64::from(first.3)])
    });
    d.run_while(|d| d.dispatcher.queued_waits() == 0).unwrap();
    // The wait's token comes back with the drain; the read is forgotten.
    assert_eq!(d.cancel(), 1);
    assert_eq!(worker.join().unwrap(), Err(Error::Cancelled));
    d.dispatcher.hold_reads(false);
    d.close();
    assert_eq!(d.dispatcher.queued_waits(), 0);
    let mut label = [0; 4];
    d.memory.read_exact(GuestVa(LABEL), &mut label).unwrap();
    assert_eq!(label, [0; 4]);
}

#[test]
fn a_wait_blocked_in_the_epoch_its_submission_ends_completes_in_the_next() {
    let mut d = Driver::with(false, SLICED, Limits::DEFAULT, 0);
    let step = Arc::new(AtomicUsize::new(0));
    let g_step = step.clone();
    d.dispatcher.hold_reads(true);
    let done = d.finished.load(Ordering::SeqCst);
    let guest = d.guests(1).pop().unwrap();
    let worker = d.spawn(guest, move |g| {
        let id = g.id(b"small.txt");
        g.commands();
        g.read_then_label(id, BUF, SMALL.len() as u64, 2);
        let first = g.submit_result(1);
        await_step(g, &g_step, 1)?;
        g.call(Service::QueuedWait, &[u64::from(first.3)])
    });
    d.run_while(|d| d.dispatcher.reads_in_flight() == 0)
        .unwrap();
    while !d.dispatcher.slice_landed() {
        thread::yield_now();
    }
    step.store(1, Ordering::SeqCst);
    // The wait is pending before its epoch, and the read is released for
    // that epoch: the wait blocks, then its submission ends in that epoch.
    while !d.coordinator.wait_for_request(LONG).unwrap().is_request() {}
    d.dispatcher.hold_reads(false);
    d.epoch().unwrap();
    assert_eq!(d.dispatcher.reads_in_flight(), 0);
    d.run(done + 1).unwrap();
    assert_eq!(worker.join().unwrap(), Ok(0));
    assert_eq!(d.end(), 0);
}

#[test]
fn an_empty_read_record_ends_and_its_label_follows() {
    let mut d = Driver::new(false);
    let (wait, label) = d.solo(|g| {
        let id = g.id(b"small.txt");
        g.commands();
        // A zero-length read names no destination bytes: null is fine.
        g.read_then_label(id, 0, 0, 3);
        let first = g.submit_result(1);
        assert_eq!(first.0, 0);
        let wait = g.bridged(Service::QueuedWait, &[u64::from(first.3)]);
        (wait, g.word32(LABEL))
    });
    assert_eq!((wait, label), ((0, ERRNO_SENTINEL), 3));
    assert_eq!(d.end(), 0);
}
