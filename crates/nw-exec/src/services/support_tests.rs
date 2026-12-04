//! Support providers over the real model-port coordinator with real
//! participant threads (#139): Request -> dispatcher -> provider -> Reply.
//! Keys and NIDs are synthetic; console codes are the documented values in
//! `support.rs`. Expected values come from independent oracles written here
//! (Rust's own slice and parse functions, and a separate calendar formula).
use super::{Date, ERANGE, Entropy, MAX_NEEDLE, random, rtc};
use crate::Error;
use crate::coordinator::{
    AddressMode, Coordinator, ImportId, ModelPort, Participant, Reply, Request, Wakeup,
};
use crate::services::preflight::{Import, STT_FUNC, check};
use crate::services::waits::Limits;
use crate::services::{
    DispatchError, Dispatcher, ProviderKey, ReadLimits, ReadPath, Registry, Service,
    catalog::Catalog, manifest,
};
use nw_kernel::{GuestClock, Kernel};
use nw_loader::container::linkage::Outcome as Linkage;
use nw_loader::container::sparse::linked::services::Error as CatalogError;
use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// A contiguous read-write region of many pages; `END` is unmapped.
const DATA: u64 = 0x10000;
const DATA_LEN: u64 = 0x40000;
const END: u64 = DATA + DATA_LEN;
const STACK: u64 = DATA + 0xf00;
const ERRNO: u64 = DATA + 0xf80;
/// Scratch areas the tests write strings and outputs to.
const A: u64 = DATA + 0x1000;
const B: u64 = DATA + 0x3000;
const C: u64 = DATA + 0x5000;
const ROM: u64 = 0x60000;
/// Never mapped.
const HOLE: u64 = 0x70000;
/// A read-write mapping shorter than a page, followed by unmapped bytes in
/// the same page.
const SUB: u64 = 0x80000;
const SUB_LEN: u64 = 16;
/// The copy and fill chunk of `support.rs`.
const CHUNK: u64 = 64 << 10;
const LONG: Duration = Duration::from_secs(20);
const MODULE: &[u8] = b"support-module";
const LIBRARY: &[u8] = b"support-library";
const FILL: u8 = 0xa5;
/// 2001-09-09T01:46:40.123456 UTC, in nanoseconds since the Unix epoch.
const WALL_NS: u64 = 1_000_000_000_123_456_789;

fn nid(i: usize) -> &'static [u8] {
    Box::leak(format!("suppsvc{i:02}--").into_bytes().into_boxed_slice())
}
fn key(i: usize) -> ProviderKey<'static> {
    ProviderKey {
        module: MODULE,
        library: LIBRARY,
        nid: nid(i),
        module_version: 0x101,
        library_version: 1,
    }
}
fn catalog() -> Vec<(ProviderKey<'static>, Service)> {
    Service::SUPPORT
        .iter()
        .enumerate()
        .map(|(i, &s)| (key(i), s))
        .collect()
}
fn registry() -> Registry {
    let providers: Vec<_> = catalog().iter().map(|&(k, s)| s.provider(k)).collect();
    Registry::new(&providers).unwrap()
}
fn import_of(service: Service) -> ImportId {
    ImportId(Service::SUPPORT.iter().position(|&s| s == service).unwrap() as u32)
}
fn code(value: u32) -> i64 {
    i64::from(value as i32)
}
fn memory() -> Memory {
    let memory = Memory::with_backend(1 << 20, Backend::Model);
    for (start, len, protection) in [
        (DATA, DATA_LEN, Protection::ReadWrite),
        (ROM, 4096, Protection::Read),
        (SUB, SUB_LEN, Protection::ReadWrite),
    ] {
        let backing = memory.allocate(len as usize).unwrap();
        let range = ByteRange::new(GuestVa(start), len).unwrap();
        memory.map(range, backing, 0, protection).unwrap();
    }
    memory
}

/// An authored entropy source: a counter, or a failure.
struct Counter {
    next: u8,
    fails: bool,
    calls: Arc<AtomicUsize>,
}
impl Entropy for Counter {
    fn fill(&mut self, out: &mut [u8]) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        for b in out.iter_mut() {
            *b = self.next;
            self.next = self.next.wrapping_add(1);
        }
        !self.fails
    }
}

struct Guest(Participant<ModelPort>);
impl Guest {
    fn call(&mut self, service: Service, args: &[u64]) -> Result<i64, Error> {
        let mut regs = [0; 6];
        regs[..args.len()].copy_from_slice(args);
        let request = Request {
            import: import_of(service),
            args: regs,
            rsp: GuestVa(STACK),
        };
        match self.0.call(request)? {
            Reply::Return { rax, .. } => Ok(rax as i64),
            Reply::Exit { .. } | Reply::Callback { .. } => Err(Error::Host),
        }
    }
    /// Page-sized writes: a participant access has a bounded window.
    fn put(&mut self, at: u64, bytes: &[u8]) {
        for (i, chunk) in bytes.chunks(4096).enumerate() {
            self.0.write(GuestVa(at + 4096 * i as u64), chunk).unwrap();
        }
    }
    fn fill(&mut self, at: u64, len: usize) {
        self.put(at, &vec![FILL; len]);
    }
    fn bytes(&mut self, at: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        for (i, chunk) in out.chunks_mut(4096).enumerate() {
            self.0.read(GuestVa(at + 4096 * i as u64), chunk).unwrap();
        }
        out
    }
    fn word(&mut self, at: u64) -> u64 {
        u64::from_le_bytes(self.bytes(at, 8).try_into().unwrap())
    }
    fn word32(&mut self, at: u64) -> u32 {
        u32::from_le_bytes(self.bytes(at, 4).try_into().unwrap())
    }
}

