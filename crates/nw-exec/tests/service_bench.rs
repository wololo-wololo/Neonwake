//! Startup-service benchmarks (#67 slice 8): registry and preflight scaling,
//! dispatch round trips, marshalling per argument kind, guest clock reads,
//! waits and file reads, each with heap allocation counts. Model port only.
//! Every benchmark is ignored, so CI time is unchanged. Run them one at a
//! time in release (the allocation counter is process-wide):
//!
//! `cargo test --release -p nw-exec --test service_bench -- --ignored --nocapture --test-threads=1`
//!
//! Each row prints the median and the range of RUNS runs. Keys, NIDs, files
//! and signatures are synthetic. See STARTUP_SERVICES.md, "Startup service
//! benchmarks", for the recorded numbers and what they show.
use nw_exec::coordinator::{
    AddressMode, Coordinator, ImportId, MAX_PARTICIPANTS, ModelPort, Participant, ParticipantId,
    Reply, Request, Sealed, Wakeup,
};
use nw_exec::services::waits::{self, Limits};
use nw_exec::services::{
    Arg, Bound, Dispatcher, Len, Null, Provider, ProviderKey, ReadLimits, ReadPath, Registry, Ret,
    STT_FUNC, Service, Signature, Status, Width, decode, preflight,
};
use nw_kernel::{Domain, GuestClock, Kernel, Reset};
use nw_loader::container::linkage::{Limits as LinkageLimits, LinkageReport};
use nw_loader::container::sparse::Role;
use nw_loader::container::test_fixtures::{Spec, Sym, bytes, checked};
use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use std::alloc::{GlobalAlloc, Layout, System};
use std::fs::File;
use std::hint::black_box;
use std::io::Write;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Counts heap allocations (alloc, alloc_zeroed and realloc calls) in the
/// whole process, so a benchmark that reads it must run alone.
struct Counting;
static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

// SAFETY: every call forwards to `System` with the caller's arguments, so
// `System`'s guarantees hold; the counter doesn't touch the memory.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::alloc_zeroed`'s contract.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller upholds `GlobalAlloc::dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract.
        unsafe { System.realloc(ptr, layout, size) }
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;
fn allocations() -> u64 {
    ALLOCATIONS.load(Ordering::Relaxed)
}

/// Runs per row; each row prints the median and the range.
const RUNS: usize = 7;
const LONG: Duration = Duration::from_secs(60);

fn time(ns: f64) -> String {
    if ns >= 1e6 {
        format!("{:.2} ms", ns / 1e6)
    } else if ns >= 1e3 {
        format!("{:.2} us", ns / 1e3)
    } else {
        format!("{ns:.1} ns")
    }
}
/// `median [min - max]` of nanosecond samples.
fn spread(mut ns: Vec<f64>) -> String {
    ns.sort_by(f64::total_cmp);
    format!(
        "{} [{} - {}]",
        time(ns[ns.len() / 2]),
        time(ns[0]),
        time(ns[ns.len() - 1])
    )
}
fn row(name: &str, columns: &[String]) {
    println!("| {name} | {} |", columns.join(" | "));
}
fn nanos(d: Duration) -> f64 {
    d.as_nanos() as f64
}

// ---------------------------------------------------------------------------
// Synthetic linkage: P providers and a real #62 report with I imports.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+-";
/// The importer's declared names and versions in the shared fixture.
const MODULE: &[u8] = b"module";
const LIBRARY: &[u8] = b"library";

