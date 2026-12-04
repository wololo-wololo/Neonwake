//! GPU submission and display services end to end (#141): guest threads
//! call through a canonical coordinator into the dispatcher and the
//! installed provider, which executes on Vulkan with validation and
//! synchronization validation on. Keys, NIDs, format words, records and
//! commands are authored; no target data is used. Only the tests without a
//! provider run without the `gpu` feature.
#![cfg_attr(not(feature = "gpu"), allow(dead_code))]
use super::*;
use crate::coordinator::{AddressMode, CheckedCanonicalPort, Participant, Reply, Wakeup};
use crate::services::ReadLimits;
use crate::services::preflight::{Import, check};
#[cfg(feature = "gpu")]
use nw_gpu::authoring::{copy, fill, packet, release, write_data};
#[cfg(feature = "gpu")]
use nw_gpu::pm4::op;
use nw_kernel::Kernel;
use nw_loader::container::linkage::Outcome as Linkage;
use nw_memory::{ByteRange, Memory, Protection};
#[cfg(feature = "gpu")]
use nw_vulkan::provider::{MAX_BUFFERS, MAX_DISPLAYS, PixelFormat, Provider};
#[cfg(feature = "gpu")]
use nw_vulkan::schedule::Scheduler;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DATA: u64 = 0x10000;
/// The attribute record the guest fills and registers with.
const RECORD: u64 = DATA;
/// Where the guest asks for the flip status record.
const STATUS_OUT: u64 = DATA + 0x100;
/// The registration entries.
const ENTRIES: u64 = DATA + 0x200;
/// The submission record.
const SUBMIT: u64 = DATA + 0x300;
/// The output status record, which no service writes.
const OUTPUT: u64 = DATA + 0x400;
const STACK: u64 = DATA + 0xf00;
/// The first guest thread's errno word; later threads' are below it.
const ERRNO: u64 = DATA + 0xff8;
/// Where a created queue handle and a queue wait's count go, and the wait's
/// event array, which no service writes.
const QUEUE_OUT: u64 = DATA + 0x500;
const COUNT: u64 = DATA + 0x508;
const EVENTS: u64 = DATA + 0x540;
const ROM: u64 = 0x20000;
const HOLE: u64 = 0x30000;
const COMMANDS: u64 = 0x20_0001_0000;
/// Two 16x8 RGBA8 buffers, 512 bytes apart in one mapping.
const FRAME: u64 = 0x20_0010_0000;
const FRAME_BYTES: u64 = PIXELS as u64 * 4;
const SOURCE: u64 = 0x20_0020_0000;
const FLAG: u64 = 0x20_0030_0000;
const PIXELS: usize = 128;
/// Authored pixel-format words.
const RGBA: u64 = 0xA0A0_0000_0000_0001;
const BGRA: u64 = 0xB0B0_0000_0000_0002;
const SYSTEM: u64 = 0xff;
const LONG: Duration = Duration::from_secs(30);
/// The services, in import order: import i is `GPU[i]`. The event queue
/// services come last: flip events reach them.
const GPU: [Service; 15] = [
    Service::DisplayOpen,
    Service::DisplayClose,
    Service::DisplayOutputStatus,
    Service::DisplaySetBufferAttribute,
    Service::DisplayRegisterBuffers,
    Service::DisplayUnregisterBuffers,
    Service::DisplaySubmitFlip,
    Service::DisplayFlipStatus,
    Service::GpuSubmitDraw,
    Service::GpuSubmitCompute,
    Service::GpuDebugRegister,
    Service::DisplayAddFlipEvent,
    Service::EventQueueCreate,
    Service::EventQueueDelete,
    Service::EventQueueWait,
];
const NIDS: [&[u8]; 15] = [
    b"nid-dopen--",
    b"nid-dclose-",
    b"nid-doutput",
    b"nid-dattr--",
    b"nid-dreg---",
    b"nid-dunreg-",
    b"nid-dflip--",
    b"nid-dstat--",
    b"nid-gdraw--",
    b"nid-gcomp--",
    b"nid-gdebug-",
    b"nid-dflipev",
    b"nid-eqnew--",
    b"nid-eqdel--",
    b"nid-eqwait-",
];

fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn memory() -> Memory {
    let m = Memory::new(8 << 20);
    for (base, protection) in [
        (DATA, Protection::ReadWrite),
        (ROM, Protection::Read),
        (COMMANDS, Protection::ReadWrite),
        (FRAME, Protection::ReadWrite),
        (SOURCE, Protection::ReadWrite),
        (FLAG, Protection::ReadWrite),
    ] {
        let b = m.allocate(4096).unwrap();
        m.map(
            ByteRange::new(GuestVa(base), 4096).unwrap(),
            b,
            0,
            protection,
        )
        .unwrap();
    }
    let source: Vec<u32> = (0..PIXELS as u32).map(|i| 0xFF00_0000 | i).collect();
    m.write_exact(GuestVa(SOURCE), &words(&source)).unwrap();
    m
}

#[cfg(feature = "gpu")]
/// Runs `test` once per supported device, with fresh memory and a provider
/// over it: a session's end closes its memory.
fn each_device(mut test: impl FnMut(Memory, Provider)) {
    let mut devices = 0;
    for i in 0..nw_vulkan::discover().unwrap().len() {
        let m = memory();
        let Ok(scheduler) = Scheduler::new(m.clone(), i, 8, 64 << 20) else {
            continue;
        };
        devices += 1;
        test(m, Provider::new(scheduler));
    }
    assert!(devices > 0, "no supported Vulkan device");
}