struct Driver {
    coordinator: Arc<Coordinator<ModelPort>>,
    /// The session's guest memory, readable after the session ends.
    memory: Memory,
    dispatcher: Dispatcher,
    finished: Arc<AtomicUsize>,
}
impl Driver {
    fn new() -> Self {
        Self::with_wall(Some(WALL_NS))
    }
    fn with_wall(wall: Option<u64>) -> Self {
        Self::with_memory(wall, memory())
    }
    fn with_memory(wall: Option<u64>, memory: Memory) -> Self {
        let kernel = Kernel::new(true);
        let registry = registry();
        let imports = catalog().into_iter().map(|(k, _)| Import {
            defined: false,
            identity: Some((k, STT_FUNC)),
            outcome: Linkage::MissingProvider,
        });
        let bindings = check(&registry, imports.collect::<Vec<_>>().into_iter()).unwrap();
        let coordinator = Arc::new(
            Coordinator::start(
                ModelPort::new(memory.clone()),
                AddressMode::CheckedTranslated,
            )
            .unwrap(),
        );
        let mut clock = GuestClock::new(kernel.services(), NonZeroU64::MIN);
        if let Some(wall) = wall {
            clock.set_wall(wall).unwrap();
        }
        let dispatcher = Dispatcher::new(
            &registry,
            &bindings,
            &catalog(),
            kernel.services(),
            clock,
            Limits::DEFAULT,
            ReadPath {
                limits: ReadLimits::DEFAULT,
                notifier: coordinator.notifier(),
            },
        )
        .unwrap();
        Self {
            coordinator,
            memory,
            dispatcher,
            finished: Arc::new(AtomicUsize::new(0)),
        }
    }
    fn entropy(&mut self, fails: bool) -> Arc<AtomicUsize> {
        let calls = Arc::new(AtomicUsize::new(0));
        self.dispatcher
            .install_entropy(Box::new(Counter {
                next: 1,
                fails,
                calls: calls.clone(),
            }))
            .unwrap();
        calls
    }
    fn guest(&mut self) -> Guest {
        let participant = self.coordinator.enter().unwrap();
        self.dispatcher
            .attach(participant.id(), GuestVa(ERRNO), false)
            .unwrap();
        Guest(participant)
    }
    fn spawn<T: Send + 'static>(
        &self,
        mut guest: Guest,
        body: impl FnOnce(&mut Guest) -> T + Send + 'static,
    ) -> JoinHandle<T> {
        let finished = self.finished.clone();
        thread::spawn(move || {
            let result = body(&mut guest);
            guest.0.exit();
            finished.fetch_add(1, Ordering::SeqCst);
            result
        })
    }
    fn epoch(&mut self) -> Result<(), Error> {
        let quiesced = self.coordinator.quiesce(LONG)?;
        let mut sealed = self.coordinator.seal(quiesced).map_err(|e| e.1)?;
        let calls: Vec<_> = sealed.calls().collect();
        let mut served = Ok(());
        for (id, call) in calls {
            served = served.and_then(|()| {
                self.dispatcher
                    .answer(&self.coordinator, &mut sealed, id, call)
            });
        }
        // A support call never blocks or leaves work behind.
        assert!(!self.dispatcher.has_ready());
        assert_eq!(self.dispatcher.waits().waiting(), 0);
        assert_eq!(self.dispatcher.reads_in_flight(), 0);
        match served {
            Ok(()) => self.coordinator.resume(sealed).map_err(|e| e.1),
            Err(error) => {
                self.coordinator.abort(sealed, error).map_err(|e| e.1)?;
                Err(error)
            }
        }
    }
    fn run(&mut self, count: usize) -> Result<(), Error> {
        let limit = Instant::now() + LONG;
        while self.finished.load(Ordering::SeqCst) < count {
            assert!(Instant::now() < limit, "driver timed out");
            match self
                .coordinator
                .wait_for_request(Duration::from_millis(2))?
            {
                Wakeup::Request => self.epoch()?,
                Wakeup::Notified | Wakeup::Timeout => {}
            }
        }
        Ok(())
    }
    fn solo<T: Send + 'static>(
        &mut self,
        body: impl FnOnce(&mut Guest) -> T + Send + 'static,
    ) -> T {
        let guest = self.guest();
        let done = self.finished.load(Ordering::SeqCst) + 1;
        let worker = self.spawn(guest, body);
        self.run(done).unwrap();
        worker.join().unwrap()
    }
    /// A guest body whose call ends the session; returns the session error
    /// and the body's result.
    fn peek(&self, at: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        self.memory.read_exact(GuestVa(at), &mut out).unwrap();
        out
    }
    fn aborts<T: Send + 'static>(
        &mut self,
        body: impl FnOnce(&mut Guest) -> T + Send + 'static,
    ) -> (Error, T) {
        let guest = self.guest();
        let done = self.finished.load(Ordering::SeqCst) + 1;
        let worker = self.spawn(guest, body);
        let error = self.run(done).unwrap_err();
        (error, worker.join().unwrap())
    }
}

/// Runs `prepare` then one call that must end the session; returns the
/// session error and what `inspect` sees in memory afterwards (read from the
/// model memory, which survives the session).
fn stops(
    service: Service,
    args: Vec<u64>,
    prepare: impl FnOnce(&mut Guest) + Send + 'static,
) -> Error {
    stops_in(Driver::new(), service, args, prepare).0
}
fn stops_in(
    mut d: Driver,
    service: Service,
    args: Vec<u64>,
    prepare: impl FnOnce(&mut Guest) + Send + 'static,
) -> (Error, Driver) {
    let (error, result) = d.aborts(move |g| {
        prepare(g);
        g.call(service, &args)
    });
    assert_eq!(result, Err(Error::Closed), "{service:?}");
    assert_eq!(d.coordinator.failure(), Some(error), "{service:?}");
    (error, d)
}

fn cstr(s: &[u8]) -> Vec<u8> {
    let mut v = s.to_vec();
    v.push(0);
    v
}

// ---------------------------------------------------------------- copy, fill