/// `count` distinct synthetic NIDs, leaked for `'static` provider keys.
fn nids(count: usize) -> &'static [[u8; 11]] {
    let all: Vec<[u8; 11]> = (0..count)
        .map(|mut i| {
            let mut nid = *b"BenchAAAAAA";
            for slot in nid[5..].iter_mut().rev() {
                *slot = ALPHABET[i % 64];
                i /= 64;
            }
            nid
        })
        .collect();
    all.leak()
}
fn key(nid: &'static [u8]) -> ProviderKey<'static> {
    ProviderKey {
        module: MODULE,
        library: LIBRARY,
        nid,
        module_version: 0x102,
        library_version: 7,
    }
}
fn providers(nids: &'static [[u8; 11]]) -> Vec<Provider> {
    nids.iter()
        .map(|nid| Provider {
            key: key(nid),
            signature: Service::FileClose.signature(),
            status: Status::Implemented,
        })
        .collect()
}
/// Most symbols one module may declare, the null symbol included (#62).
const MODULE_SYMBOLS: usize = 65_536;
/// Importing modules whose import `j`, counted across modules in order,
/// names `nids[j % nids.len()]`. The null symbols are not imports, so
/// binding `j` is import `j`. Large sets span several modules, at most
/// 4 x 65,535 = 262,140 imports with the default limits.
fn module(imports: usize, nids: &[[u8; 11]]) -> Vec<Vec<u8>> {
    let per = MODULE_SYMBOLS - 1;
    (0..imports.div_ceil(per))
        .map(|m| {
            let mut spec = Spec::importer();
            spec.symbols = (m * per..imports.min((m + 1) * per))
                .map(|j| {
                    let mut name = nids[j % nids.len()].to_vec();
                    name.extend_from_slice(b"#B#C");
                    Sym {
                        name,
                        kind: STT_FUNC,
                        ..Sym::import()
                    }
                })
                .collect();
            bytes(&spec, if m == 0 { Role::Main } else { Role::Shared })
        })
        .collect()
}

#[test]
#[ignore = "benchmark"]
fn bench_registry_and_preflight() {
    println!("\n| Registry build | P | median [range] | allocations |");
    for p in [64, 512, 4096] {
        let list = providers(nids(p));
        let mut samples = Vec::new();
        let mut allocs = 0;
        for _ in 0..RUNS {
            let before = allocations();
            let started = Instant::now();
            let registry = Registry::new(black_box(&list)).unwrap();
            samples.push(nanos(started.elapsed()));
            allocs = allocations() - before;
            drop(black_box(registry));
        }
        row(
            "Registry::new",
            &[p.to_string(), spread(samples), allocs.to_string()],
        );
    }
    println!("\n| Preflight | P | I | total | per import | allocations |");
    // I at fixed P (expect a flat per-import cost), then P at fixed I
    // (expect per-import cost to grow with log P).
    let cases = [
        (4096, 4_095),
        (4096, 32_767),
        (4096, 262_140),
        (64, 32_767),
        (512, 32_767),
    ];
    for (p, imports) in cases {
        let nids = nids(p);
        let registry = Registry::new(&providers(nids)).unwrap();
        let buffers = module(imports, nids);
        let plan = checked(&buffers);
        let report = LinkageReport::new(&plan, LinkageLimits::default()).unwrap();
        let mut total = Vec::new();
        let mut allocs = 0;
        for _ in 0..RUNS {
            let before = allocations();
            let started = Instant::now();
            let bound = preflight(&registry, black_box(&report)).unwrap();
            total.push(nanos(started.elapsed()));
            allocs = allocations() - before;
            assert_eq!(bound.len(), imports);
        }
        let per: Vec<f64> = total.iter().map(|t| t / imports as f64).collect();
        row(
            "preflight",
            &[
                p.to_string(),
                imports.to_string(),
                spread(total),
                spread(per),
                allocs.to_string(),
            ],
        );
    }
}

// ---------------------------------------------------------------------------
// Dispatcher driver over the model port, as in the dispatcher's own tests.

const DATA: u64 = 0x10000;
const STACK: u64 = DATA + 0xf00;
const RECORD: u64 = DATA + 0x800;
const BUF: u64 = 0x100000;
const BUF_LEN: usize = 1 << 20;
/// A 64 MiB guest buffer for large reads and unstaged buffers.
const HUGE: u64 = 0x1000_0000;
const HUGE_LEN: usize = 64 << 20;
const INFINITE: u64 = u64::MAX;
const BIG_FILE: usize = 1 << 20;

fn pattern(i: usize) -> u8 {
    (i.wrapping_mul(31) ^ (i >> 9)) as u8
}

/// A generated read-only tree: a 1 MiB file and a 64 MiB file, both filled.
struct Tree(PathBuf);
static TREES: AtomicUsize = AtomicUsize::new(0);
impl Tree {
    fn new(huge: bool) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "nw-service-bench-{}-{}",
            std::process::id(),
            TREES.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bytes: Vec<u8> = (0..BIG_FILE).map(pattern).collect();
        std::fs::write(dir.join("big.bin"), &bytes).unwrap();
        if huge {
            let mut file = File::create(dir.join("huge.bin")).unwrap();
            for _ in 0..HUGE_LEN / BIG_FILE {
                file.write_all(&bytes).unwrap();
            }
        }
        Self(dir)
    }
    fn manifest(&self) -> Vec<(String, File)> {
        let mut names = vec!["big.bin"];
        if self.0.join("huge.bin").exists() {
            names.push("huge.bin");
        }
        names
            .into_iter()
            .map(|name| (name.to_owned(), File::open(self.0.join(name)).unwrap()))
            .collect()
    }
}
impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn memory(huge: bool) -> Memory {
    let size = (4 << 20) + if huge { HUGE_LEN } else { 0 };
    let memory = Memory::with_backend(size, Backend::Model);
    let mut regions = vec![(DATA, 4096), (BUF, BUF_LEN)];
    if huge {
        regions.push((HUGE, HUGE_LEN));
    }
    for (start, len) in regions {
        let backing = memory.allocate(len).unwrap();
        let range = ByteRange::new(GuestVa(start), len as u64).unwrap();
        memory
            .map(range, backing, 0, Protection::ReadWrite)
            .unwrap();
    }
    memory
}

