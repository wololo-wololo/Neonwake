//! Startup-service benchmarks (#67 slice 8): registry and preflight scaling,
//! dispatch round trips, marshalling per argument kind, guest clock reads,
//! waits and file reads. Each row reports p50/p95/p99 latency, process CPU
//! time per operation, context switches where the OS reports them cheaply,
//! and heap allocations. Model port only. Every benchmark is ignored, so no
//! benchmark runs in CI (the binary is still built). Run them one at a time
//! in release (the counters are process-wide):
//!
//! `cargo test --release -p nw-exec --test service_bench -- --ignored --nocapture --test-threads=1`
//!
//! Keys, NIDs, files and signatures are synthetic. See STARTUP_SERVICES.md,
//! "Startup service benchmarks", for the recorded numbers and what they show.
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
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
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

/// Process CPU time (user and kernel, every thread) and context switches.
/// No dependency: two OS calls each, declared here.
mod host {
    /// Windows: `GetProcessTimes` advances in 15.625 ms ticks, far coarser
    /// than one benchmark batch, so CPU time comes from
    /// `QueryProcessCycleTime` (user and kernel cycles of every thread),
    /// converted once with cycles per nanosecond calibrated against
    /// `QueryThreadCycleTime` over a busy wait. Context switches are not
    /// available cheaply (only through a whole-system
    /// `NtQuerySystemInformation` snapshot), so they are not reported.
    #[cfg(windows)]
    mod os {
        use std::sync::OnceLock;
        use std::time::{Duration, Instant};

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetCurrentThread() -> isize;
            fn QueryProcessCycleTime(process: isize, cycles: *mut u64) -> i32;
            fn QueryThreadCycleTime(thread: isize, cycles: *mut u64) -> i32;
        }
        fn process_cycles() -> u64 {
            let mut cycles = 0;
            // SAFETY: the pseudo-handle is always valid for this process and
            // `cycles` is a live, writable u64.
            let ok = unsafe { QueryProcessCycleTime(GetCurrentProcess(), &mut cycles) };
            assert_ne!(ok, 0, "QueryProcessCycleTime failed");
            cycles
        }
        fn thread_cycles() -> u64 {
            let mut cycles = 0;
            // SAFETY: the pseudo-handle is always valid for this thread and
            // `cycles` is a live, writable u64.
            let ok = unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut cycles) };
            assert_ne!(ok, 0, "QueryThreadCycleTime failed");
            cycles
        }
        /// Cycles per nanosecond. Thread and process cycle times count the
        /// invariant TSC, so this is its fixed rate (3.798 on the machine the
        /// doc records, the 3.8 GHz base clock), not the momentary core
        /// clock. A busy wait's cycles over its wall time can only fall
        /// short of the rate, when the thread is preempted and the wall time
        /// runs on without it, never exceed it, so the highest of five
        /// 10 ms waits is the best estimate.
        pub fn rate() -> f64 {
            static RATE: OnceLock<f64> = OnceLock::new();
            *RATE.get_or_init(|| {
                (0..5)
                    .map(|_| {
                        let cycles = thread_cycles();
                        let started = Instant::now();
                        while started.elapsed() < Duration::from_millis(10) {}
                        let ns = started.elapsed().as_nanos() as f64;
                        (thread_cycles() - cycles) as f64 / ns
                    })
                    .fold(0.0, f64::max)
            })
        }
        pub fn cpu_ns() -> Option<f64> {
            // Calibrate (once) before reading, so the first probe does not
            // count the calibration's busy wait.
            let rate = rate();
            Some(process_cycles() as f64 / rate)
        }
        pub fn switches() -> Option<f64> {
            None
        }
    }
    /// Linux: `getrusage(RUSAGE_SELF)` gives user and system time and the
    /// voluntary and involuntary context switches of every thread.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    mod os {
        #[repr(C)]
        struct Timeval {
            sec: i64,
            usec: i64,
        }
        /// `struct rusage` on 64-bit Linux: two timevals, then 14 longs
        /// from `ru_maxrss` to `ru_nivcsw`.
        #[repr(C)]
        struct Rusage {
            user: Timeval,
            system: Timeval,
            counts: [i64; 14],
        }
        const RUSAGE_SELF: i32 = 0;
        unsafe extern "C" {
            fn getrusage(who: i32, usage: *mut Rusage) -> i32;
        }
        fn usage() -> Rusage {
            let mut usage = Rusage {
                user: Timeval { sec: 0, usec: 0 },
                system: Timeval { sec: 0, usec: 0 },
                counts: [0; 14],
            };
            // SAFETY: `usage` is a live, writable `struct rusage` with the
            // 64-bit Linux layout.
            let ok = unsafe { getrusage(RUSAGE_SELF, &mut usage) };
            assert_eq!(ok, 0, "getrusage failed");
            usage
        }
        pub fn cpu_ns() -> Option<f64> {
            let u = usage();
            let us = (u.user.sec + u.system.sec) * 1_000_000 + u.user.usec + u.system.usec;
            Some(us as f64 * 1e3)
        }
        pub fn switches() -> Option<f64> {
            let u = usage();
            Some((u.counts[12] + u.counts[13]) as f64)
        }
    }
    #[cfg(not(any(windows, all(target_os = "linux", target_pointer_width = "64"))))]
    mod os {
        pub fn cpu_ns() -> Option<f64> {
            None
        }
        pub fn switches() -> Option<f64> {
            None
        }
    }
    #[cfg(windows)]
    pub use os::rate;
    pub use os::{cpu_ns, switches};
}