#[test]
fn copy_and_fill_write_exactly_the_requested_bytes_and_return_the_destination() {
    let mut d = Driver::new();
    let (results, copied, untouched, filled, overlap_fwd, overlap_back, big) = d.solo(|g| {
        let source: Vec<u8> = (0..=255).collect();
        g.put(A, &source);
        g.fill(B, 300);
        let mut r = vec![g.call(Service::MemCopy, &[B + 1, A, 256])];
        let copied = g.bytes(B + 1, 256);
        let untouched = [g.bytes(B, 1)[0], g.bytes(B + 257, 1)[0]];
        // Zero bytes touch nothing, even through null pointers.
        r.push(g.call(Service::MemCopy, &[0, 0, 0]));
        r.push(g.call(Service::MemFill, &[0, 7, 0]));
        // Only the low byte of the fill value counts.
        r.push(g.call(Service::MemFill, &[C, 0x1_23ab, 5]));
        let filled = g.bytes(C, 6);
        // Overlaps copy as memmove, in both directions.
        g.put(A, b"0123456789");
        r.push(g.call(Service::MemCopy, &[A + 2, A, 8]));
        let overlap_fwd = g.bytes(A, 10);
        g.put(A, b"0123456789");
        r.push(g.call(Service::MemCopy, &[A, A + 2, 8]));
        let overlap_back = g.bytes(A, 10);
        // A copy larger than one chunk and spanning many pages.
        let n = 0x1_1000u64;
        let pattern: Vec<u8> = (0..n).map(|i| (i * 7 % 251) as u8).collect();
        g.put(DATA + 0x1000, &pattern);
        r.push(g.call(Service::MemCopy, &[DATA + 0x1_2000, DATA + 0x1000, n]));
        let big = g.bytes(DATA + 0x1_2000, n as usize) == pattern;
        (r, copied, untouched, filled, overlap_fwd, overlap_back, big)
    });
    assert_eq!(
        results,
        [
            Ok((B + 1) as i64),
            Ok(0),
            Ok(0),
            Ok(C as i64),
            Ok((A + 2) as i64),
            Ok(A as i64),
            Ok((DATA + 0x1_2000) as i64)
        ]
    );
    assert_eq!(copied, (0..=255).collect::<Vec<u8>>());
    assert_eq!(untouched, [FILL, FILL]);
    assert_eq!(filled, [0xab, 0xab, 0xab, 0xab, 0xab, 0]);
    assert_eq!(overlap_fwd, b"0101234567");
    assert_eq!(overlap_back, b"2345678989");
    assert!(big);
}

#[test]
fn copy_and_fill_fault_before_writing_anything() {
    for (service, args) in [
        // Unreadable source, read-only or unmapped destination, a range that
        // runs off the mapped region, and wrapping arithmetic.
        (Service::MemCopy, vec![B, HOLE, 16]),
        (Service::MemCopy, vec![ROM, A, 16]),
        (Service::MemCopy, vec![B, END - 8, 16]),
        (Service::MemCopy, vec![END - 8, A, 16]),
        (Service::MemCopy, vec![B, u64::MAX - 4, 16]),
        (Service::MemFill, vec![ROM, 0, 1]),
        (Service::MemFill, vec![END - 8, 0, 16]),
    ] {
        let (error, d) = stops_in(Driver::new(), service, args, |g| {
            g.fill(B, 64);
            g.fill(END - 8, 8);
        });
        assert!(matches!(error, Error::Memory(_)), "{service:?}: {error:?}");
        assert_eq!(d.peek(B, 64), [FILL; 64], "{service:?}");
        assert_eq!(d.peek(END - 8, 8), [FILL; 8], "{service:?}");
    }
}

#[test]
fn copy_and_fill_check_whole_ranges_beyond_the_first_chunk() {
    // A fault past the first chunk: without the whole-range checks the first
    // chunk would land and the late fault would end the session as Host.
    let near_end = END - CHUNK - 16;
    let len = CHUNK + 32;
    for (service, args, guarded) in [
        // Destination runs off the mapped region after one chunk.
        (Service::MemCopy, vec![near_end, A, len], near_end),
        (Service::MemFill, vec![near_end, 0, len], near_end),
        // Source runs off the mapped region after one chunk.
        (Service::MemCopy, vec![A, near_end, len], A),
    ] {
        let (error, d) = stops_in(Driver::new(), service, args, move |g| {
            g.fill(A, len as usize);
            g.fill(near_end, (END - near_end) as usize);
        });
        assert!(matches!(error, Error::Memory(_)), "{service:?}: {error:?}");
        let span = if guarded == A { len } else { END - near_end };
        assert!(
            d.peek(guarded, span as usize).iter().all(|&b| b == FILL),
            "{service:?} wrote before faulting"
        );
    }
}

#[test]
fn overlapping_copies_larger_than_a_chunk_copy_as_memmove() {
    let n = CHUNK + 0x1000;
    let pattern: Vec<u8> = (0..n + 64).map(|i| (i * 13 % 251) as u8).collect();
    for (dst, src) in [
        (DATA + 0x1010, DATA + 0x1000),
        (DATA + 0x1000, DATA + 0x1010),
    ] {
        let mut d = Driver::new();
        let source = pattern.clone();
        let (result, got) = d.solo(move |g| {
            g.put(DATA + 0x1000, &source);
            let r = g.call(Service::MemCopy, &[dst, src, n]);
            (r, g.bytes(DATA + 0x1000, source.len()))
        });
        let mut expected = pattern.clone();
        let (s, t) = (
            (src - DATA - 0x1000) as usize,
            (dst - DATA - 0x1000) as usize,
        );
        expected.copy_within(s..s + n as usize, t);
        assert_eq!(result, Ok(dst as i64));
        assert!(got == expected, "dst {dst:#x} src {src:#x}");
    }
}