struct Guest {
    participant: Participant<ModelPort>,
    /// Import id of each service, in `Service::ALL` order.
    imports: Arc<[ImportId]>,
}
impl Guest {
    fn call(&mut self, service: Service, args: &[u64]) -> i64 {
        let position = Service::ALL.iter().position(|&s| s == service).unwrap();
        let mut regs = [0; 6];
        regs[..args.len()].copy_from_slice(args);
        let request = Request {
            import: self.imports[position],
            args: regs,
            rsp: GuestVa(STACK),
        };
        let Reply::Return { rax, .. } = self.participant.call(request).unwrap();
        rax as i64
    }
    /// Writes a NUL-terminated path at DATA and returns its address.
    fn path(&mut self, path: &[u8]) -> u64 {
        let mut bytes = path.to_vec();
        bytes.push(0);
        self.participant.write(GuestVa(DATA), &bytes).unwrap();
        DATA
    }
}

/// One guest thread's work.
type Body<T> = Box<dyn FnOnce(&mut Guest) -> T + Send>;

struct Driver {
    coordinator: Arc<Coordinator<ModelPort>>,
    dispatcher: Dispatcher,
    imports: Arc<[ImportId]>,
    finished: Arc<AtomicUsize>,
    /// Longest sealed phase (seal to resume), epochs, and the time spent in
    /// `Dispatcher::serve` (decode and provider), since the last `reset`.
    max_sealed: Duration,
    epochs: u64,
    serving: Duration,
    served: u64,
    _kernel: Kernel,
    _tree: Tree,
}
impl Driver {
    /// A dispatcher over a real report with `imports` bindings (at least
    /// one per service); each service is called through its last import.
    fn new(imports: usize, huge: bool) -> Self {
        let services = Service::ALL.len();
        let imports = imports.max(services);
        let nids = nids(services);
        let catalog: Vec<_> = nids
            .iter()
            .zip(Service::ALL)
            .map(|(nid, s)| (key(nid), s))
            .collect();
        let list: Vec<_> = catalog.iter().map(|&(k, s)| s.provider(k)).collect();
        let registry = Registry::new(&list).unwrap();
        let buffers = module(imports, nids);
        let plan = checked(&buffers);
        let report = LinkageReport::new(&plan, LinkageLimits::default()).unwrap();
        let bindings: Box<[Bound]> = preflight(&registry, &report).unwrap();
        let tree = Tree::new(huge);
        let kernel = Kernel::new(false);
        let files = kernel.services();
        files.mount_files("app", tree.manifest()).unwrap();
        let clock = GuestClock::new(files.clone(), NonZeroU64::new(1_000_000_000).unwrap());
        let coordinator = Arc::new(
            Coordinator::start(ModelPort::new(memory(huge)), AddressMode::CheckedTranslated)
                .unwrap(),
        );
        let dispatcher = Dispatcher::new(
            &registry,
            &bindings,
            &catalog,
            files,
            clock,
            Limits::DEFAULT,
            ReadPath {
                limits: ReadLimits::DEFAULT,
                notifier: coordinator.notifier(),
            },
        )
        .unwrap();
        // The last import of each service, so lookups reach the table's end.
        let imports: Arc<[ImportId]> = (0..services)
            .map(|s| {
                let last = (imports - 1 - s) / services * services + s;
                let id = ImportId(last as u32);
                assert_eq!(dispatcher.service(id), Some(Service::ALL[s]));
                id
            })
            .collect();
        Self {
            coordinator,
            dispatcher,
            imports,
            finished: Arc::new(AtomicUsize::new(0)),
            max_sealed: Duration::ZERO,
            epochs: 0,
            serving: Duration::ZERO,
            served: 0,
            _kernel: kernel,
            _tree: tree,
        }
    }
    fn reset(&mut self) {
        self.max_sealed = Duration::ZERO;
        self.epochs = 0;
        self.serving = Duration::ZERO;
        self.served = 0;
    }
    /// Admits and attaches `count` guests before any of them calls.
    fn guests(&mut self, count: usize) -> Vec<Guest> {
        (0..count)
            .map(|_| {
                let participant = self.coordinator.enter().unwrap();
                self.dispatcher.attach(participant.id()).unwrap();
                Guest {
                    participant,
                    imports: self.imports.clone(),
                }
            })
            .collect()
    }
    fn spawn<T: Send + 'static>(
        &self,
        mut guest: Guest,
        body: impl FnOnce(&mut Guest) -> T + Send + 'static,
    ) -> (ParticipantId, JoinHandle<T>) {
        let finished = self.finished.clone();
        let id = guest.participant.id();
        let worker = thread::spawn(move || {
            let result = body(&mut guest);
            guest.participant.exit();
            finished.fetch_add(1, Ordering::SeqCst);
            result
        });
        (id, worker)
    }
    /// One sealed epoch: expire, serve, complete earlier waits, resume.
    fn epoch(&mut self) {
        let quiesced = self.coordinator.quiesce(LONG).unwrap();
        let mut sealed: Sealed = self.coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
        let started = Instant::now();
        self.epochs += 1;
        let now = waits::now(self.dispatcher.clock()).unwrap();
        self.dispatcher.waits().expire(now);
        // A fixed array, so the driver itself does not allocate per epoch.
        let mut pending = [None; MAX_PARTICIPANTS];
        let mut count = 0;
        for request in sealed.requests() {
            pending[count] = Some(request);
            count += 1;
        }
        for &(id, request) in pending[..count].iter().flatten() {
            let serving = Instant::now();
            self.dispatcher
                .serve(&self.coordinator, &mut sealed, id, request)
                .unwrap();
            self.serving += serving.elapsed();
            self.served += 1;
        }
        self.dispatcher
            .complete_ready(&self.coordinator, &mut sealed)
            .map_err(|e| e.1)
            .unwrap();
        self.max_sealed = self.max_sealed.max(started.elapsed());
        self.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    }
    /// Runs epochs while `busy` holds, under a time limit.
    fn run_while(&mut self, mut busy: impl FnMut(&mut Self) -> bool) {
        let limit = Instant::now() + LONG;
        while busy(self) {
            assert!(Instant::now() < limit, "driver timed out");
            if self.dispatcher.has_ready() {
                self.epoch();
                continue;
            }
            // A landed read slice notifies, so this is never a timer poll.
            if self
                .coordinator
                .wait_for_request(Duration::from_millis(50))
                .unwrap()
                == Wakeup::Request
            {
                self.epoch();
            }
        }
    }
    /// Runs `bodies` as concurrent guests to completion; detaches them.
    fn run<T: Send + 'static>(&mut self, bodies: Vec<Body<T>>) -> Vec<T> {
        let guests = self.guests(bodies.len());
        let done = self.finished.load(Ordering::SeqCst) + bodies.len();
        let workers: Vec<_> = guests
            .into_iter()
            .zip(bodies)
            .map(|(guest, body)| self.spawn(guest, body))
            .collect();
        self.run_while(|d| d.finished.load(Ordering::SeqCst) < done);
        workers
            .into_iter()
            .map(|(id, worker)| {
                let result = worker.join().unwrap();
                self.dispatcher.detach(id, 0, false).unwrap();
                result
            })
            .collect()
    }
    fn solo<T: Send + 'static>(
        &mut self,
        body: impl FnOnce(&mut Guest) -> T + Send + 'static,
    ) -> T {
        self.run(vec![Box::new(body)]).pop().unwrap()
    }
}