#[cfg(feature = "gpu")]
/// A frame's commands: copy the source into the buffer at `at`, overwrite
/// its first 16 pixels with `value`, then release `flag`.
fn frame(at: u64, value: u32, flag: u32) -> Vec<u32> {
    [
        copy(SOURCE, at, FRAME_BYTES as u32),
        fill(at, value, 64),
        release(FLAG, flag),
    ]
    .concat()
}

fn expected_frame(value: u32) -> Vec<u32> {
    (0..PIXELS as u32)
        .map(|i| if i < 16 { value } else { 0xFF00_0000 | i })
        .collect()
}

/// The proven flip status fields: count, argument, pending, buffer.
type Status = (u64, i64, i32, i32);

/// A guest thread and the address of its errno word.
struct Guest(Participant<CheckedCanonicalPort>, u64);
impl Guest {
    /// Calls `service` with up to six register and two stack arguments; the
    /// answer is RAX as the guest's signed value.
    fn call(&mut self, service: Service, args: &[u64]) -> Result<i64, Error> {
        let import = GPU.iter().position(|&s| s == service).unwrap() as u32;
        let mut regs = [0; 6];
        let n = args.len().min(6);
        regs[..n].copy_from_slice(&args[..n]);
        if args.len() > 6 {
            let stack: Vec<u8> = args[6..].iter().flat_map(|w| w.to_le_bytes()).collect();
            self.0.write(GuestVa(STACK + 8), &stack).unwrap();
        }
        let request = Request {
            import: ImportId(import),
            args: regs,
            rsp: GuestVa(STACK),
        };
        match self.0.call(request)? {
            Reply::Return { rax, .. } => Ok(rax as i64),
            Reply::Exit { .. } | Reply::Callback { .. } => Err(Error::Host),
        }
    }
    fn write(&mut self, address: u64, data: &[u8]) {
        self.0.write(GuestVa(address), data).unwrap();
    }
    fn read(&mut self, address: u64, len: usize) -> Vec<u8> {
        let mut b = vec![0; len];
        self.0.read(GuestVa(address), &mut b).unwrap();
        b
    }
    fn pixels(&mut self, address: u64) -> Vec<u32> {
        self.read(address, PIXELS * 4)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| u32::from_le_bytes(*w))
            .collect()
    }
    fn open(&mut self) -> Result<i64, Error> {
        self.call(Service::DisplayOpen, &[SYSTEM, 0, 0, 0])
    }
    /// Fills the attribute record for a 16x8 buffer of format `word`.
    fn attribute(&mut self, word: u64, option: u64) -> Result<i64, Error> {
        let args = [RECORD, word, 0, 16, 8, option, 0, 0];
        self.call(Service::DisplaySetBufferAttribute, &args)
    }
    /// Registers buffers at `addresses` from index `start` of set 0.
    fn register(&mut self, d: i64, start: u64, addresses: &[u64]) -> Result<i64, Error> {
        let mut entries = vec![0xEE; addresses.len() * BUFFER_ENTRY_LEN as usize];
        for (entry, a) in entries
            .as_chunks_mut::<{ BUFFER_ENTRY_LEN as usize }>()
            .0
            .iter_mut()
            .zip(addresses)
        {
            entry[..8].copy_from_slice(&a.to_le_bytes());
        }
        self.write(ENTRIES, &entries);
        let count = addresses.len() as u64;
        let args = [d as u64, 0, start, ENTRIES, count, RECORD, 0, 0];
        self.call(Service::DisplayRegisterBuffers, &args)
    }
    /// Writes `commands` and a submission record naming them.
    fn record(&mut self, commands: &[u32], flags: u8) {
        self.write(COMMANDS, &words(commands));
        let mut record = [0; SUBMISSION_LEN as usize];
        record[..8].copy_from_slice(&COMMANDS.to_le_bytes());
        record[8..12].copy_from_slice(&(commands.len() as u32).to_le_bytes());
        record[12] = flags;
        self.write(SUBMIT, &record);
    }
    fn draw(&mut self, commands: &[u32]) -> Result<i64, Error> {
        self.record(commands, 0);
        self.call(Service::GpuSubmitDraw, &[SUBMIT])
    }
    fn compute(&mut self, queue: u64, commands: &[u32]) -> Result<i64, Error> {
        self.record(commands, 0);
        self.call(Service::GpuSubmitCompute, &[queue, SUBMIT])
    }
    fn flip(&mut self, d: i64, index: i64, argument: i64) -> Result<i64, Error> {
        let args = [d as u64, index as u64, 1, argument as u64];
        self.call(Service::DisplaySubmitFlip, &args)
    }
    fn status(&mut self, d: i64) -> Result<Status, Error> {
        let r = self.call(Service::DisplayFlipStatus, &[d as u64, STATUS_OUT])?;
        assert_eq!(r, 0);
        let b = self.read(STATUS_OUT, FLIP_STATUS_LEN as usize);
        let at = |i: usize| <[u8; 8]>::try_from(&b[i..i + 8]).unwrap();
        let at4 = |i: usize| <[u8; 4]>::try_from(&b[i..i + 4]).unwrap();
        Ok((
            u64::from_le_bytes(at(0)),
            i64::from_le_bytes(at(0x18)),
            i32::from_le_bytes(at4(0x34)),
            i32::from_le_bytes(at4(0x38)),
        ))
    }
}