/// Counters at one instant, and what reading the CPU counter costs now.
#[derive(Clone, Copy)]
struct Probe {
    at: Instant,
    cpu: Option<f64>,
    switches: Option<f64>,
    allocations: u64,
    /// CPU time of one counter read, measured just before this probe with
    /// the threads that are live now (it depends on their number), and half
    /// the spread of those measurements.
    read_cpu: f64,
    read_noise: f64,
}
impl Probe {
    fn now() -> Self {
        let (read_cpu, read_noise) = Self::read_cost();
        let allocations = ALLOCATIONS.load(Ordering::Relaxed);
        let cpu = host::cpu_ns();
        let switches = host::switches();
        Self {
            at: Instant::now(),
            cpu,
            switches,
            allocations,
            read_cpu,
            read_noise,
        }
    }
    /// The median and half the range of five back-to-back counter reads.
    /// On Windows one `QueryProcessCycleTime` costs 5-15 us, depending on
    /// how many threads the process has.
    fn read_cost() -> (f64, f64) {
        let mut reads: Vec<f64> = (0..5)
            .filter_map(|_| Some(-host::cpu_ns()? + host::cpu_ns()?))
            .collect();
        if reads.is_empty() {
            return (0.0, 0.0);
        }
        reads.sort_by(f64::total_cmp);
        (reads[2], (reads[4] - reads[0]) / 2.0)
    }
    /// What the process spent since this probe. CPU time is net of one
    /// counter read (the end of the first read and the start of the
    /// second fall inside the span); `noise` carries its uncertainty.
    fn cost(self) -> Cost {
        let at = Instant::now();
        let cpu = host::cpu_ns();
        let switches = host::switches();
        let allocations = ALLOCATIONS.load(Ordering::Relaxed);
        Cost {
            wall: nanos(at - self.at),
            cpu: cpu
                .zip(self.cpu)
                .map(|(b, a)| (b - a - self.read_cpu).max(0.0)),
            noise: self.read_noise,
            switches: switches.zip(self.switches).map(|(b, a)| b - a),
            allocations: (allocations - self.allocations) as f64,
        }
    }
}
#[derive(Clone, Copy, Default)]
struct Cost {
    wall: f64,
    cpu: Option<f64>,
    /// Uncertainty of `cpu` from the probe's own counter reads.
    noise: f64,
    switches: Option<f64>,
    allocations: f64,
}