/// The guest's view of one batch of calls: wall time and the allocations
/// made in the whole process meanwhile.
struct Batch {
    elapsed: Duration,
    allocations: u64,
}
fn batch(calls: impl FnOnce()) -> Batch {
    let before = allocations();
    let started = Instant::now();
    calls();
    Batch {
        elapsed: started.elapsed(),
        allocations: allocations() - before,
    }
}

#[test]
#[ignore = "benchmark"]
fn bench_dispatch_round_trip() {
    const CALLS: u64 = 2000;
    println!(
        "\n| Ordinary import (FileClose of a bad fd) | I | round trip | in serve | trap overhead | allocations/call |"
    );
    for imports in [16, 4_095, 262_140] {
        let mut d = Driver::new(imports, false);
        let (mut trip, mut serve, mut overhead) = (Vec::new(), Vec::new(), Vec::new());
        let mut allocs = 0.0;
        for _ in 0..RUNS {
            d.reset();
            let batch = d.solo(|g| {
                // One warm-up call, then the measured batch.
                assert_eq!(g.call(Service::FileClose, &[99]), -9);
                batch(|| {
                    for _ in 0..CALLS {
                        assert_eq!(g.call(Service::FileClose, &[99]), -9);
                    }
                })
            });
            assert_eq!(d.served, CALLS + 1);
            let per = nanos(batch.elapsed) / CALLS as f64;
            let served = nanos(d.serving) / d.served as f64;
            trip.push(per);
            serve.push(served);
            overhead.push(per - served);
            allocs = batch.allocations as f64 / CALLS as f64;
        }
        row(
            "FileClose(99) -> EBADF",
            &[
                imports.to_string(),
                spread(trip),
                spread(serve),
                spread(overhead),
                format!("{allocs:.2}"),
            ],
        );
    }
}