struct Session {
    coordinator: Arc<Coordinator<CheckedCanonicalPort>>,
    dispatcher: Dispatcher,
    /// Guest threads attached so far, and those not yet reported exited.
    threads: u64,
    attached: Vec<(Handle, Arc<AtomicBool>)>,
    _kernel: Kernel,
}
impl Session {
    fn new(memory: &Memory) -> Self {
        let key = |nid| ProviderKey {
            module: b"gpu-module",
            library: b"gpu-library",
            nid,
            module_version: 1,
            library_version: 1,
        };
        let catalog: Vec<_> = NIDS.iter().zip(GPU).map(|(&n, s)| (key(n), s)).collect();
        let providers: Vec<_> = catalog.iter().map(|&(k, s)| s.provider(k)).collect();
        let registry = Registry::new(&providers).unwrap();
        let imports = catalog.iter().map(|(k, _)| Import {
            defined: false,
            identity: Some((*k, super::super::STT_FUNC)),
            outcome: Linkage::MissingProvider,
        });
        let bindings = check(&registry, imports).unwrap();
        let kernel = Kernel::new(false);
        let services = kernel.services();
        let clock = GuestClock::new(services.clone(), NonZeroU64::new(1_000_000_000).unwrap());
        let coordinator = Arc::new(
            Coordinator::start(
                CheckedCanonicalPort::new(memory.clone()),
                AddressMode::CheckedTranslated,
            )
            .unwrap(),
        );
        let dispatcher = Dispatcher::new(
            &registry,
            &bindings,
            &catalog,
            services,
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
            dispatcher,
            threads: 0,
            attached: Vec::new(),
            _kernel: kernel,
        }
    }
    /// A guest thread running `body`, attached as a dispatcher thread with
    /// its own errno word (queue waits block and report through it).
    fn spawn<T: Send + 'static>(
        &mut self,
        body: impl FnOnce(&mut Guest) -> T + Send + 'static,
    ) -> JoinHandle<T> {
        // A thread whose body ended has exited, so its slot can be reused.
        for (handle, _) in self
            .attached
            .extract_if(.., |(_, done)| done.load(Ordering::SeqCst))
        {
            self.dispatcher.exited(handle.raw(), Ok(0)).unwrap();
        }
        let participant = self.coordinator.enter().unwrap();
        self.threads += 1;
        let errno = ERRNO - 8 * self.threads;
        let handle = self
            .dispatcher
            .attach(participant.id(), GuestVa(errno), false)
            .unwrap();
        let done = Arc::new(AtomicBool::new(false));
        self.attached.push((handle, done.clone()));
        let mut guest = Guest(participant, errno);
        thread::spawn(move || {
            let result = body(&mut guest);
            // Set before the slot is released, so no new thread meets it.
            done.store(true, Ordering::SeqCst);
            guest.0.exit();
            result
        })
    }
    /// Serves epochs until `finished`. The first host failure or
    /// refusal aborts the session and is returned.
    fn run(&mut self, finished: impl Fn() -> bool) -> Result<(), Error> {
        self.serve_until(|_| finished())
    }
    /// [`Self::run`] until `finished` holds of the dispatcher; each epoch
    /// expires deadlines and completes resolved waits as the runtime does.
    fn serve_until(&mut self, finished: impl Fn(&mut Dispatcher) -> bool) -> Result<(), Error> {
        let limit = Instant::now() + LONG;
        while !finished(&mut self.dispatcher) {
            assert!(Instant::now() < limit, "driver timed out");
            if self
                .coordinator
                .wait_for_request(Duration::from_millis(2))?
                != Wakeup::Request
            {
                continue;
            }
            let mut sealed = self
                .coordinator
                .seal(self.coordinator.quiesce(LONG)?)
                .map_err(|e| e.1)?;
            let now = super::super::waits::now(self.dispatcher.clock()).map_err(|_| Error::Host)?;
            self.dispatcher.waits().expire(now);
            let calls: Vec<_> = sealed.calls().collect();
            let served = calls
                .into_iter()
                .try_for_each(|(id, call)| {
                    self.dispatcher
                        .answer(&self.coordinator, &mut sealed, id, call)
                })
                .and_then(|()| {
                    self.dispatcher
                        .complete_ready(&self.coordinator, &mut sealed)
                        .map(drop)
                        .map_err(|e| e.1)
                });
            match served {
                Ok(()) => self.coordinator.resume(sealed).map_err(|e| e.1)?,
                Err(error) => {
                    self.coordinator.abort(sealed, error).map_err(|e| e.1)?;
                    return Err(error);
                }
            }
        }
        Ok(())
    }
    /// A session with `provider` installed under the authored formats.
    #[cfg(feature = "gpu")]
    fn with(memory: &Memory, provider: Provider) -> Self {
        let mut s = Self::new(memory);
        let formats = [(RGBA, PixelFormat::Rgba8), (BGRA, PixelFormat::Bgra8)];
        s.dispatcher.install_gpu(provider, &formats).unwrap();
        s
    }
    #[cfg(feature = "gpu")]
    fn provider(&mut self) -> &mut Provider {
        &mut self.dispatcher.gpu.as_deref_mut().unwrap().provider
    }
    /// No validation message, then the scheduler's terminal drain.
    #[cfg(feature = "gpu")]
    fn finish(mut self) {
        let scheduler = self.provider().scheduler();
        assert_eq!(scheduler.validation_messages(), Vec::<String>::new());
        scheduler.finish().unwrap();
    }
}