/// One printed row: latency samples (ns) and the cost of `ops` operations.
#[derive(Default)]
struct Row {
    samples: Vec<f64>,
    cost: Cost,
    ops: f64,
}
/// p95 and p99 are printed only from 100 samples up; below that they would
/// be the maximum under another name.
const HEADER: &str = "p50 | p95 | p99 | max | n | CPU/op | CPU/wall | switches/op | allocations/op";
impl Row {
    fn add(&mut self, cost: Cost, ops: u64) {
        let sum = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (Some(a), Some(b)) => Some(a + b),
            (None, b) if self.ops == 0.0 => b,
            _ => None,
        };
        self.cost = Cost {
            wall: self.cost.wall + cost.wall,
            cpu: sum(self.cost.cpu, cost.cpu),
            noise: self.cost.noise + cost.noise,
            switches: sum(self.cost.switches, cost.switches),
            allocations: self.cost.allocations + cost.allocations,
        };
        self.ops += ops as f64;
    }
    /// Nearest-rank percentile.
    fn percentile(sorted: &[f64], q: f64) -> f64 {
        let rank = (q * sorted.len() as f64).ceil() as usize;
        sorted[rank.clamp(1, sorted.len()) - 1]
    }
    fn p50(&self) -> f64 {
        let mut sorted = self.samples.clone();
        sorted.sort_by(f64::total_cmp);
        Self::percentile(&sorted, 0.5)
    }
    /// CPU per operation; marked `~` with its uncertainty when the probes'
    /// own reads could move it by more than 10%.
    fn cpu(&self) -> String {
        let Some(cpu) = self.cost.cpu.filter(|_| self.ops > 0.0) else {
            return "-".into();
        };
        let (per, noise) = (cpu / self.ops, self.cost.noise / self.ops);
        if noise > 0.1 * per {
            format!("~{} +/- {}", time(per), time(noise))
        } else {
            time(per)
        }
    }
    fn print(&self, name: &str, extra: &[String]) {
        let mut sorted = self.samples.clone();
        sorted.sort_by(f64::total_cmp);
        let per = |v: f64| format!("{:.2}", v / self.ops);
        let tail = |q| {
            if sorted.len() >= 100 {
                time(Self::percentile(&sorted, q))
            } else {
                "-".into()
            }
        };
        let mut columns = extra.to_vec();
        columns.extend([
            time(Self::percentile(&sorted, 0.5)),
            tail(0.95),
            tail(0.99),
            time(sorted[sorted.len() - 1]),
            sorted.len().to_string(),
            self.cpu(),
            self.cost
                .cpu
                .filter(|_| self.cost.wall > 0.0)
                .map_or("-".into(), |c| format!("{:.2}", c / self.cost.wall)),
            self.cost
                .switches
                .filter(|_| self.ops > 0.0)
                .map_or("-".into(), per),
            if self.ops > 0.0 {
                per(self.cost.allocations)
            } else {
                "-".into()
            },
        ]);
        println!("| {name} | {} |", columns.join(" | "));
    }
}
fn header(title: &str, extra: &str) {
    let extra = if extra.is_empty() {
        String::new()
    } else {
        format!("{extra} | ")
    };
    println!("\n| {title} | {extra}{HEADER} |");
}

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
    // Samples: one build each.
    const BUILDS: u64 = 101;
    header("Registry::new (per build)", "P");
    // Single operations are timed with `Instant` and probed once per row,
    // so the probe's own counter reads are spread over many operations.
    #[cfg(windows)]
    println!(
        "| cycles per ns (QueryThreadCycleTime calibration) | {:.3} |",
        host::rate()
    );
    let (read, noise) = Probe::read_cost();
    println!(
        "| one CPU counter read, now | {} +/- {} |",
        time(read),
        time(noise)
    );
    for p in [64, 512, 4096] {
        let list = providers(nids(p));
        let mut row = Row::default();
        let batch = batch(BUILDS as usize, |_| {
            let started = Instant::now();
            let registry = Registry::new(black_box(&list)).unwrap();
            let ns = nanos(started.elapsed());
            drop(black_box(registry));
            ns
        });
        row.samples = batch.samples;
        row.add(batch.cost, BUILDS);
        row.print("Registry::new", &[p.to_string()]);
    }
    // I at fixed P (expect a flat per-import cost), then P at fixed I
    // (expect per-import cost to grow with log P). Samples: one preflight
    // each, divided by I; the cost columns are per import.
    const PREFLIGHTS: u64 = 21;
    header(
        "preflight (per import)",
        "P | I | total p50 | allocations per preflight",
    );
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
        let mut row = Row::default();
        let batch = batch(PREFLIGHTS as usize, |_| {
            let started = Instant::now();
            let bound = preflight(&registry, black_box(&report)).unwrap();
            let ns = nanos(started.elapsed());
            assert_eq!(bound.len(), imports);
            ns / imports as f64
        });
        row.samples = batch.samples;
        row.add(batch.cost, PREFLIGHTS * imports as u64);
        let total = row.p50() * imports as f64;
        row.print(
            "preflight",
            &[
                p.to_string(),
                imports.to_string(),
                time(total),
                format!("{:.0}", row.cost.allocations / PREFLIGHTS as f64),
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
    /// The call, its result and its latency in nanoseconds.
    fn timed(&mut self, service: Service, args: &[u64]) -> (i64, f64) {
        let started = Instant::now();
        let value = self.call(service, args);
        (value, nanos(started.elapsed()))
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
    /// Longest sealed phase (seal to resume) and epochs since the last
    /// `reset`, and each `Dispatcher::serve` time (decode, provider and
    /// respond) while `serving` has spare capacity.
    max_sealed: Duration,
    epochs: u64,
    serving: Vec<f64>,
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
            serving: Vec::new(),
            _kernel: kernel,
            _tree: tree,
        }
    }
    /// Clears the counters and makes room for `serves` serve samples, so
    /// recording them never allocates.
    fn reset(&mut self, serves: usize) {
        self.max_sealed = Duration::ZERO;
        self.epochs = 0;
        self.serving = Vec::with_capacity(serves);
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
            if self.serving.len() < self.serving.capacity() {
                self.serving.push(nanos(serving.elapsed()));
            }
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

/// A guest batch: each operation's latency and the batch's process cost.
struct Batch {
    samples: Vec<f64>,
    cost: Cost,
}
/// Runs `ops` timed operations; the sample vector is reserved first, so
/// recording does not allocate.
fn batch(ops: usize, mut op: impl FnMut(usize) -> f64) -> Batch {
    let mut samples = Vec::with_capacity(ops);
    let probe = Probe::now();
    for i in 0..ops {
        samples.push(op(i));
    }
    Batch {
        samples,
        cost: probe.cost(),
    }
}

#[test]
#[ignore = "benchmark"]
fn bench_dispatch_round_trip() {
    const CALLS: usize = 2000;
    const RUNS: usize = 7;
    header(
        "Ordinary import (FileClose of a bad fd)",
        "I | in serve mean / p99 | trap overhead (p50 - serve mean)",
    );
    for imports in [16, 4_095, 262_140] {
        let mut d = Driver::new(imports, false);
        let (mut trip, mut serve) = (Row::default(), Vec::new());
        for _ in 0..RUNS {
            d.reset(CALLS + 1);
            let batch = d.solo(|g| {
                // One warm-up call, then the measured batch.
                assert_eq!(g.call(Service::FileClose, &[99]), -9);
                batch(CALLS, |_| {
                    let (value, ns) = g.timed(Service::FileClose, &[99]);
                    assert_eq!(value, -9);
                    ns
                })
            });
            assert_eq!(d.serving.len(), CALLS + 1);
            trip.samples.extend(batch.samples);
            trip.add(batch.cost, CALLS as u64);
            serve.extend_from_slice(&d.serving[1..]);
        }
        // Instant ticks at 100 ns on Windows, so a ~130 ns serve is
        // reported by its mean, which averages the rounding out.
        serve.sort_by(f64::total_cmp);
        let serve_mean = serve.iter().sum::<f64>() / serve.len() as f64;
        trip.print(
            "FileClose(99) -> EBADF",
            &[
                imports.to_string(),
                format!(
                    "{} / {}",
                    time(serve_mean),
                    time(Row::percentile(&serve, 0.99))
                ),
                time(trip.p50() - serve_mean),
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
    // Samples: the mean of a group of GROUP decodes (a single decode is
    // too short to time alone).
    const GROUP: u32 = 100;
    const GROUPS: usize = 100;
    const RUNS: usize = 7;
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
    let cases: Vec<(&str, &'static [Arg], [u64; 6])> = vec![
        ("no arguments", &[], [0; 6]),
        ("1 scalar", &[U64], [7, 0, 0, 0, 0, 0]),
        ("6 scalars", &[U64; 6], [1, 2, 3, 4, 5, 6]),
        (
            "16 scalars (10 on the stack)",
            &[U64; 16],
            [1, 2, 3, 4, 5, 6],
        ),
        ("In 64 B", vec![input(64)].leak(), [BUF, 0, 0, 0, 0, 0]),
        ("In 4 KiB", vec![input(4096)].leak(), [BUF, 0, 0, 0, 0, 0]),
        (
            "In 64 KiB",
            vec![input(64 << 10)].leak(),
            [BUF, 0, 0, 0, 0, 0],
        ),
        ("Out 16 B", vec![output(16)].leak(), [BUF, 0, 0, 0, 0, 0]),
        (
            "Out 64 KiB",
            vec![output(64 << 10)].leak(),
            [BUF, 0, 0, 0, 0, 0],
        ),
        (
            "Buffer 4 KiB",
            vec![buffer(4096)].leak(),
            [HUGE, 0, 0, 0, 0, 0],
        ),
        (
            "Buffer 1 MiB",
            vec![buffer(1 << 20)].leak(),
            [HUGE, 0, 0, 0, 0, 0],
        ),
        (
            "Buffer 64 MiB",
            vec![buffer(64 << 20)].leak(),
            [HUGE, 0, 0, 0, 0, 0],
        ),
        ("String 15 B", &[STRING], [BUF, 0, 0, 0, 0, 0]),
        ("String 255 B", &[STRING], [BUF + 8192, 0, 0, 0, 0, 0]),
        ("String 4,095 B", &[STRING], [BUF + 16384, 0, 0, 0, 0, 0]),
    ];
    let coordinator = Coordinator::start(
        ModelPort::new(memory.clone()),
        AddressMode::CheckedTranslated,
    )
    .unwrap();
    header("decode (per decode; samples are means of 100)", "");
    for (name, args, regs) in cases {
        let signature = Signature { args, ret: RET };
        let mut row = Row::default();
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
            let batch = coordinator
                .service(&mut sealed, |access| {
                    // Warm the staging path once, then measure.
                    decode(access, &signature, &call)?.unwrap();
                    let mut failed = None;
                    let batch = batch(GROUPS, |_| {
                        let started = Instant::now();
                        for _ in 0..GROUP {
                            match decode(access, black_box(&signature), black_box(&call)) {
                                Ok(args) => drop(black_box(args.unwrap())),
                                Err(error) => failed = Some(error),
                            }
                        }
                        nanos(started.elapsed()) / f64::from(GROUP)
                    });
                    failed.map_or(Ok(batch), Err)
                })
                .unwrap();
            coordinator.respond(&mut sealed, id, RET.reply(0)).unwrap();
            coordinator.resume(sealed).map_err(|e| e.1).unwrap();
            worker.join().unwrap().unwrap();
            row.samples.extend(batch.samples);
            row.add(batch.cost, GROUPS as u64 * u64::from(GROUP));
        }
        row.print(name, &[]);
    }
}

// ---------------------------------------------------------------------------

#[test]
#[ignore = "benchmark"]
fn bench_clock() {
    // Samples: the mean of a group of GROUP reads.
    const GROUP: u32 = 1000;
    const GROUPS: usize = 200;
    const RUNS: usize = 7;
    let kernel = Kernel::new(false);
    let mut clock = GuestClock::new(kernel.services(), NonZeroU64::new(1_000_000_000).unwrap());
    clock.mark_process_start().unwrap();
    clock.set_wall(1_700_000_000_000_000_000).unwrap();
    header("GuestClock::read (samples are means of 1,000)", "");
    let reads: [(&str, Option<Domain>); 5] = [
        ("Monotonic", Some(Domain::Monotonic)),
        ("ProcessElapsed", Some(Domain::ProcessElapsed)),
        ("Wall", Some(Domain::Wall)),
        ("Tsc", Some(Domain::Tsc)),
        ("host Instant::now (baseline)", None),
    ];
    for (name, domain) in reads {
        let mut row = Row::default();
        for _ in 0..RUNS {
            let batch = batch(GROUPS, |_| {
                let started = Instant::now();
                for _ in 0..GROUP {
                    match domain {
                        Some(domain) => drop(black_box(clock.read(black_box(domain)).unwrap())),
                        None => drop(black_box(Instant::now())),
                    }
                }
                nanos(started.elapsed()) / f64::from(GROUP)
            });
            row.samples.extend(batch.samples);
            row.add(batch.cost, GROUPS as u64 * u64::from(GROUP));
        }
        row.print(name, &[]);
    }
}

// ---------------------------------------------------------------------------

/// Shared by the guests of one contended run: the barrier releases them
/// together, its leader probes the start, the last guest to finish probes
/// the end. Neither probe includes thread start or exit.
struct Span {
    start: Barrier,
    probe: Mutex<Option<Probe>>,
    left: AtomicUsize,
    cost: Mutex<Option<Cost>>,
}
impl Span {
    fn new(guests: usize) -> Arc<Self> {
        Arc::new(Self {
            start: Barrier::new(guests),
            probe: Mutex::new(None),
            left: AtomicUsize::new(guests),
            cost: Mutex::new(None),
        })
    }
    fn begin(&self) {
        if self.start.wait().is_leader() {
            *self.probe.lock().unwrap() = Some(Probe::now());
        }
        self.start.wait();
    }
    /// Starts the span from a probe taken elsewhere (no barrier).
    fn start_at(&self, probe: Probe) {
        *self.probe.lock().unwrap() = Some(probe);
    }
    fn end(&self) {
        if self.left.fetch_sub(1, Ordering::AcqRel) == 1 {
            let probe = self.probe.lock().unwrap().unwrap();
            *self.cost.lock().unwrap() = Some(probe.cost());
        }
    }
    fn cost(&self) -> Cost {
        self.cost.lock().unwrap().unwrap()
    }
}

#[test]
#[ignore = "benchmark"]
fn bench_waits() {
    // Samples: each waiter's latency from the signal to its return.
    const EVENT_RUNS: usize = 31;
    let mut d = Driver::new(0, false);
    header(
        "Event signal -> wake (per waiter)",
        "waiters | Waits::signal p50 / p99 | allocations in signal (sum over all runs) | epochs, allocations per wake (signal to last return)",
    );
    for count in [1usize, 8, 64] {
        let (mut row, mut signal) = (Row::default(), Vec::new());
        let (mut in_signal, mut epochs, mut in_wake) = (0, 0, 0.0);
        for _ in 0..EVENT_RUNS {
            let event = d
                .dispatcher
                .waits()
                .event(Reset::Manual, false)
                .unwrap()
                .raw();
            let guests = d.guests(count);
            let done = d.finished.load(Ordering::SeqCst) + count;
            // Ends at the last waiter's return, not at the driver's next
            // wakeup (guest exits do not wake the driver).
            let span = Span::new(count);
            let workers: Vec<_> = guests
                .into_iter()
                .map(|guest| {
                    let span = span.clone();
                    d.spawn(guest, move |g| {
                        assert_eq!(g.call(Service::EventWait, &[event, INFINITE]), 0);
                        let at = Instant::now();
                        span.end();
                        at
                    })
                })
                .collect();
            d.run_while(|d| d.dispatcher.waits().waiting() < count);
            // The signal the EventSignal service runs, issued by the driver
            // between epochs so that 64 waiters fit the 64-participant cap.
            let handle = waits::Handle::from_raw(event).unwrap();
            d.reset(0);
            span.start_at(Probe::now());
            let before = ALLOCATIONS.load(Ordering::Relaxed);
            let started = Instant::now();
            assert_eq!(d.dispatcher.waits().signal(handle).unwrap(), count);
            signal.push(nanos(started.elapsed()));
            in_signal += ALLOCATIONS.load(Ordering::Relaxed) - before;
            d.run_while(|d| d.finished.load(Ordering::SeqCst) < done);
            let cost = span.cost();
            in_wake += cost.allocations;
            epochs += d.epochs;
            row.add(cost, count as u64);
            for (id, worker) in workers {
                let at = worker.join().unwrap();
                d.dispatcher.detach(id, 0, false).unwrap();
                row.samples.push(nanos(at - started));
            }
            d.dispatcher.waits().close(handle).unwrap();
        }
        signal.sort_by(f64::total_cmp);
        row.print(
            "manual-reset event",
            &[
                count.to_string(),
                format!(
                    "{} / {}",
                    time(Row::percentile(&signal, 0.5)),
                    time(Row::percentile(&signal, 0.99))
                ),
                in_signal.to_string(),
                format!(
                    "{:.1}, {:.1}",
                    epochs as f64 / EVENT_RUNS as f64,
                    in_wake / EVENT_RUNS as f64
                ),
            ],
        );
    }

    // Samples: each lock + unlock pair's latency, waiting included.
    const PAIRS: usize = 50;
    const MUTEX_RUNS: usize = 7;
    header(
        "Mutex lock + unlock (per pair)",
        "contenders | wall per pair | epochs per pair",
    );
    for count in [1usize, 8, 64] {
        let (mut row, mut throughput, mut epochs) = (Row::default(), Vec::new(), Vec::new());
        for _ in 0..MUTEX_RUNS {
            let mutex = d.dispatcher.waits().mutex().unwrap().raw();
            d.reset(0);
            let span = Span::new(count);
            let results: Vec<Vec<f64>> = d.run(
                (0..count)
                    .map(|_| {
                        let span = span.clone();
                        Box::new(move |g: &mut Guest| {
                            let mut samples = Vec::with_capacity(PAIRS);
                            span.begin();
                            for _ in 0..PAIRS {
                                let started = Instant::now();
                                assert_eq!(g.call(Service::MutexLock, &[mutex, INFINITE]), 0);
                                assert_eq!(g.call(Service::MutexUnlock, &[mutex]), 0);
                                samples.push(nanos(started.elapsed()));
                            }
                            span.end();
                            samples
                        }) as Body<_>
                    })
                    .collect(),
            );
            let pairs = (count * PAIRS) as u64;
            let cost = span.cost();
            throughput.push(cost.wall / pairs as f64);
            epochs.push(d.epochs as f64 / pairs as f64);
            row.add(cost, pairs);
            row.samples.extend(results.into_iter().flatten());
            let handle = waits::Handle::from_raw(mutex).unwrap();
            d.dispatcher.waits().close(handle).unwrap();
        }
        throughput.sort_by(f64::total_cmp);
        epochs.sort_by(f64::total_cmp);
        row.print(
            "mutex",
            &[
                count.to_string(),
                time(Row::percentile(&throughput, 0.5)),
                format!("{:.2}", Row::percentile(&epochs, 0.5)),
            ],
        );
    }
}

// ---------------------------------------------------------------------------

#[test]
#[ignore = "benchmark"]
fn bench_files() {
    const CALLS: usize = 500;
    const RUNS: usize = 7;
    let mut d = Driver::new(0, true);
    // Per-service latency and allocations; CPU is per four-call iteration
    // (one probe per iteration would cost more than the calls).
    let names = ["FileOpen", "FileStat", "PathStat", "FileClose"];
    let mut rows: [Row; 4] = Default::default();
    let mut iteration = Row::default();
    for _ in 0..RUNS {
        let (samples, allocations, cost) = d.solo(|g| {
            let path = g.path(b"/app/big.bin");
            let mut samples: [Vec<f64>; 4] = std::array::from_fn(|_| Vec::with_capacity(CALLS));
            let mut allocations = [0u64; 4];
            let probe = Probe::now();
            let mut step = |i: usize, g: &mut Guest, service: Service, args: &[u64]| {
                let before = ALLOCATIONS.load(Ordering::Relaxed);
                let (value, ns) = g.timed(service, args);
                allocations[i] += ALLOCATIONS.load(Ordering::Relaxed) - before;
                samples[i].push(ns);
                value
            };
            for _ in 0..CALLS {
                let fd = step(0, g, Service::FileOpen, &[path, 0]) as u64;
                assert!(fd >= 3);
                assert_eq!(step(1, g, Service::FileStat, &[fd, RECORD]), 0);
                assert_eq!(step(2, g, Service::PathStat, &[path, RECORD]), 0);
                assert_eq!(step(3, g, Service::FileClose, &[fd]), 0);
            }
            (samples, allocations, probe.cost())
        });
        for (i, row) in rows.iter_mut().enumerate() {
            row.samples.extend(&samples[i]);
            row.add(
                Cost {
                    allocations: allocations[i] as f64,
                    ..Cost::default()
                },
                CALLS as u64,
            );
        }
        iteration.samples.push(cost.wall / CALLS as f64);
        iteration.add(cost, CALLS as u64);
    }
    header("File metadata (per call)", "");
    for (name, row) in names.iter().zip(&rows) {
        row.print(name, &[]);
    }
    iteration.print(
        "open + fstat + pathstat + close (per iteration, run means)",
        &[],
    );

    const PREADS: usize = 200;
    header(
        "Synchronous pread (per call)",
        "size | longest sealed phase p50",
    );
    for size in [4096u64, 64 << 10] {
        let (mut row, mut sealed) = (Row::default(), Vec::new());
        for _ in 0..RUNS {
            d.reset(0);
            let batch = d.solo(move |g| {
                let path = g.path(b"/app/big.bin");
                let fd = g.call(Service::FileOpen, &[path, 0]) as u64;
                assert_eq!(g.call(Service::FilePread, &[fd, BUF, size, 0]), size as i64);
                let at = |k: usize| k as u64 * 4096 % (BIG_FILE as u64 - size);
                let batch = batch(PREADS, |k| {
                    let (n, ns) = g.timed(Service::FilePread, &[fd, BUF, size, at(k)]);
                    assert_eq!(n, size as i64);
                    ns
                });
                let mut got = [0; 8];
                g.participant.read(GuestVa(BUF), &mut got).unwrap();
                let from = at(PREADS - 1) as usize;
                let want: Vec<u8> = (from..from + 8).map(pattern).collect();
                assert_eq!(&got[..], &want[..]);
                assert_eq!(g.call(Service::FileClose, &[fd]), 0);
                batch
            });
            row.samples.extend(batch.samples);
            row.add(batch.cost, PREADS as u64);
            sealed.push(nanos(d.max_sealed));
        }
        sealed.sort_by(f64::total_cmp);
        row.print(
            "pread",
            &[
                format!("{} KiB", size >> 10),
                time(Row::percentile(&sealed, 0.5)),
            ],
        );
    }

    // Samples: one whole read each.
    const READS: usize = 15;
    header(
        "Sliced pread (per read, default limits)",
        "size | longest sealed phase p50 / max | epochs",
    );
    for size in [4u64 << 20, 64 << 20] {
        let (mut row, mut sealed, mut epochs) = (Row::default(), Vec::new(), Vec::new());
        for _ in 0..READS {
            d.reset(0);
            let batch = d.solo(move |g| {
                let path = g.path(b"/app/huge.bin");
                let fd = g.call(Service::FileOpen, &[path, 0]) as u64;
                let batch = batch(1, |_| {
                    let (n, ns) = g.timed(Service::FilePread, &[fd, HUGE, size, 0]);
                    assert_eq!(n, size as i64);
                    ns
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
            row.samples.extend(batch.samples);
            row.add(batch.cost, 1);
            sealed.push(nanos(d.max_sealed));
            epochs.push(d.epochs);
        }
        sealed.sort_by(f64::total_cmp);
        epochs.sort();
        row.print(
            "pread",
            &[
                format!("{} MiB", size >> 20),
                format!(
                    "{} / {}",
                    time(Row::percentile(&sealed, 0.5)),
                    time(sealed[sealed.len() - 1])
                ),
                format!("{}-{}", epochs[0], epochs[epochs.len() - 1]),
            ],
        );
    }
}