// ---------------------------------------------------------------------------
// Marshalling: `decode` alone, repeated inside one sealed service call.

const RET: Ret = Ret::Int {
    width: Width::W32,
    signed: true,
};
const U64: Arg = Arg::Int {
    width: Width::W64,
    signed: false,
};
const fn input(len: u32) -> Arg {
    Arg::In {
        len: Len::Fixed(len),
        null: Null::Rejected,
    }
}
const fn output(len: u32) -> Arg {
    Arg::Out {
        len: Len::Fixed(len),
        null: Null::Rejected,
    }
}
const fn buffer(len: u32) -> Arg {
    Arg::Buffer {
        len: Len::Fixed(len),
        null: Null::Rejected,
        write: true,
    }
}
const STRING: Arg = Arg::Str {
    max: 4096,
    null: Null::Rejected,
};

#[test]
#[ignore = "benchmark"]
fn bench_marshalling() {
    const DECODES: u32 = 10_000;
    let memory = memory(true);
    // A string of each length at BUF (NUL-terminated), stack slots at STACK.
    let strings = [15usize, 255, 4095];
    for (k, len) in strings.iter().enumerate() {
        let mut bytes = vec![b's'; *len];
        bytes.push(0);
        memory
            .write_exact(GuestVa(BUF + (k as u64) * 8192), &bytes)
            .unwrap();
    }
    let cases: Vec<(String, &'static [Arg], [u64; 6])> = vec![
        ("no arguments".into(), &[], [0; 6]),
        ("1 scalar".into(), &[U64], [7, 0, 0, 0, 0, 0]),
        ("6 scalars".into(), &[U64; 6], [1, 2, 3, 4, 5, 6]),
        (
            "16 scalars (10 on the stack)".into(),
            &[U64; 16],
            [1, 2, 3, 4, 5, 6],
        ),
        (
            "In 64 B".into(),
            vec![input(64)].leak(),
            [BUF, 0, 0, 0, 0, 0],
        ),
        (
            "In 4 KiB".into(),
            vec![input(4096)].leak(),
            [BUF, 0, 0, 0, 0, 0],
        ),
        (
            "In 64 KiB".into(),
            vec![input(64 << 10)].leak(),
            [BUF, 0, 0, 0, 0, 0],
        ),
        (
            "Out 16 B".into(),
            vec![output(16)].leak(),
            [BUF, 0, 0, 0, 0, 0],
        ),
        (
            "Out 64 KiB".into(),
            vec![output(64 << 10)].leak(),
            [BUF, 0, 0, 0, 0, 0],
        ),
        (
            "Buffer 4 KiB".into(),
            vec![buffer(4096)].leak(),
            [HUGE, 0, 0, 0, 0, 0],
        ),
        (
            "Buffer 1 MiB".into(),
            vec![buffer(1 << 20)].leak(),
            [HUGE, 0, 0, 0, 0, 0],
        ),
        (
            "Buffer 64 MiB".into(),
            vec![buffer(64 << 20)].leak(),
            [HUGE, 0, 0, 0, 0, 0],
        ),
        ("String 15 B".into(), &[STRING], [BUF, 0, 0, 0, 0, 0]),
        (
            "String 255 B".into(),
            &[STRING],
            [BUF + 8192, 0, 0, 0, 0, 0],
        ),
        (
            "String 4,095 B".into(),
            &[STRING],
            [BUF + 16384, 0, 0, 0, 0, 0],
        ),
    ];
    let coordinator = Coordinator::start(
        ModelPort::new(memory.clone()),
        AddressMode::CheckedTranslated,
    )
    .unwrap();
    println!("\n| decode | per decode | allocations/decode |");
    for (name, args, regs) in cases {
        let signature = Signature { args, ret: RET };
        let mut samples = Vec::new();
        let mut allocs = 0.0;
        for _ in 0..RUNS {
            let mut guest = coordinator.enter().unwrap();
            let request = Request {
                import: ImportId(0),
                args: regs,
                rsp: GuestVa(STACK),
            };
            let worker = thread::spawn(move || {
                let reply = guest.call(request);
                guest.exit();
                reply
            });
            assert!(coordinator.wait_for_request(LONG).unwrap().is_request());
            let mut sealed = coordinator
                .seal(coordinator.quiesce(LONG).unwrap())
                .map_err(|e| e.1)
                .unwrap();
            let (id, call) = sealed.requests().next().unwrap();
            let (elapsed, count) = coordinator
                .service(&mut sealed, |access| {
                    // Warm the staging path once, then measure.
                    decode(access, &signature, &call)?.unwrap();
                    let before = allocations();
                    let started = Instant::now();
                    for _ in 0..DECODES {
                        let args = decode(access, black_box(&signature), black_box(&call))?;
                        black_box(args.unwrap());
                    }
                    Ok((started.elapsed(), allocations() - before))
                })
                .unwrap();
            coordinator.respond(&mut sealed, id, RET.reply(0)).unwrap();
            coordinator.resume(sealed).map_err(|e| e.1).unwrap();
            worker.join().unwrap().unwrap();
            samples.push(nanos(elapsed) / f64::from(DECODES));
            allocs = count as f64 / f64::from(DECODES);
        }
        row(&name, &[spread(samples), format!("{allocs:.2}")]);
    }
}