fn err(errno: Errno) -> i64 {
    -i64::from(errno.0)
}

#[test]
fn a_call_without_a_provider_stops_the_session() {
    // Without the `gpu` feature no provider can be installed at all.
    let m = memory();
    let mut s = Session::new(&m);
    let worker = s.spawn(|g| g.open());
    assert_eq!(
        s.run(|| worker.is_finished()),
        Err(Error::UnsupportedProfile)
    );
}

#[test]
fn a_debug_registration_answers_zero_and_touches_nothing() {
    // No provider is needed, whatever the registers hold, and no guest byte
    // changes: the title checks none of these answers.
    let m = memory();
    let mut s = Session::new(&m);
    let worker = s.spawn(|g| {
        let before = g.read(DATA, 4096);
        let mut r = Vec::new();
        for args in [[0; 6], [u64::MAX; 6], [DATA, HOLE, ROM, 1, 2, 3]] {
            r.push(g.call(Service::GpuDebugRegister, &args)?);
        }
        assert_eq!(g.read(DATA, 4096), before);
        Ok::<_, Error>(r)
    });
    s.run(|| worker.is_finished()).unwrap();
    assert_eq!(worker.join().unwrap().unwrap(), [0, 0, 0]);
}

#[test]
fn every_gpu_error_is_a_small_negative_answer_and_every_success_is_not() {
    // The title tests only the sign (or zero) of these answers. A negated
    // FreeBSD code is negative in the declared 32-bit width and in RAX, and
    // small (-128..0), never an SCE status (0x80xx_xxxx as an i32, far
    // below -128). The error table test pins which code each provider error
    // gets.
    let errors = [
        Errno::EBADF,
        Errno::EINVAL,
        Errno::ENODEV,
        Errno::EOPNOTSUPP,
        Errno::EFAULT,
        Errno::EBUSY,
        Errno::ESTALE,
        Errno::EAGAIN,
    ];
    let services = Service::ALL
        .into_iter()
        .filter(|s| s.is_gpu() || *s == Service::GpuDebugRegister);
    for service in services {
        let ret = service.signature().ret;
        let rax = |value| match ret.reply(value) {
            Reply::Return { rax, .. } => rax,
            other => panic!("{other:?}"),
        };
        for errno in errors {
            let answer = rax(errno.ret()) as i64;
            assert_eq!(answer, err(errno), "{service:?}");
            assert!((-128..0).contains(&(answer as i32)), "{service:?}");
        }
        // Success: zero, or a display handle (at most MAX_DISPLAYS).
        for value in [0, 1, 4] {
            assert_eq!(rax(value) as i64, value as i64, "{service:?}");
        }
    }
}