#[test]
fn copy_uses_canonical_overlap_when_guest_ranges_are_disjoint() {
    const WHOLE: u64 = 0x10_0000;
    const LOW_ALIAS: u64 = 0x20_0000;
    const HIGH_ALIAS: u64 = 0x30_0000;
    const SHIFT: usize = 4096;
    const SPAN: usize = 2 * CHUNK as usize + 64;

    let memory = memory();
    let backing = memory.allocate(SPAN + SHIFT).unwrap();
    for (at, len, offset) in [
        (WHOLE, SPAN + SHIFT, 0),
        (LOW_ALIAS, SPAN, SHIFT),
        (HIGH_ALIAS, SPAN, 0),
    ] {
        memory
            .map(
                ByteRange::new(GuestVa(at), len as u64).unwrap(),
                backing,
                offset as u64,
                Protection::ReadWrite,
            )
            .unwrap();
    }

    let mut driver = Driver::with_memory(Some(WALL_NS), memory);
    let observed = driver.solo(|guest| {
        let initial: Vec<_> = (0..SPAN + SHIFT).map(|i| (i * 13 % 251) as u8).collect();
        let mut observed = Vec::new();
        for n in [1, CHUNK as usize + 1, 2 * CHUNK as usize + 17] {
            for (dst, src, dst_offset, src_offset) in [
                (LOW_ALIAS, HIGH_ALIAS, SHIFT, 0),
                (HIGH_ALIAS, LOW_ALIAS, 0, SHIFT),
            ] {
                guest.put(WHOLE, &initial);
                let result = guest.call(Service::MemCopy, &[dst, src, n as u64]);
                let mut expected = initial.clone();
                expected.copy_within(src_offset..src_offset + n, dst_offset);
                let mismatch = guest
                    .bytes(WHOLE, initial.len())
                    .iter()
                    .zip(expected)
                    .position(|(&actual, want)| actual != want);
                observed.push((dst, n, result, mismatch));
            }
        }
        observed
    });
    for (dst, n, result, mismatch) in observed {
        assert_eq!(result, Ok(dst as i64), "destination {dst:#x}, length {n}");
        assert_eq!(mismatch, None, "destination {dst:#x}, length {n}");
    }
}

#[test]
fn copy_snapshots_small_nonmonotonic_aliases_and_refuses_large_ones() {
    const WHOLE: u64 = 0x10_0000;
    const SRC: u64 = 0x20_0000;
    const DST: u64 = 0x30_0000;
    for half in [CHUNK / 2, CHUNK] {
        let memory = memory();
        let backing = memory.allocate((2 * half) as usize).unwrap();
        let map = |at, len, offset| {
            memory
                .map(
                    ByteRange::new(GuestVa(at), len).unwrap(),
                    backing,
                    offset,
                    Protection::ReadWrite,
                )
                .unwrap();
        };
        map(WHOLE, 2 * half, 0);
        map(SRC, half, 0);
        map(SRC + half, half, half);
        map(DST, half, half);
        map(DST + half, half, 0);
        let mut initial = vec![0x31; (2 * half) as usize];
        initial[half as usize..].fill(0xc7);
        let mut driver = Driver::with_memory(Some(WALL_NS), memory);
        let input = initial.clone();
        let perform = move |guest: &mut Guest| {
            guest.put(WHOLE, &input);
            guest.call(Service::MemCopy, &[DST, SRC, 2 * half])
        };
        if half == CHUNK {
            assert_eq!(
                driver.aborts(perform),
                (Error::UnsupportedProfile, Err(Error::Closed))
            );
            assert!(
                driver.peek(WHOLE, initial.len()) == initial,
                "rejected copy wrote bytes"
            );
        } else {
            let (result, observed) =
                driver.solo(move |guest| (perform(guest), guest.bytes(WHOLE, (2 * half) as usize)));
            assert_eq!(result, Ok(DST as i64));
            initial.rotate_left(half as usize);
            assert!(observed == initial, "snapshot failed to swap the spans");
        }
    }
}

#[test]
fn scans_end_at_the_last_byte_of_a_sub_page_mapping() {
    // The page holding SUB is only partly mapped, so a read to the page end
    // fails; the scan must still succeed up to the last mapped byte.
    let mut d = Driver::new();
    let results = d.solo(|g| {
        let mut text = vec![b'y'; SUB_LEN as usize - 1];
        text.push(0);
        g.put(SUB, &text);
        g.put(A, &cstr(b"yy"));
        g.put(B, &cstr(&[b'y'; 15]));
        vec![
            g.call(Service::StrLength, &[SUB]),
            g.call(Service::StrCompare, &[SUB, B]),
            g.call(Service::StrFind, &[SUB, A]),
            g.call(Service::StrToUnsignedLong, &[SUB + SUB_LEN - 1, 0, 10]),
        ]
    });
    assert_eq!(results, [Ok(15), Ok(0), Ok(SUB as i64), Ok(0)]);
    // One byte further faults, like a native scan.
    let error = stops(Service::StrLength, vec![SUB], |g| {
        g.put(SUB, &[b'z'; SUB_LEN as usize])
    });
    assert!(matches!(error, Error::Memory(_)), "{error:?}");
}

// ------------------------------------------------------------------- strings

#[test]
fn length_stops_at_the_terminator_even_at_the_end_of_mapped_memory() {
    let mut d = Driver::new();
    let results = d.solo(|g| {
        g.put(A, &cstr(b"hello"));
        g.put(B, &[0]);
        // A string whose terminator is the last mapped byte, and one that
        // crosses many page boundaries.
        let tail = vec![b'x'; 5000];
        g.put(END - 5001, &cstr(&tail));
        vec![
            g.call(Service::StrLength, &[A]),
            g.call(Service::StrLength, &[B]),
            g.call(Service::StrLength, &[END - 5001]),
            g.call(Service::StrLength, &[END - 1]),
        ]
    });
    assert_eq!(results, [Ok(5), Ok(0), Ok(5000), Ok(0)]);
    // Without a terminator before the hole, the scan faults like a native one.
    let error = stops(Service::StrLength, vec![END - 3], |g| {
        g.put(END - 3, b"abc")
    });
    assert!(matches!(error, Error::Memory(_)), "{error:?}");
    let error = stops(Service::StrLength, vec![0], |_| {});
    assert!(matches!(error, Error::Memory(_)), "{error:?}");
}