// ---------------------------------------------------------------------------

#[test]
#[ignore = "benchmark"]
fn bench_clock() {
    const READS: u32 = 200_000;
    let kernel = Kernel::new(false);
    let mut clock = GuestClock::new(kernel.services(), NonZeroU64::new(1_000_000_000).unwrap());
    clock.mark_process_start().unwrap();
    clock.set_wall(1_700_000_000_000_000_000).unwrap();
    println!("\n| GuestClock::read | per read | allocations/read |");
    for (name, domain) in [
        ("Monotonic", Domain::Monotonic),
        ("ProcessElapsed", Domain::ProcessElapsed),
        ("Wall", Domain::Wall),
        ("Tsc", Domain::Tsc),
    ] {
        let mut samples = Vec::new();
        let mut allocs = 0.0;
        for _ in 0..RUNS {
            let batch = batch(|| {
                for _ in 0..READS {
                    black_box(clock.read(black_box(domain)).unwrap());
                }
            });
            samples.push(nanos(batch.elapsed) / f64::from(READS));
            allocs = batch.allocations as f64 / f64::from(READS);
        }
        row(name, &[spread(samples), format!("{allocs:.2}")]);
    }
    // The host baseline the kernel clock wraps.
    let mut samples = Vec::new();
    for _ in 0..RUNS {
        let started = Instant::now();
        for _ in 0..READS {
            black_box(Instant::now());
        }
        samples.push(nanos(started.elapsed()) / f64::from(READS));
    }
    row(
        "host Instant::now (baseline)",
        &[spread(samples), "-".into()],
    );
}

// ---------------------------------------------------------------------------