#[test]
fn the_gpu_signatures_are_pinned() {
    // Written out, not shared with the table: a changed width, sign, record
    // length or null rule must fail here as well as in the table.
    let int = |width, signed| Arg::Int { width, signed };
    let (i32_, u32_) = (int(Width::W32, true), int(Width::W32, false));
    let (i64_, u64_) = (int(Width::W64, true), int(Width::W64, false));
    let status = Ret::Int {
        width: Width::W32,
        signed: true,
    };
    let input = |len| Arg::In {
        len: Len::Fixed(len),
        null: Null::Rejected,
    };
    let output = |len| Arg::Out {
        len: Len::Fixed(len),
        null: Null::Rejected,
    };
    let expected: [(Service, &[Arg]); 11] = [
        (Service::DisplayOpen, &[i32_, i32_, i32_, u64_]),
        (Service::DisplayClose, &[i32_]),
        (Service::DisplayOutputStatus, &[i32_, u64_]),
        (
            Service::DisplaySetBufferAttribute,
            &[output(24), u64_, u32_, u32_, u32_, u32_, u32_, u32_],
        ),
        (
            Service::DisplayRegisterBuffers,
            &[i32_, i32_, i32_, u64_, i32_, input(24), u32_, u32_],
        ),
        (Service::DisplayUnregisterBuffers, &[i32_, i32_]),
        (Service::DisplaySubmitFlip, &[i32_, i32_, i32_, i64_]),
        (Service::DisplayFlipStatus, &[i32_, output(0x40)]),
        (Service::GpuSubmitDraw, &[input(16)]),
        (Service::GpuSubmitCompute, &[u32_, input(16)]),
        (Service::GpuDebugRegister, &[]),
    ];
    assert_eq!(GPU.map(Service::is_gpu)[..10], [true; 10]);
    assert!(!Service::GpuDebugRegister.is_gpu(), "needs no provider");
    assert_eq!(Service::ALL.iter().filter(|s| s.is_gpu()).count(), 10);
    for (service, args) in expected {
        let signature = service.signature();
        assert_eq!(
            (signature.args, signature.ret),
            (args, status),
            "{service:?}"
        );
    }
    assert_eq!(BUFFER_ENTRY_LEN, 0x20);
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn a_second_provider_is_not_installed() {
    each_device(|m, provider| {
        let (index, _) = nw_vulkan::discover()
            .unwrap()
            .iter()
            .enumerate()
            .find(|(_, p)| p.is_supported())
            .unwrap();
        let extra = Provider::new(Scheduler::new(m.clone(), index, 8, 64 << 20).unwrap());
        let mut s = Session::with(&m, provider);
        assert_eq!(
            s.dispatcher.install_gpu(extra, &[]),
            Err(DispatchError::Duplicate(0))
        );
        s.finish();
    });
}

/// The decoded guest sequence: open the main output (the auxiliary one is
/// absent and the output status refused), fill an attribute record,
/// register two buffers, render each with a submission and flip it, then
/// shut down: a blank flip, a status poll until nothing is pending,
/// unregistration and close.
#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn the_display_sequence_renders_flips_and_shuts_down() {
    each_device(|m, provider| {
        let mut s = Session::with(&m, provider);
        let worker = s.spawn(|g| {
            use Service::*;
            let mut r = Vec::new();
            let d = g.open()?;
            r.push(g.call(DisplayOpen, &[SYSTEM, 1, 0, 0])?);
            // The output status record is never written.
            g.write(OUTPUT, &[0x5A; 64]);
            r.push(g.call(DisplayOutputStatus, &[d as u64, OUTPUT])?);
            assert_eq!(g.read(OUTPUT, 64), [0x5A; 64]);
            r.push(g.attribute(RGBA, 0x20)?);
            let record = g.read(RECORD, ATTRIBUTE_LEN as usize);
            assert_eq!(record[..8], RGBA.to_le_bytes());
            assert_eq!(record[12..16], 16u32.to_le_bytes());
            r.push(g.register(d, 0, &[FRAME, FRAME + FRAME_BYTES])?);
            let mut statuses = vec![g.status(d)?];
            // A draw renders buffer 0 and a compute submission buffer 1.
            r.push(g.draw(&frame(FRAME, 0xA1, 1))?);
            assert_eq!(g.pixels(FRAME), expected_frame(0xA1));
            r.push(g.flip(d, 0, 0x1_0000_0007)?);
            statuses.push(g.status(d)?);
            r.push(g.compute(0x28, &frame(FRAME + FRAME_BYTES, 0xA2, 2))?);
            assert_eq!(g.pixels(FRAME + FRAME_BYTES), expected_frame(0xA2));
            assert_eq!(g.read(FLAG, 4), 2u32.to_le_bytes());
            r.push(g.flip(d, 1, 0x2_0000_0007)?);
            statuses.push(g.status(d)?);
            // Shutdown.
            r.push(g.flip(d, -1, 0)?);
            let polled = g.status(d)?;
            assert!(polled.2 <= 0, "nothing pending");
            statuses.push(polled);
            r.push(g.call(DisplayUnregisterBuffers, &[d as u64, 0])?);
            r.push(g.call(DisplayUnregisterBuffers, &[d as u64, 0])?);
            r.push(g.call(DisplayClose, &[d as u64])?);
            Ok::<_, Error>((d, r, statuses))
        });
        s.run(|| worker.is_finished()).unwrap();
        let (d, r, statuses) = worker.join().unwrap().unwrap();
        assert!((1..=MAX_DISPLAYS as i64).contains(&d));
        let einval = err(Errno::EINVAL);
        let expected = [err(Errno::ENODEV), err(Errno::EOPNOTSUPP), 0, 0, 0, 0, 0];
        assert_eq!(r, [&expected[..], &[0, 0, 0, einval, 0]].concat());
        assert_eq!(
            statuses,
            [
                (0, -1, 0, -1),
                (1, 0x1_0000_0007, 0, 0),
                (2, 0x2_0000_0007, 0, 1),
                (3, 0, 0, -1),
            ]
        );
        assert!(!s.provider().is_open(d as u32), "closed");
        s.finish();
    });
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn invalid_and_stale_resources_are_guest_errors() {
    each_device(|m, provider| {
        let mut s = Session::with(&m, provider);
        let worker = s.spawn(|g| {
            use Service::*;
            let mut r = Vec::new();
            // Open: another user, index, parameter or bus (EINVAL x4).
            for args in [
                [1, 0, 0, 0],
                [SYSTEM, 0, 1, 0],
                [SYSTEM, 0, 0, DATA],
                [SYSTEM, 2, 0, 0],
            ] {
                r.push(g.call(DisplayOpen, &args)?);
            }
            let d = g.open()?;
            let du = d as u64;
            let bad = du + 1;
            // A handle never opened (EBADF x6).
            r.push(g.call(DisplayClose, &[bad])?);
            r.push(g.call(DisplayOutputStatus, &[bad, OUTPUT])?);
            r.push(g.call(DisplayUnregisterBuffers, &[bad, 0])?);
            r.push(g.flip(bad as i64, 0, 0)?);
            r.push(g.call(DisplayFlipStatus, &[bad, STATUS_OUT])?);
            g.attribute(RGBA, 0)?;
            let accepted = g.read(RECORD, ATTRIBUTE_LEN as usize);
            r.push(g.register(bad as i64, 0, &[FRAME])?);
            // Attributes: unbound word, tiling, option, extent, trailing
            // argument (EINVAL x5); null and read-only record (EFAULT x2).
            r.push(g.attribute(0x1234, 0)?);
            let attr = |g: &mut Guest, args: [u64; 8]| g.call(DisplaySetBufferAttribute, &args);
            r.push(attr(g, [RECORD, RGBA, 1, 16, 8, 0, 0, 0])?);
            r.push(g.attribute(RGBA, 1)?);
            r.push(attr(g, [RECORD, RGBA, 0, 0, 8, 0, 0, 0])?);
            r.push(attr(g, [RECORD, RGBA, 0, 16, 8, 0, 0, 1])?);
            r.push(attr(g, [0, RGBA, 0, 16, 8, 0, 0, 0])?);
            r.push(attr(g, [ROM, RGBA, 0, 16, 8, 0, 0, 0])?);
            // No refusal wrote the record.
            assert_eq!(g.read(RECORD, ATTRIBUTE_LEN as usize), accepted);
            // Registration arguments (EINVAL x8): set 1, a zero and a
            // negative count, past the last index from its start or from
            // index 0 (more entries than could be copied), a negative
            // start, a trailing argument, a record the attribute service
            // did not fill.
            g.attribute(RGBA, 0)?;
            let reg = |g: &mut Guest, args: [u64; 8]| g.call(DisplayRegisterBuffers, &args);
            g.register(d, 0, &[FRAME])?; // Writes the entry; registered.
            g.call(DisplayUnregisterBuffers, &[du, 0])?;
            r.push(reg(g, [du, 1, 0, ENTRIES, 1, RECORD, 0, 0])?);
            r.push(reg(g, [du, 0, 0, ENTRIES, 0, RECORD, 0, 0])?);
            r.push(reg(g, [du, 0, 0, ENTRIES, u64::MAX, RECORD, 0, 0])?);
            r.push(reg(
                g,
                [du, 0, MAX_BUFFERS as u64, ENTRIES, 1, RECORD, 0, 0],
            )?);
            let all = MAX_BUFFERS as u64 + 1;
            r.push(reg(g, [du, 0, 0, ENTRIES, all, RECORD, 0, 0])?);
            r.push(reg(g, [du, 0, u64::MAX, ENTRIES, 1, RECORD, 0, 0])?);
            r.push(reg(g, [du, 0, 0, ENTRIES, 1, RECORD, 1, 0])?);
            g.write(DATA + 0x800, &[0; ATTRIBUTE_LEN as usize]);
            r.push(reg(g, [du, 0, 0, ENTRIES, 1, DATA + 0x800, 0, 0])?);
            // Unmapped entries, a null record, an unmapped buffer and one
            // past its mapping's end (EFAULT x4).
            r.push(reg(g, [du, 0, 0, HOLE, 1, RECORD, 0, 0])?);
            r.push(reg(g, [du, 0, 0, ENTRIES, 1, 0, 0, 0])?);
            r.push(g.register(d, 0, &[HOLE])?);
            r.push(g.register(d, 0, &[FRAME + 4096 - 256])?);
            // All or none: the second buffer fails, so the first is not
            // left registered and both register next (EFAULT, 0); again is
            // EBUSY.
            r.push(g.register(d, 0, &[FRAME, HOLE])?);
            r.push(g.register(d, 0, &[FRAME, FRAME + FRAME_BYTES])?);
            r.push(g.register(d, 1, &[FRAME])?);
            // Flips: an out-of-range, a negative other than blank and an
            // unregistered index (EINVAL x3).
            r.push(g.flip(d, 99, 0)?);
            r.push(g.flip(d, -2, 0)?);
            r.push(g.flip(d, 2, 0)?);
            // A read-only status record (EFAULT).
            r.push(g.call(DisplayFlipStatus, &[du, ROM])?);
            // Unregistering another set (EINVAL) keeps the buffers, which
            // flip under any flip mode: the mode is not interpreted.
            r.push(g.call(DisplayUnregisterBuffers, &[du, 1])?);
            r.push(g.flip(d, 1, 0)?);
            r.push(g.call(DisplaySubmitFlip, &[du, 1, u64::from(u32::MAX), 0])?);
            // A closed handle is stale (EBADF x2).
            r.push(g.call(DisplayClose, &[du])?);
            r.push(g.call(DisplayClose, &[du])?);
            r.push(g.flip(d, 0, 0)?);
            // Capacity: every display open, then EAGAIN.
            for _ in 0..MAX_DISPLAYS {
                assert!(g.open()? > 0);
            }
            r.push(g.open()?);
            Ok::<_, Error>(r)
        });
        s.run(|| worker.is_finished()).unwrap();
        let r = worker.join().unwrap().unwrap();
        let (ebadf, einval, efault) = (err(Errno::EBADF), err(Errno::EINVAL), err(Errno::EFAULT));
        let expected = [
            [einval; 4].as_slice(),
            &[ebadf; 6],
            &[einval; 5],
            &[efault; 2],
            &[einval; 8],
            &[efault; 4],
            &[efault, 0, err(Errno::EBUSY)],
            &[einval; 3],
            &[efault],
            &[einval, 0, 0],
            &[0, ebadf, ebadf],
            &[err(Errno::EAGAIN)],
        ]
        .concat();
        assert_eq!(r, expected);
        s.finish();
    });
}

#[cfg(feature = "gpu")]
/// Submits a marker write, then `submit` does something the provider
/// refuses. The session stops, whatever the refusal, since the guest
/// ignores a submission's answer; the marker is published only if
/// `published` (the refused submission's commands ran up to the refused
/// one).
fn stops(submit: fn(&mut Guest) -> Result<i64, Error>, published: bool) {
    each_device(|m, provider| {
        let mut s = Session::with(&m, provider);
        let worker = s.spawn(submit);
        assert_eq!(
            s.run(|| worker.is_finished()),
            Err(Error::UnsupportedProfile)
        );
        assert_eq!(worker.join().unwrap(), Err(Error::Closed));
        let mut flag = [0; 4];
        m.read_exact(GuestVa(FLAG), &mut flag).unwrap();
        let expected = if published { 0xAB } else { 0 };
        assert_eq!(u32::from_le_bytes(flag), expected);
        s.finish();
    });
}

#[cfg(feature = "gpu")]
fn marked(commands: &[u32]) -> Vec<u32> {
    [write_data(FLAG, &[0xAB]), commands.to_vec()].concat()
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn a_draw_the_executor_refuses_stops_the_session_after_earlier_commands() {
    stops(
        |g| {
            g.draw(&marked(
                &[
                    packet(op::NUM_INSTANCES, &[1]),
                    packet(op::DRAW_INDEX_AUTO, &[3, 2]),
                ]
                .concat(),
            ))
        },
        true,
    );
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn malformed_commands_stop_the_session_before_anything_runs() {
    stops(
        |g| g.compute(0x20, &marked(&packet(op::DISPATCH_DIRECT, &[1, 1]))),
        false,
    );
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn a_refused_submission_record_or_queue_stops_the_session_before_anything_runs() {
    // Each would be a guest error the title never reads.
    stops(|g| g.compute(0x24, &marked(&release(FLAG, 1))), false);
    stops(
        |g| {
            g.record(&marked(&release(FLAG, 1)), 1);
            g.call(Service::GpuSubmitDraw, &[SUBMIT])
        },
        false,
    );
    stops(|g| g.call(Service::GpuSubmitDraw, &[0]), false);
    stops(|g| g.call(Service::GpuSubmitCompute, &[0x20, HOLE]), false);
    // An unmapped command buffer: decoding refuses it before anything runs.
    stops(
        |g| {
            let mut record = [0; SUBMISSION_LEN as usize];
            record[..8].copy_from_slice(&HOLE.to_le_bytes());
            record[8] = 4;
            g.write(SUBMIT, &record);
            g.call(Service::GpuSubmitDraw, &[SUBMIT])
        },
        false,
    );
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn a_provider_over_another_address_space_is_refused() {
    // The provider runs over its own fresh memory, not the session's.
    each_device(|_other, provider| {
        let m = memory();
        let mut s = Session::with(&m, provider);
        let worker = s.spawn(|g| g.open());
        assert_eq!(s.run(|| worker.is_finished()), Err(Error::StaleCapability));
        assert_eq!(worker.join().unwrap(), Err(Error::Closed));
        assert_eq!(s.provider().open_display(), Ok(1), "nothing was opened");
        s.finish();
    });
}

/// Threaded: one guest renders and flips frames while another polls the
/// flip status, through epochs that serve both guests' calls. Each record
/// the reader gets names the frame whose argument and buffer it reports,
/// nothing is ever pending, and counts only grow, so the reader sees the
/// writer's flips in submission order across epochs. Within one sealed
/// epoch calls are served one at a time, so a torn record cannot occur by
/// construction.
#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn a_concurrent_status_reader_sees_whole_flips_in_order() {
    const FRAMES: u64 = 6;
    each_device(|m, provider| {
        let mut s = Session::with(&m, provider);
        // The display and buffer exist before either guest calls.
        let setup = s.spawn(|g| {
            let d = g.open()?;
            assert_eq!(g.attribute(BGRA, 0)?, 0);
            assert_eq!(g.register(d, 3, &[FRAME])?, 0);
            Ok::<_, Error>(d)
        });
        s.run(|| setup.is_finished()).unwrap();
        let d = setup.join().unwrap().unwrap();
        let writer = s.spawn(move |g| {
            for frame in 1..=FRAMES {
                g.draw(&self::frame(FRAME, frame as u32, frame as u32))?;
                g.flip(d, 3, frame as i64)?;
            }
            Ok::<_, Error>(())
        });
        let reader = s.spawn(move |g| {
            let mut seen = Vec::new();
            loop {
                let status = g.status(d)?;
                seen.push(status);
                if status.0 == FRAMES {
                    return Ok::<_, Error>(seen);
                }
            }
        });
        s.run(|| writer.is_finished() && reader.is_finished())
            .unwrap();
        writer.join().unwrap().unwrap();
        let seen = reader.join().unwrap().unwrap();
        for w in seen.windows(2) {
            assert!(w[0].0 <= w[1].0, "flip counts only grow: {seen:?}");
        }
        for &(flips, argument, pending, buffer) in &seen {
            assert_eq!(pending, 0);
            match flips {
                0 => assert_eq!((argument, buffer), (-1, -1)),
                n => assert_eq!((argument, buffer), (n as i64, 3)),
            }
        }
        s.finish();
    });
}

impl Guest {
    /// Creates an event queue and returns its handle.
    fn queue(&mut self) -> Result<u64, Error> {
        assert_eq!(self.call(Service::EventQueueCreate, &[QUEUE_OUT, 0])?, 0);
        Ok(u64::from_le_bytes(
            self.read(QUEUE_OUT, 8).try_into().unwrap(),
        ))
    }
    /// Registers `queue` for display `d`'s flips.
    fn flip_event(&mut self, queue: u64, d: i64) -> Result<i64, Error> {
        self.call(Service::DisplayAddFlipEvent, &[queue, d as u64, 0])
    }
    /// Waits on `queue` for one event (`poll`: a zero timeout, else none) and
    /// returns (RAX, errno word, 32-bit count).
    fn queue_wait(&mut self, queue: u64, poll: bool) -> Result<(i64, u32, u32), Error> {
        let errno = self.1;
        self.write(errno, &[0; 4]);
        self.write(COUNT, &[0xee; 4]);
        let timeout = if poll {
            self.write(QUEUE_OUT + 0x10, &0u32.to_le_bytes());
            QUEUE_OUT + 0x10
        } else {
            0
        };
        let rax = self.call(Service::EventQueueWait, &[queue, EVENTS, 1, COUNT, timeout])?;
        let word = |g: &mut Self, at| u32::from_le_bytes(g.read(at, 4).try_into().unwrap());
        Ok((rax, word(self, errno), word(self, COUNT)))
    }
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn each_accepted_flip_wakes_one_queue_wait_with_one_event() {
    const TIMEOUT: (i64, u32, u32) = (-1, Errno::ETIMEDOUT.0 as u32, 0);
    const EVENT: (i64, u32, u32) = (0, 0, 1);
    each_device(|m, provider| {
        let mut s = Session::with(&m, provider);
        let setup = s.spawn(|g| {
            let d = g.open()?;
            let q = g.queue()?;
            assert_eq!(g.flip_event(q, d)?, 0);
            // Again for the same display changes nothing.
            assert_eq!(g.flip_event(q, d)?, 0);
            // Nothing flipped yet: a poll times out with count 0.
            assert_eq!(g.queue_wait(q, true)?, TIMEOUT);
            Ok::<_, Error>((d, q))
        });
        s.run(|| setup.is_finished()).unwrap();
        let (d, q) = setup.join().unwrap().unwrap();
        // A waiter parks until a flip arrives; it is a blank flip here.
        let waiter = s.spawn(move |g| g.queue_wait(q, false));
        s.serve_until(|d| d.waits().waiting() == 1).unwrap();
        let flipper = s.spawn(move |g| g.flip(d, -1, 7));
        s.run(|| waiter.is_finished() && flipper.is_finished())
            .unwrap();
        assert_eq!(flipper.join().unwrap(), Ok(0));
        assert_eq!(waiter.join().unwrap(), Ok(EVENT));
        let rest = s.spawn(move |g| {
            let mut r = Vec::new();
            // Flips with no waiter coalesce into one pending event.
            g.flip(d, -1, 8)?;
            g.flip(d, -1, 9)?;
            r.push(g.queue_wait(q, true)?);
            r.push(g.queue_wait(q, true)?);
            // A refused flip triggers nothing.
            assert_eq!(g.flip(d, 5, 0)?, err(Errno::EINVAL));
            r.push(g.queue_wait(q, true)?);
            // Closing the display drops its pending event and registration.
            g.flip(d, -1, 10)?;
            assert_eq!(g.call(Service::DisplayClose, &[d as u64])?, 0);
            r.push(g.queue_wait(q, true)?);
            // A closed display, and a deleted queue, cannot be registered.
            assert_eq!(g.flip_event(q, d)?, err(Errno::EBADF));
            let again = g.open()?;
            assert_eq!(again, d, "handles are reused");
            g.flip(again, -1, 11)?;
            r.push(g.queue_wait(q, true)?);
            assert_eq!(g.flip_event(q, again)?, 0);
            assert_eq!(g.call(Service::EventQueueDelete, &[q])?, 0);
            assert_eq!(g.flip_event(q, again)?, err(Errno::EINVAL));
            // The deleted queue is forgotten: a flip reaches no dead handle.
            assert_eq!(g.flip(again, -1, 12)?, 0);
            Ok::<_, Error>(r)
        });
        s.run(|| rest.is_finished()).unwrap();
        assert_eq!(
            rest.join().unwrap().unwrap(),
            [EVENT, TIMEOUT, TIMEOUT, TIMEOUT, TIMEOUT]
        );
        s.finish();
    });
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn flip_events_outside_the_proven_shapes_stop_the_session() {
    // A second display on one queue, and user data the event would carry.
    for (other, udata) in [(true, 0), (false, 1)] {
        each_device(|m, provider| {
            let mut s = Session::with(&m, provider);
            let worker = s.spawn(move |g| {
                let (a, b) = (g.open()?, g.open()?);
                let q = g.queue()?;
                assert_eq!(g.flip_event(q, a)?, 0);
                let d = if other { b } else { a };
                g.call(Service::DisplayAddFlipEvent, &[q, d as u64, udata])
            });
            assert_eq!(
                s.run(|| worker.is_finished()),
                Err(Error::UnsupportedProfile)
            );
            assert_eq!(worker.join().unwrap(), Err(Error::Closed));
            s.finish();
        });
    }
}

#[test]
fn a_flip_event_without_a_provider_stops_the_session() {
    // Even for a handle that is no queue: the missing provider comes first.
    for valid in [true, false] {
        let m = memory();
        let mut s = Session::new(&m);
        let worker = s.spawn(move |g| {
            let q = g.queue()?;
            g.flip_event(if valid { q } else { q + 1 }, 1)
        });
        assert_eq!(
            s.run(|| worker.is_finished()),
            Err(Error::UnsupportedProfile),
            "valid {valid}"
        );
    }
}