#[test]
fn compare_has_the_sign_of_the_first_differing_unsigned_byte() {
    let cases: Vec<(&[u8], &[u8], u64)> = vec![
        (b"abc", b"abc", u64::MAX),
        (b"abc", b"abd", u64::MAX),
        (b"abd", b"abc", u64::MAX),
        (b"ab", b"abc", u64::MAX),
        (b"abc", b"ab", u64::MAX),
        (b"", b"", u64::MAX),
        (b"\x80", b"\x01", u64::MAX),
        (b"abcX", b"abcY", 3),
        (b"abcX", b"abcY", 4),
        (b"x", b"y", 0),
    ];
    let mut d = Driver::new();
    let inputs = cases.clone();
    let results = d.solo(move |g| {
        inputs
            .iter()
            .map(|&(a, b, n)| {
                g.put(A, &cstr(a));
                g.put(B, &cstr(b));
                if n == u64::MAX {
                    g.call(Service::StrCompare, &[A, B])
                } else {
                    g.call(Service::StrCompareBounded, &[A, B, n])
                }
            })
            .collect::<Vec<_>>()
    });
    for ((a, b, n), result) in cases.into_iter().zip(results) {
        let n = n.min(a.len().max(b.len()) as u64 + 1) as usize;
        let (a, b) = (cstr(a), cstr(b));
        let want = a[..n.min(a.len())].cmp(&b[..n.min(b.len())]);
        let got = result.unwrap() as i32;
        assert_eq!(got.cmp(&0), want, "{a:?} {b:?} {n}");
    }
    // A bounded compare never reads past its bound: the second string ends
    // at the hole without a terminator.
    let mut d = Driver::new();
    let result = d.solo(|g| {
        g.put(A, &cstr(b"abc"));
        g.put(END - 3, b"abc");
        g.call(Service::StrCompareBounded, &[A, END - 3, 3])
    });
    assert_eq!(result, Ok(0));
}

#[test]
fn bounded_copy_pads_or_truncates_and_append_terminates() {
    let mut d = Driver::new();
    let (results, padded, truncated, appended, limited) = d.solo(|g| {
        g.put(A, &cstr(b"abc"));
        g.fill(B, 16);
        let mut r = vec![g.call(Service::StrCopyBounded, &[B, A, 8])];
        let padded = g.bytes(B, 9);
        g.fill(B, 16);
        r.push(g.call(Service::StrCopyBounded, &[B, A, 2]));
        let truncated = g.bytes(B, 3);
        r.push(g.call(Service::StrCopyBounded, &[0, 0, 0]));
        g.fill(C, 16);
        g.put(C, &cstr(b"xy"));
        r.push(g.call(Service::StrAppendBounded, &[C, A, 10]));
        let appended = g.bytes(C, 7);
        g.fill(C, 16);
        g.put(C, &cstr(b"xy"));
        r.push(g.call(Service::StrAppendBounded, &[C, A, 1]));
        let limited = g.bytes(C, 5);
        // n == 0 touches neither string, as FreeBSD's strncat: even a
        // read-only destination and an unmapped source are not accessed.
        r.push(g.call(Service::StrAppendBounded, &[ROM, HOLE, 0]));
        (r, padded, truncated, appended, limited)
    });
    assert_eq!(
        results,
        [
            Ok(B as i64),
            Ok(B as i64),
            Ok(0),
            Ok(C as i64),
            Ok(C as i64),
            Ok(ROM as i64)
        ]
    );
    assert_eq!(padded, [b'a', b'b', b'c', 0, 0, 0, 0, 0, FILL]);
    assert_eq!(truncated, [b'a', b'b', FILL]);
    assert_eq!(appended, b"xyabc\0\xa5");
    assert_eq!(limited, [b'x', b'y', b'a', 0, FILL]);
}

#[test]
fn copies_read_their_whole_source_before_any_write() {
    // An unterminated source that runs into the hole faults before the
    // destination is touched.
    for service in [Service::StrCopyBounded, Service::StrAppendBounded] {
        let (error, d) = stops_in(Driver::new(), service, vec![B, END - 4, 64], |g| {
            g.fill(B, 64);
            g.put(B, &[0]);
            g.put(END - 4, b"abcd");
        });
        assert!(matches!(error, Error::Memory(_)), "{service:?}: {error:?}");
        assert_eq!(d.peek(B + 1, 63), [FILL; 63], "{service:?}");
        assert_eq!(d.peek(B, 1), [0], "{service:?}");
    }
    // A destination that is read-only, or too short before the hole, faults
    // with nothing written.
    let (error, d) = stops_in(
        Driver::new(),
        Service::StrCopyBounded,
        vec![END - 4, A, 8],
        |g| {
            g.put(A, &cstr(b"abc"));
            g.fill(END - 4, 4);
        },
    );
    assert!(matches!(error, Error::Memory(_)), "{error:?}");
    assert_eq!(d.peek(END - 4, 4), [FILL; 4]);
    let error = stops(Service::StrCopyBounded, vec![ROM, A, 4], |g| {
        g.put(A, &cstr(b"abc"))
    });
    assert!(matches!(error, Error::Memory(_)), "{error:?}");
    let (error, d) = stops_in(
        Driver::new(),
        Service::StrAppendBounded,
        vec![END - 4, A, 8],
        |g| {
            g.put(A, &cstr(b"abc"));
            g.put(END - 4, &[b'x', 0, FILL, FILL]);
        },
    );
    assert!(matches!(error, Error::Memory(_)), "{error:?}");
    assert_eq!(d.peek(END - 4, 4), [b'x', 0, FILL, FILL]);
}

/// A deterministic byte generator for oracle comparisons.
fn lcg(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state >> 33
}

#[test]
fn find_matches_the_slice_oracle_on_generated_inputs() {
    let mut seed = 0x139;
    let mut cases = Vec::new();
    for _ in 0..300 {
        let h: Vec<u8> = (0..lcg(&mut seed) % 40)
            .map(|_| b'a' + (lcg(&mut seed) % 3) as u8)
            .collect();
        let n: Vec<u8> = (0..lcg(&mut seed) % 5)
            .map(|_| b'a' + (lcg(&mut seed) % 3) as u8)
            .collect();
        cases.push((h, n));
    }
    // Borders that a naive restart would miss.
    cases.push((b"aaabaaabaab".to_vec(), b"aabaaab".to_vec()));
    cases.push((b"abababc".to_vec(), b"ababc".to_vec()));
    let mut d = Driver::new();
    let inputs = cases.clone();
    let results = d.solo(move |g| {
        inputs
            .iter()
            .map(|(h, n)| {
                g.put(A, &cstr(h));
                g.put(B, &cstr(n));
                g.call(Service::StrFind, &[A, B])
            })
            .collect::<Vec<_>>()
    });
    for ((h, n), result) in cases.into_iter().zip(results) {
        let want = if n.is_empty() {
            Some(0)
        } else {
            h.windows(n.len()).position(|w| w == n.as_slice())
        };
        let want = want.map_or(0, |i| (A + i as u64) as i64);
        assert_eq!(result, Ok(want), "{h:?} {n:?}");
    }
}