#[test]
#[ignore = "benchmark"]
fn bench_waits() {
    let mut d = Driver::new(0, false);
    println!(
        "\n| Event signal -> wake | waiters | Waits::signal | median waiter woken | last waiter woken | allocations/wake |"
    );
    for count in [1usize, 8, 64] {
        let (mut signal, mut median, mut last) = (Vec::new(), Vec::new(), Vec::new());
        let mut allocs = 0.0;
        for _ in 0..RUNS {
            let event = d
                .dispatcher
                .waits()
                .event(Reset::Manual, false)
                .unwrap()
                .raw();
            let guests = d.guests(count);
            let done = d.finished.load(Ordering::SeqCst) + count;
            let workers: Vec<_> = guests
                .into_iter()
                .map(|guest| {
                    d.spawn(guest, move |g| {
                        assert_eq!(g.call(Service::EventWait, &[event, INFINITE]), 0);
                        Instant::now()
                    })
                })
                .collect();
            d.run_while(|d| d.dispatcher.waits().waiting() < count);
            // The signal the EventSignal service runs, issued by the driver
            // between epochs so that 64 waiters fit the 64-participant cap.
            let before = allocations();
            let started = Instant::now();
            let handle = waits::Handle::from_raw(event).unwrap();
            assert_eq!(d.dispatcher.waits().signal(handle).unwrap(), count);
            signal.push(nanos(started.elapsed()));
            d.run_while(|d| d.finished.load(Ordering::SeqCst) < done);
            allocs = (allocations() - before) as f64 / count as f64;
            let mut woken: Vec<f64> = workers
                .into_iter()
                .map(|(id, worker)| {
                    let at = worker.join().unwrap();
                    d.dispatcher.detach(id, 0, false).unwrap();
                    nanos(at - started)
                })
                .collect();
            woken.sort_by(f64::total_cmp);
            median.push(woken[woken.len() / 2]);
            last.push(woken[woken.len() - 1]);
            d.dispatcher.waits().close(handle).unwrap();
        }
        row(
            "manual-reset event",
            &[
                count.to_string(),
                spread(signal),
                spread(median),
                spread(last),
                format!("{allocs:.2}"),
            ],
        );
    }
    const PAIRS: usize = 50;
    println!(
        "\n| Mutex lock + unlock | contenders | per pair | epochs per pair | allocations/pair |"
    );
    for count in [1usize, 8, 64] {
        let (mut pair, mut epochs) = (Vec::new(), Vec::new());
        let mut allocs = 0.0;
        for _ in 0..RUNS {
            let mutex = d.dispatcher.waits().mutex().unwrap().raw();
            d.reset();
            let before = allocations();
            let spans: Vec<(Instant, Instant)> = d.run(
                (0..count)
                    .map(|_| {
                        Box::new(move |g: &mut Guest| {
                            let started = Instant::now();
                            for _ in 0..PAIRS {
                                assert_eq!(g.call(Service::MutexLock, &[mutex, INFINITE]), 0);
                                assert_eq!(g.call(Service::MutexUnlock, &[mutex]), 0);
                            }
                            (started, Instant::now())
                        }) as Body<_>
                    })
                    .collect(),
            );
            let calls = (count * PAIRS) as f64;
            allocs = (allocations() - before) as f64 / calls;
            let first = spans.iter().map(|s| s.0).min().unwrap();
            let end = spans.iter().map(|s| s.1).max().unwrap();
            pair.push(nanos(end - first) / calls);
            epochs.push(d.epochs as f64 / calls);
            let handle = waits::Handle::from_raw(mutex).unwrap();
            d.dispatcher.waits().close(handle).unwrap();
        }
        epochs.sort_by(f64::total_cmp);
        row(
            "mutex",
            &[
                count.to_string(),
                spread(pair),
                format!("{:.2}", epochs[epochs.len() / 2]),
                format!("{allocs:.2}"),
            ],
        );
    }
}

// ---------------------------------------------------------------------------

#[test]
#[ignore = "benchmark"]
fn bench_files() {
    const CALLS: u32 = 500;
    let mut d = Driver::new(0, true);
    println!("\n| File metadata | per call | allocations/call |");
    let mut rows: [(&str, Vec<f64>, f64); 4] = [
        ("FileOpen", Vec::new(), 0.0),
        ("FileStat", Vec::new(), 0.0),
        ("PathStat", Vec::new(), 0.0),
        ("FileClose", Vec::new(), 0.0),
    ];
    for _ in 0..RUNS {
        let results = d.solo(|g| {
            let path = g.path(b"/app/big.bin");
            let mut spent = [Duration::ZERO; 4];
            let mut counts = [0u64; 4];
            let mut step = |i: usize, call: &mut dyn FnMut() -> i64| {
                let before = allocations();
                let started = Instant::now();
                let value = call();
                spent[i] += started.elapsed();
                counts[i] += allocations() - before;
                value
            };
            for _ in 0..CALLS {
                let fd = step(0, &mut || g.call(Service::FileOpen, &[path, 0])) as u64;
                assert!(fd >= 3);
                assert_eq!(step(1, &mut || g.call(Service::FileStat, &[fd, RECORD])), 0);
                assert_eq!(
                    step(2, &mut || g.call(Service::PathStat, &[path, RECORD])),
                    0
                );
                assert_eq!(step(3, &mut || g.call(Service::FileClose, &[fd])), 0);
            }
            (spent, counts)
        });
        for (i, (_, samples, allocs)) in rows.iter_mut().enumerate() {
            samples.push(nanos(results.0[i]) / f64::from(CALLS));
            *allocs = results.1[i] as f64 / f64::from(CALLS);
        }
    }
    for (name, samples, allocs) in rows {
        row(name, &[spread(samples), format!("{allocs:.2}")]);
    }

    const PREADS: u32 = 200;
    println!("\n| Synchronous pread | per call | longest sealed phase | allocations/call |");
    for size in [4096u64, 64 << 10] {
        let (mut per, mut sealed) = (Vec::new(), Vec::new());
        let mut allocs = 0.0;
        for _ in 0..RUNS {
            d.reset();
            let batch = d.solo(move |g| {
                let path = g.path(b"/app/big.bin");
                let fd = g.call(Service::FileOpen, &[path, 0]) as u64;
                assert_eq!(g.call(Service::FilePread, &[fd, BUF, size, 0]), size as i64);
                let batch = batch(|| {
                    for k in 0..u64::from(PREADS) {
                        let at = k * 4096 % (BIG_FILE as u64 - size);
                        let n = g.call(Service::FilePread, &[fd, BUF, size, at]);
                        assert_eq!(n, size as i64);
                    }
                });
                let mut got = [0; 8];
                g.participant.read(GuestVa(BUF), &mut got).unwrap();
                let at = (u64::from(PREADS) - 1) * 4096 % (BIG_FILE as u64 - size);
                let want: Vec<u8> = (at as usize..at as usize + 8).map(pattern).collect();
                assert_eq!(&got[..], &want[..]);
                assert_eq!(g.call(Service::FileClose, &[fd]), 0);
                batch
            });
            per.push(nanos(batch.elapsed) / f64::from(PREADS));
            sealed.push(nanos(d.max_sealed));
            allocs = batch.allocations as f64 / f64::from(PREADS);
        }
        row(
            &format!("{} KiB", size >> 10),
            &[spread(per), spread(sealed), format!("{allocs:.2}")],
        );
    }

    println!("\n| Sliced pread | total | longest sealed phase | epochs | allocations/read |");
    for size in [4u64 << 20, 64 << 20] {
        let (mut total, mut sealed, mut epochs) = (Vec::new(), Vec::new(), Vec::new());
        let mut allocs = 0;
        for _ in 0..RUNS {
            d.reset();
            let batch = d.solo(move |g| {
                let path = g.path(b"/app/huge.bin");
                let fd = g.call(Service::FileOpen, &[path, 0]) as u64;
                let batch = batch(|| {
                    assert_eq!(
                        g.call(Service::FilePread, &[fd, HUGE, size, 0]),
                        size as i64
                    );
                });
                // The last bytes landed, at the right file offset.
                let end = size as usize;
                let mut got = [0; 8];
                g.participant
                    .read(GuestVa(HUGE + size - 8), &mut got)
                    .unwrap();
                let want: Vec<u8> = (end - 8..end).map(|i| pattern(i % BIG_FILE)).collect();
                assert_eq!(&got[..], &want[..]);
                assert_eq!(g.call(Service::FileClose, &[fd]), 0);
                batch
            });
            total.push(nanos(batch.elapsed));
            sealed.push(nanos(d.max_sealed));
            epochs.push(d.epochs as f64);
            allocs = batch.allocations;
        }
        epochs.sort_by(f64::total_cmp);
        row(
            &format!("{} MiB", size >> 20),
            &[
                spread(total),
                spread(sealed),
                format!("{}-{}", epochs[0], epochs[epochs.len() - 1]),
                allocs.to_string(),
            ],
        );
    }
}