#[test]
fn find_refuses_a_needle_above_its_cap_and_reads_needles_up_to_it() {
    const NEEDLE: u64 = DATA + 0x8000;
    const HAYSTACK: u64 = DATA + 0x20000;
    let mut d = Driver::new();
    let result = d.solo(|g| {
        let mut needle = vec![b'n'; MAX_NEEDLE as usize];
        needle.push(0);
        g.put(NEEDLE, &needle);
        let mut haystack = vec![b'n'; MAX_NEEDLE as usize + 3];
        haystack[0] = b'x';
        haystack.push(0);
        g.put(HAYSTACK, &haystack);
        g.call(Service::StrFind, &[HAYSTACK, NEEDLE])
    });
    assert_eq!(result, Ok((HAYSTACK + 1) as i64));
    let error = stops(Service::StrFind, vec![A, NEEDLE], |g| {
        let mut needle = vec![b'n'; MAX_NEEDLE as usize + 1];
        needle.push(0);
        g.put(NEEDLE, &needle);
        g.put(A, &cstr(b"x"));
    });
    assert_eq!(error, Error::UnsupportedProfile);
}

// ------------------------------------------------------------------- strtoul

/// An independent `strtoul` oracle over a byte string: (value, consumed,
/// overflow), written from C11 7.22.1.4 without sharing the provider's code.
fn strtoul_oracle(s: &[u8], base: u32) -> (u64, usize, bool) {
    let mut i = 0;
    while i < s.len() && b" \t\n\x0b\x0c\r".contains(&s[i]) {
        i += 1;
    }
    let mut neg = false;
    if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
        neg = s[i] == b'-';
        i += 1;
    }
    let mut base = base;
    let hex_prefix = |j: usize| {
        j + 2 < s.len()
            && s[j] == b'0'
            && (s[j + 1] | 0x20) == b'x'
            && (s[j + 2] as char).is_ascii_hexdigit()
    };
    if (base == 0 || base == 16) && hex_prefix(i) {
        base = 16;
        i += 2;
    } else if base == 0 {
        base = if i < s.len() && s[i] == b'0' { 8 } else { 10 };
    }
    let start = i;
    let mut value: u128 = 0;
    while i < s.len() {
        match (s[i] as char).to_digit(36).filter(|&d| d < base) {
            Some(d) => value = (value * u128::from(base) + u128::from(d)).min(u128::MAX >> 1),
            None => break,
        }
        i += 1;
    }
    if i == start {
        return (0, 0, false);
    }
    if value > u128::from(u64::MAX) {
        return (u64::MAX, i, true);
    }
    let value = value as u64;
    (if neg { value.wrapping_neg() } else { value }, i, false)
}

#[test]
fn unsigned_parse_matches_the_oracle_and_sets_errno_only_on_overflow() {
    let cases: Vec<(&[u8], i64)> = vec![
        (b"  123abc", 10),
        (b"-1", 10),
        (b"+42", 0),
        (b"0x1f", 0),
        (b"0X1F", 16),
        (b"0x", 16),
        (b"0xg", 0),
        (b"017", 0),
        (b"08", 0),
        (b"", 10),
        (b"   ", 10),
        (b"+", 10),
        (b"-", 0),
        (b"18446744073709551615", 10),
        (b"18446744073709551616", 10),
        (b"-18446744073709551616", 10),
        (b"zZ", 36),
        (b"101012", 2),
        (b"\t\n\x0b\x0c\r 7", 8),
        (b"0", 0),
        (b"00000000000000000000000000000001", 0),
        (b"ffffffffffffffff", 16),
        (b"1ffffffffffffffff", 16),
    ];
    let mut d = Driver::new();
    let inputs = cases.clone();
    let results = d.solo(move |g| {
        inputs
            .iter()
            .map(|&(s, base)| {
                g.put(A, &cstr(s));
                g.put(ERRNO, &0x5555u32.to_le_bytes());
                g.put(B, &0u64.to_le_bytes());
                let value = g.call(Service::StrToUnsignedLong, &[A, B, base as u64]);
                (value, g.word(B), g.word32(ERRNO))
            })
            .collect::<Vec<_>>()
    });
    for ((s, base), (value, end, errno)) in cases.into_iter().zip(results) {
        let (mut want, used, overflow) = strtoul_oracle(s, base as u32);
        // "0x" without a hex digit: the subject is the "0".
        let used = if used == 0 && s.trim_ascii_start().starts_with(b"0") {
            want = 0;
            s.len() - s.trim_ascii_start().len() + 1
        } else {
            used
        };
        assert_eq!(value, Ok(want as i64), "{s:?}");
        assert_eq!(end, A + used as u64, "{s:?}");
        assert_eq!(errno, if overflow { ERANGE } else { 0x5555 }, "{s:?}");
    }
    // A null end pointer is allowed.
    let mut d = Driver::new();
    let result = d.solo(|g| {
        g.put(A, &cstr(b"99"));
        g.call(Service::StrToUnsignedLong, &[A, 0, 10])
    });
    assert_eq!(result, Ok(99));
}

#[test]
fn unsigned_parse_refuses_unsupported_bases_and_faults() {
    for base in [1i64, 37, -1, 100] {
        let error = stops(Service::StrToUnsignedLong, vec![A, B, base as u64], |g| {
            g.put(A, &cstr(b"12"))
        });
        assert_eq!(error, Error::UnsupportedProfile, "{base}");
    }
    // An unwritable end pointer faults before errno or the end is written.
    let (error, d) = stops_in(
        Driver::new(),
        Service::StrToUnsignedLong,
        vec![A, ROM, 10],
        |g| {
            g.put(A, &cstr(b"99999999999999999999999"));
            g.put(ERRNO, &0x5555u32.to_le_bytes());
        },
    );
    assert!(matches!(error, Error::Memory(_)), "{error:?}");
    assert_eq!(d.peek(ERRNO, 4), 0x5555u32.to_le_bytes());
}

#[test]
fn pure_virtual_call_ends_the_session() {
    let error = stops(Service::PureVirtualCall, vec![], |_| {});
    assert_eq!(error, Error::PureVirtualCall);
    assert_eq!(error.code(), "pure-virtual-call");
}

// -------------------------------------------------------------------- random

#[test]
fn random_bytes_fill_from_the_installed_source_only() {
    let mut d = Driver::new();
    let calls = d.entropy(false);
    let (results, bytes, after) = d.solo(|g| {
        g.fill(A, 80);
        let r = vec![
            g.call(Service::RandomBytes, &[A, 0]),
            g.call(Service::RandomBytes, &[A, random::MAX_SIZE]),
        ];
        let bytes = g.bytes(A, 64);
        let after = g.bytes(A + 64, 1)[0];
        (r, bytes, after)
    });
    assert_eq!(results, [Ok(0), Ok(0)]);
    assert_eq!(bytes, (1..=64).collect::<Vec<u8>>());
    assert_eq!(after, FILL);
    // An empty request does not draw from the source.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        d.dispatcher.install_entropy(Box::new(Counter {
            next: 0,
            fails: false,
            calls: Arc::new(AtomicUsize::new(0)),
        })),
        Err(DispatchError::Duplicate(0))
    );
}

#[test]
fn random_bytes_stop_without_a_source_or_on_unverified_paths() {
    // No source installed.
    assert_eq!(
        stops(Service::RandomBytes, vec![A, 8], |_| {}),
        Error::UnsupportedProfile
    );
    for args in [vec![0, 8], vec![A, random::MAX_SIZE + 1], vec![0, 0]] {
        let mut d = Driver::new();
        d.entropy(false);
        let (error, result) = d.aborts(move |g| g.call(Service::RandomBytes, &args));
        assert_eq!(error, Error::UnsupportedProfile);
        assert_eq!(result, Err(Error::Closed));
    }
    // A failing source is a host failure; an unwritable buffer a fault.
    for (fails, buffer) in [(true, A), (false, ROM)] {
        let mut d = Driver::new();
        d.entropy(fails);
        let (error, _) = d.aborts(move |g| g.call(Service::RandomBytes, &[buffer, 8]));
        if fails {
            assert_eq!(error, Error::Host);
        } else {
            assert!(matches!(error, Error::Memory(_)), "{error:?}");
        }
    }
}

// --------------------------------------------------------------------- clock

/// Days since 1970-01-01 of a proleptic Gregorian date, by the era formula
/// (a different method from the provider's year search), for the oracle.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
fn oracle_tick(date: Date) -> u64 {
    let days = days_from_civil(
        i64::from(date.year),
        i64::from(date.month),
        i64::from(date.day),
    );
    let seconds = days * 86_400
        + i64::from(date.hour) * 3600
        + i64::from(date.minute) * 60
        + i64::from(date.second);
    (seconds * 1_000_000 + i64::from(date.microsecond) + rtc::UNIX_EPOCH_TICK as i64) as u64
}

#[test]
fn calendar_conversion_matches_an_independent_formula() {
    let mut seed = 0xda7e;
    let mut ticks = vec![0, rtc::UNIX_EPOCH_TICK, rtc::MAX_TICK];
    for _ in 0..20_000 {
        ticks.push((lcg(&mut seed) << 31 | lcg(&mut seed)) % (rtc::MAX_TICK + 1));
    }
    for tick in ticks {
        let date = Date::of_tick(tick);
        assert_eq!(date.invalid(), None, "{tick}");
        assert_eq!(date.tick(), tick);
        assert_eq!(oracle_tick(date), tick, "{date:?}");
    }
    assert_eq!(
        Date::of_tick(rtc::MAX_TICK),
        Date {
            year: 9999,
            month: 12,
            day: 31,
            hour: 23,
            minute: 59,
            second: 59,
            microsecond: 999_999
        }
    );
}

fn date(year: u16, month: u16, day: u16, hour: u16, minute: u16, second: u16, us: u32) -> Date {
    Date {
        year,
        month,
        day,
        hour,
        minute,
        second,
        microsecond: us,
    }
}

#[test]
fn current_tick_and_clock_read_the_explicit_wall_clock() {
    let mut d = Driver::new();
    let (results, tick, plus, minus) = d.solo(|g| {
        let r = vec![
            g.call(Service::RtcCurrentTick, &[A]),
            g.call(Service::RtcCurrentClock, &[B, 60]),
            g.call(Service::RtcCurrentClock, &[C, (-90i64) as u64]),
        ];
        (r, g.word(A), g.bytes(B, 16), g.bytes(C, 16))
    });
    assert_eq!(results, [Ok(0), Ok(0), Ok(0)]);
    assert_eq!(tick, WALL_NS / 1000 + rtc::UNIX_EPOCH_TICK);
    assert_eq!(plus, date(2001, 9, 9, 2, 46, 40, 123_456).encode());
    assert_eq!(minus, date(2001, 9, 9, 0, 16, 40, 123_456).encode());
}

#[test]
fn clock_queries_stop_on_unverified_paths() {
    for (service, args) in [
        (Service::RtcCurrentTick, vec![0]),
        (Service::RtcCurrentClock, vec![0, 0]),
        // An offset that leaves the representable dates.
        (
            Service::RtcCurrentClock,
            vec![A, (-1_100_000_000i64) as u64],
        ),
        (Service::RtcUnixToDate, vec![0, 0]),
        (Service::RtcUnixToDate, vec![A, (-1i64) as u64]),
        (Service::RtcUnixToDate, vec![A, 1 << 32]),
    ] {
        assert_eq!(
            stops(service, args, |_| {}),
            Error::UnsupportedProfile,
            "{service:?}"
        );
    }
    // A wall clock that was never set.
    let mut d = Driver::with_wall(None);
    let (error, _) = d.aborts(|g| g.call(Service::RtcCurrentTick, &[A]));
    assert_eq!(error, Error::UnsupportedProfile);
    // A date before 1970 has conflicting answers.
    let error = stops(Service::RtcDateToUnix, vec![A, B], |g| {
        g.put(A, &date(1969, 12, 31, 23, 59, 59, 0).encode())
    });
    assert_eq!(error, Error::UnsupportedProfile);
}

#[test]
fn date_to_unix_validates_fields_in_order_and_converts() {
    let cases = vec![
        (date(1970, 1, 1, 0, 0, 0, 0), 0, Some(0u64)),
        (date(2000, 2, 29, 12, 0, 0, 999_999), 0, Some(951_825_600)),
        (date(2038, 1, 19, 3, 14, 8, 0), 0, Some(1 << 31)),
        (date(9999, 12, 31, 23, 59, 59, 0), 0, Some(253_402_300_799)),
        (
            date(0, 13, 0, 24, 60, 60, 1_000_000),
            rtc::INVALID_YEAR,
            None,
        ),
        (date(10_000, 1, 1, 0, 0, 0, 0), rtc::INVALID_YEAR, None),
        (date(2000, 0, 1, 0, 0, 0, 0), rtc::INVALID_MONTH, None),
        (date(2000, 13, 0, 24, 0, 0, 0), rtc::INVALID_MONTH, None),
        (date(1900, 2, 29, 0, 0, 0, 0), rtc::INVALID_DAY, None),
        (date(2001, 4, 31, 0, 0, 0, 0), rtc::INVALID_DAY, None),
        (date(2001, 4, 0, 0, 0, 0, 0), rtc::INVALID_DAY, None),
        (date(2001, 4, 30, 24, 60, 0, 0), rtc::INVALID_HOUR, None),
        (date(2001, 4, 30, 23, 60, 60, 0), rtc::INVALID_MINUTE, None),
        (date(2001, 4, 30, 23, 59, 60, 0), rtc::INVALID_SECOND, None),
        (
            date(2001, 4, 30, 23, 59, 59, 1_000_000),
            rtc::INVALID_MICROSECOND,
            None,
        ),
    ];
    let mut d = Driver::new();
    let inputs = cases.clone();
    let results = d.solo(move |g| {
        let mut out: Vec<_> = inputs
            .iter()
            .map(|(date, _, _)| {
                g.put(A, &date.encode());
                g.put(B, &[FILL; 8]);
                (g.call(Service::RtcDateToUnix, &[A, B]), g.bytes(B, 8))
            })
            .collect();
        g.put(A, &date(2000, 1, 1, 0, 0, 0, 0).encode());
        out.push((g.call(Service::RtcDateToUnix, &[0, B]), vec![]));
        out.push((g.call(Service::RtcDateToUnix, &[A, 0]), vec![]));
        out
    });
    for ((date, err, want), (result, out)) in cases.into_iter().zip(&results) {
        assert_eq!(*result, Ok(code(err)), "{date:?}");
        match want {
            Some(seconds) => assert_eq!(out, &seconds.to_le_bytes()),
            None => assert_eq!(out, &[FILL; 8], "{date:?}"),
        }
    }
    let nulls: Vec<_> = results[results.len() - 2..].iter().map(|r| r.0).collect();
    assert_eq!(nulls, [Ok(code(rtc::INVALID_POINTER)); 2]);
}

#[test]
fn unix_to_date_inverts_date_to_unix() {
    let seconds = [0u64, 951_825_600, (1 << 31) - 1, (1 << 32) - 1];
    let mut d = Driver::new();
    let results = d.solo(move |g| {
        seconds
            .iter()
            .map(|&s| {
                let r = g.call(Service::RtcUnixToDate, &[A, s]);
                let back = g.call(Service::RtcDateToUnix, &[A, B]);
                (r, back, g.word(B), g.bytes(A, 16))
            })
            .collect::<Vec<_>>()
    });
    for (s, (r, back, word, bytes)) in seconds.into_iter().zip(results) {
        assert_eq!((r, back, word), (Ok(0), Ok(0), s));
        let tick = s * 1_000_000 + rtc::UNIX_EPOCH_TICK;
        assert_eq!(bytes, Date::of_tick(tick).encode());
    }
}

// ------------------------------------------------------------------- catalog

#[test]
fn each_support_service_binds_alone_and_by_manifest_name() {
    let one = |service: Service| {
        let entry = [(key(0), service)];
        let registry = Registry::new(&[service.provider(key(0))]).unwrap();
        Catalog::new(registry, &entry, &[], &[], &[], 1 << 20)
    };
    for service in Service::SUPPORT {
        assert!(one(service).is_ok(), "{service:?}");
        assert_eq!(Service::from_name(service.name().as_bytes()), Some(service));
    }
    // A provider declared with another signature is refused.
    let wrong = Service::MemCopy.provider(key(0));
    let registry = Registry::new(&[wrong]).unwrap();
    assert!(
        Catalog::new(
            registry,
            &[(key(0), Service::StrLength)],
            &[],
            &[],
            &[],
            1 << 20
        )
        .is_err()
    );
    let text: &'static [u8] =
        b"service StrLength support-module 0x101 support-library 0x1 suppsvc02--\n\
        service RtcCurrentTick support-module 0x101 support-library 0x1 suppsvc11--\n";
    assert!(manifest::parse(text, 1 << 20).is_ok());
    let _ = CatalogError::Limit;
}

#[test]
fn concurrent_callers_each_get_their_own_answers() {
    let mut d = Driver::new();
    let guests: Vec<_> = (0..8).map(|_| d.guest()).collect();
    let done = d.finished.load(Ordering::SeqCst) + guests.len();
    let results = Arc::new(Mutex::new(Vec::new()));
    let workers: Vec<_> = guests
        .into_iter()
        .enumerate()
        .map(|(i, guest)| {
            let results = results.clone();
            d.spawn(guest, move |g| {
                let at = A + 0x100 * i as u64;
                for round in 0..20u64 {
                    let text = format!("{}", round * 1000 + i as u64);
                    g.put(at, &cstr(text.as_bytes()));
                    let n = g.call(Service::StrLength, &[at]).unwrap();
                    let v = g.call(Service::StrToUnsignedLong, &[at, 0, 10]).unwrap();
                    results.lock().unwrap().push((
                        n as usize == text.len(),
                        v as u64 == round * 1000 + i as u64,
                    ));
                }
            })
        })
        .collect();
    d.run(done).unwrap();
    for w in workers {
        w.join().unwrap();
    }
    let results = results.lock().unwrap();
    assert_eq!(results.len(), 160);
    assert!(results.iter().all(|&(a, b)| a && b));
}
