//! GPU submission and display services end to end (#141): guest threads
//! call through a canonical coordinator into the dispatcher and the
//! installed provider, which executes on Vulkan with validation and
//! synchronization validation on. Keys, NIDs, format words, records and
//! commands are authored; no target data is used. Only the tests without a
//! provider run without the `gpu` feature.
#![cfg_attr(not(feature = "gpu"), allow(dead_code))]
use super::*;

#[path = "dispatch_gpu_alias_tests.rs"]
mod alias_tests;
use crate::coordinator::{AddressMode, CheckedCanonicalPort, Participant, Reply, Wakeup};
use crate::services::ReadLimits;
use crate::services::preflight::{Import, check};
#[cfg(feature = "gpu")]
use nw_gpu::authoring::{copy, fill, packet, release, write_data};
#[cfg(feature = "gpu")]
use nw_gpu::pm4::op;
use nw_kernel::Kernel;
use nw_loader::container::linkage::Outcome as Linkage;
use nw_memory::{Backend, ByteRange, Memory, Protection};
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
/// The guest's command-buffer object the builders advance.
const CB: u64 = DATA + 0x500;
/// The object's out-of-space callback and its user data: guest values no
/// builder calls or changes.
const CALLBACK: u64 = 0xC0DE_0000_0000_1234;
const USER_DATA: u64 = 0x5EED_0000_0000_5678;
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
/// Room for padding longer than one maximal NOP.
const PADDING: u64 = 0x20_0040_0000;
/// The compute program of the compute-barrier test.
const CODE: u64 = 0x20_0050_0000;
const PADDING_BYTES: u64 = 0x28000;
/// Authored pixel-format words.
const RGBA: u64 = 0xA0A0_0000_0000_0001;
const BGRA: u64 = 0xB0B0_0000_0000_0002;
/// Authored words for the packed 10:10:10:2 and the half-float layouts.
const PACKED: u64 = 0xC0C0_0000_0000_0003;
const HALF: u64 = 0xD0D0_0000_0000_0004;
const SYSTEM: u64 = 0xff;
const LONG: Duration = Duration::from_secs(30);
/// The services in import order: import i is `GPU[i]`.
const GPU: [Service; 23] = [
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
    Service::GpuCommandFlip,
    Service::GpuCommandWaitSafe,
    Service::GpuCommandEvent,
    Service::GpuCommandNop,
    Service::GpuCommandStall,
    Service::GpuCommandSetNop,
    Service::GpuCommandComputeEvent,
    Service::GpuCommandComputeAcquire,
];
const NIDS: [&[u8]; 23] = [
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
    b"nid-cflip--",
    b"nid-csafe--",
    b"nid-cevent-",
    b"nid-cnop---",
    b"nid-cstall-",
    b"nid-csetnop",
    b"nid-aevent-",
    b"nid-aacq---",
];

fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// A command-buffer object as the guest initialises one, with the cursor
/// at `cursor`: begin, end, cursor, chunk end (= end), callback, user data
/// and `reserved` dwords, then padding.
fn object(begin: u64, cursor: u64, end: u64, reserved: u32) -> [u8; COMMAND_BUFFER_LEN as usize] {
    let mut o = [0; COMMAND_BUFFER_LEN as usize];
    for (i, field) in [begin, end, cursor, end, CALLBACK, USER_DATA]
        .into_iter()
        .enumerate()
    {
        o[i * 8..i * 8 + 8].copy_from_slice(&field.to_le_bytes());
    }
    o[0x30..0x34].copy_from_slice(&reserved.to_le_bytes());
    o
}

fn memory() -> Memory {
    memory_on(Backend::Host)
}

fn memory_on(backend: Backend) -> Memory {
    let m = Memory::with_backend(8 << 20, backend);
    for (base, protection) in [
        (DATA, Protection::ReadWrite),
        (ROM, Protection::Read),
        (COMMANDS, Protection::ReadWrite),
        (FRAME, Protection::ReadWrite),
        (SOURCE, Protection::ReadWrite),
        (FLAG, Protection::ReadWrite),
        (CODE, Protection::ReadWrite),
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
    let b = m.allocate(PADDING_BYTES as usize).unwrap();
    let range = ByteRange::new(GuestVa(PADDING), PADDING_BYTES).unwrap();
    m.map(range, b, 0, Protection::ReadWrite).unwrap();
    let source: Vec<u32> = (0..PIXELS as u32).map(|i| 0xFF00_0000 | i).collect();
    m.write_exact(GuestVa(SOURCE), &words(&source)).unwrap();
    m
}

#[cfg(feature = "gpu")]
/// Runs `test` once per supported device, with fresh memory and a provider
/// over it: a session's end closes its memory.
fn each_device(mut test: impl FnMut(Memory, Provider)) {
    let mut devices = 0;
    for (i, profile) in nw_vulkan::discover().unwrap().iter().enumerate() {
        let m = memory();
        let Ok(scheduler) = Scheduler::new(m.clone(), i, 8, 64 << 20) else {
            continue;
        };
        devices += 1;
        // Names the device each run used, so a log shows which GPUs a test
        // covered; a device whose scheduler does not open is skipped.
        eprintln!(
            "device {i}: vendor {:#06x} device {:#06x}",
            profile.vendor, profile.device
        );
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
    /// Initialises the command-buffer object at `CB` over `at..end`.
    fn begin(&mut self, at: u64, end: u64) {
        self.write(CB, &object(at, at, end, 0));
    }
    /// The command-buffer object's field at byte `offset`.
    fn field(&mut self, offset: u64) -> u64 {
        u64::from_le_bytes(self.read(CB + offset, 8).try_into().unwrap())
    }
    fn cursor(&mut self) -> u64 {
        self.field(0x10)
    }
    /// Submits the command buffer as the guest does: a submission record
    /// naming the object's begin and the dwords up to its cursor.
    fn submit_built(&mut self) -> Result<i64, Error> {
        self.built_record();
        self.call(Service::GpuSubmitDraw, &[SUBMIT])
    }
    /// [`Guest::submit_built`] on compute queue 0.
    fn submit_built_compute(&mut self) -> Result<i64, Error> {
        self.built_record();
        self.call(Service::GpuSubmitCompute, &[0x20, SUBMIT])
    }
    fn built_record(&mut self) {
        let begin = self.field(0);
        let dwords = (self.cursor() - begin) / 4;
        let mut record = [0; SUBMISSION_LEN as usize];
        record[..8].copy_from_slice(&begin.to_le_bytes());
        record[8..12].copy_from_slice(&(dwords as u32).to_le_bytes());
        self.write(SUBMIT, &record);
    }
    /// Writes `commands` at the cursor as the guest's own and advances the
    /// cursor past them.
    fn append(&mut self, commands: &[u32]) {
        let cursor = self.cursor();
        self.write(cursor, &words(commands));
        let next = cursor + commands.len() as u64 * 4;
        self.write(CB + 0x10, &next.to_le_bytes());
    }
    /// Pads the current chunk as the guest does: the dwords from the cursor
    /// to the chunk end less the reserved ones, clamped at 0.
    fn pad(&mut self) -> Result<i64, Error> {
        let room = (self.field(0x18) - self.cursor()) >> 2;
        let reserved = self.field(0x30) as u32;
        let dwords = room.saturating_sub(u64::from(reserved));
        self.call(Service::GpuCommandNop, &[CB, dwords])
    }
    /// Appends a compute acquire of `cache` over `size` bytes at `base` to
    /// the object at `CB`, with the poll interval the call passes.
    fn acquire(&mut self, cache: u64, base: u64, size: u64) -> Result<i64, Error> {
        let args = [CB, cache, base, size, 0x190];
        self.call(Service::GpuCommandComputeAcquire, &args)
    }
    fn set_flip(&mut self, d: i64, index: i64, mode: u64, argument: i64) -> Result<i64, Error> {
        let args = [CB, d as u64, index as u64, mode, argument as u64];
        self.call(Service::GpuCommandFlip, &args)
    }
    /// Writes a frame's commands (see `frame`) for buffer `index` as the
    /// guest's own, then through the builders a wait until it is safe, the
    /// metadata flushes, the partial flushes, a parser stall and a flip of
    /// it with `argument`, pads the chunk up to its two reserved dwords and
    /// submits the whole buffer. Each builder answers its packet's address.
    #[cfg(feature = "gpu")]
    fn build_frame(&mut self, d: i64, index: i64, value: u32, argument: i64) -> Result<i64, Error> {
        use Service::*;
        let commands = frame(FRAME + index as u64 * FRAME_BYTES, value, value);
        self.write(COMMANDS, &words(&commands));
        let start = COMMANDS + commands.len() as u64 * 4;
        self.write(CB, &object(COMMANDS, start, COMMANDS + 4096, 2));
        let mut built = vec![self.call(GpuCommandWaitSafe, &[CB, d as u64, index as u64])?];
        for event in [0x2e, 0x2c, 0x0f, 0x10, 0x07] {
            built.push(self.call(GpuCommandEvent, &[CB, event, 0])?);
        }
        built.push(self.call(GpuCommandStall, &[CB])?);
        built.push(self.set_flip(d, index, 8, argument)?);
        built.push(self.pad()?);
        // The bytes before each call: nothing, five events, the stall and
        // the flip came before the padding.
        let lens = [0u64, 0, 8, 8, 8, 8, 8, 8, 28];
        let expected: Vec<i64> = lens
            .iter()
            .scan(start, |at, len| {
                *at += len;
                Some(*at as i64)
            })
            .collect();
        assert_eq!(built, expected);
        assert_eq!(self.cursor(), COMMANDS + 4096 - 8, "padded to the reserve");
        self.submit_built()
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
        let formats = [
            (RGBA, PixelFormat::Rgba8),
            (BGRA, PixelFormat::Bgra8),
            (PACKED, PixelFormat::Rgb10A2),
            (HALF, PixelFormat::Rgba16f),
        ];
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
    // The builders answer addresses and never an error.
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
    let cb = Arg::Buffer {
        len: Len::Fixed(0x38),
        null: Null::Rejected,
        write: true,
    };
    let expected: [(Service, &[Arg]); 19] = [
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
        (Service::GpuCommandFlip, &[cb, i32_, i32_, i32_, i64_]),
        (Service::GpuCommandWaitSafe, &[cb, i32_, i32_]),
        (Service::GpuCommandEvent, &[cb, u32_, u32_]),
        (Service::GpuCommandNop, &[cb, u32_]),
        (Service::GpuCommandStall, &[cb]),
        (Service::GpuCommandSetNop, &[u64_, u32_]),
        (Service::GpuCommandComputeEvent, &[cb, u32_, u32_]),
        (
            Service::GpuCommandComputeAcquire,
            &[cb, u32_, u64_, u64_, u32_],
        ),
    ];
    // A builder answers a guest address.
    let address = Ret::Int {
        width: Width::W64,
        signed: false,
    };
    assert_eq!(GPU.map(Service::is_gpu)[..10], [true; 10]);
    assert!(!Service::GpuDebugRegister.is_gpu(), "needs no provider");
    assert_eq!(Service::ALL.iter().filter(|s| s.is_gpu()).count(), 10);
    // The builders need no provider either, and are the only commands.
    assert_eq!(GPU.map(Service::is_command)[15..], [true; 8]);
    assert!(GPU[15..].iter().all(|s| !s.is_gpu()));
    assert_eq!(Service::ALL.iter().filter(|s| s.is_command()).count(), 8);
    assert_eq!(COMMAND_BUFFER_LEN, 0x38);
    for (service, args) in expected {
        let signature = service.signature();
        let ret = if service.is_command() {
            address
        } else {
            status
        };
        assert_eq!((signature.args, signature.ret), (args, ret), "{service:?}");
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

/// The packed 10:10:10:2 and half-float words, bound like the 8-bit ones:
/// each registers a buffer of its own size (4 and 8 bytes a pixel), which a
/// submission renders, the guest reads back and a flip shows.
#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn packed_and_half_float_buffers_register_at_their_size_render_and_flip() {
    // Byte offsets in the 4 KiB frame mapping, and bytes per 16x8 buffer.
    const PACKED_AT: u64 = FRAME;
    const HALF_AT: u64 = FRAME + 1024;
    const HALF_BYTES: u32 = 2 * FRAME_BYTES as u32;
    // 512 bytes before the mapping's end: room for a 4-byte-pixel buffer,
    // not an 8-byte one.
    const TAIL: u64 = FRAME + 4096 - FRAME_BYTES;
    each_device(|m, provider| {
        let mut s = Session::with(&m, provider);
        let worker = s.spawn(|g| {
            let mut r = Vec::new();
            let d = g.open()?;
            r.push(g.attribute(PACKED, 0)?);
            r.push(g.register(d, 0, &[PACKED_AT])?);
            r.push(g.register(d, 2, &[TAIL])?);
            r.push(g.attribute(HALF, 0)?);
            r.push(g.register(d, 1, &[HALF_AT])?);
            r.push(g.register(d, 3, &[TAIL])?);
            let render = [
                copy(SOURCE, PACKED_AT, FRAME_BYTES as u32),
                copy(SOURCE, HALF_AT, HALF_BYTES),
                release(FLAG, 7),
            ]
            .concat();
            r.push(g.compute(0x20, &render)?);
            let source = g.read(SOURCE, HALF_BYTES as usize);
            assert_eq!(g.read(PACKED_AT, FRAME_BYTES as usize), source[..512]);
            assert_eq!(g.read(HALF_AT, HALF_BYTES as usize), source);
            r.push(g.flip(d, 0, 10)?);
            let packed = g.status(d)?;
            r.push(g.flip(d, 1, 11)?);
            let half = g.status(d)?;
            Ok::<_, Error>((d as u32, r, packed, half))
        });
        s.run(|| worker.is_finished()).unwrap();
        let (d, r, packed, half) = worker.join().unwrap().unwrap();
        let efault = err(Errno::EFAULT);
        assert_eq!(r, [0, 0, 0, 0, 0, efault, 0, 0, 0]);
        assert_eq!((packed, half), ((1, 10, 0, 0), (2, 11, 0, 1)));
        let format = |p: &mut Provider, i| p.attributes(d, i).map(|a| a.format);
        let p = s.provider();
        assert_eq!(format(p, 0), Ok(PixelFormat::Rgb10A2));
        assert_eq!(format(p, 1), Ok(PixelFormat::Rgba16f));
        assert_eq!(format(p, 2), Ok(PixelFormat::Rgb10A2));
        assert!(format(p, 3).is_err(), "the refused half-float tail");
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
    concurrent_status_reader(false);
}

/// As `a_concurrent_status_reader_sees_whole_flips_in_order`, with each
/// flip built into the frame's command buffer instead of submitted after it.
#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn a_concurrent_status_reader_sees_built_flips_in_order() {
    concurrent_status_reader(true);
}

#[cfg(feature = "gpu")]
fn concurrent_status_reader(built: bool) {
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
                if built {
                    // Buffer 3 lies at FRAME: registration started there.
                    let commands = self::frame(FRAME, frame as u32, frame as u32);
                    g.write(COMMANDS, &words(&commands));
                    let start = COMMANDS + commands.len() as u64 * 4;
                    g.write(CB, &object(COMMANDS, start, COMMANDS + 4096, 0));
                    assert_eq!(g.set_flip(d, 3, 9, frame as i64)?, start as i64);
                    assert_eq!(g.submit_built()?, 0);
                } else {
                    g.draw(&self::frame(FRAME, frame as u32, frame as u32))?;
                    g.flip(d, 3, frame as i64)?;
                }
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
    });
}

/// The words a flip appends: the 7-dword NOP header, "NWFL", the display,
/// the buffer index, the mode and the argument (low dword first).
fn flip_words(d: u32, index: i32, mode: u32, argument: u64) -> [u32; 7] {
    let (low, high) = (argument as u32, (argument >> 32) as u32);
    [0xC005_1000, 0x4E57_464C, d, index as u32, mode, low, high]
}

/// The two-dword `EVENT_WRITE` header.
const EVENT_HEADER: u32 = 0xC000_4600;
/// The two-dword `PFP_SYNC_ME` header.
const STALL_HEADER: u32 = 0xC000_4200;
/// The one-dword NOP.
const NOP_1: u32 = 0xFFFF_1000;
/// Bytes the builder tests prefill the command buffer with, so that every
/// byte a builder writes or leaves is visible.
const STALE: u8 = 0xAB;
const STALE_WORD: u32 = u32::from_ne_bytes([STALE; 4]);

/// Runs `body` as one guest thread of a session without a provider (the
/// builders need none) over memory whose command buffer is prefilled with
/// [`STALE`], and answers its result and the memory.
fn without_device<T: Send + 'static>(
    body: impl FnOnce(&mut Guest) -> Result<T, Error> + Send + 'static,
) -> (Result<(), Error>, Result<T, Error>, Memory) {
    without_device_on(Backend::Host, body)
}

/// [`without_device`] over memory of `backend`.
fn without_device_on<T: Send + 'static>(
    backend: Backend,
    body: impl FnOnce(&mut Guest) -> Result<T, Error> + Send + 'static,
) -> (Result<(), Error>, Result<T, Error>, Memory) {
    let m = memory_on(backend);
    m.write_exact(GuestVa(COMMANDS), &[STALE; 4096]).unwrap();
    let mut s = Session::new(&m);
    let worker = s.spawn(body);
    let run = s.run(|| worker.is_finished());
    (run, worker.join().unwrap(), m)
}

#[test]
fn builders_append_their_packets_and_advance_the_cursor() {
    use Service::*;
    let start = COMMANDS + 0x40;
    let (run, result, _) = without_device(move |g| {
        g.write(CB, &object(COMMANDS, start, COMMANDS + 0x200, 0));
        let mut r = vec![g.call(GpuCommandEvent, &[CB, 0x2e, 0])?];
        // Nothing is appended: the cursor does not move.
        r.push(g.call(GpuCommandWaitSafe, &[CB, 1, 0])?);
        assert_eq!(g.cursor(), start + 8);
        r.push(g.set_flip(1, 0, 8, 0x1_0000_0002)?);
        // A 32-bit argument's upper bits are not part of it.
        r.push(g.set_flip(2 | 0xFF << 32, -1, 9 | 0xFF << 32, -1)?);
        r.push(g.call(GpuCommandEvent, &[CB, 0x2c | 0xFF << 32, 0xFF << 32])?);
        for event in [0x0f, 0x10, 0x07] {
            r.push(g.call(GpuCommandEvent, &[CB, event, 0])?);
        }
        r.push(g.call(GpuCommandStall, &[CB])?);
        // No padding, then one and three dwords of it.
        r.push(g.call(GpuCommandNop, &[CB, 0xFF << 32])?);
        r.push(g.call(GpuCommandNop, &[CB, 1])?);
        r.push(g.call(GpuCommandNop, &[CB, 3])?);
        let object = g.read(CB, COMMAND_BUFFER_LEN as usize);
        Ok((r, object, g.read(COMMANDS, 0x200)))
    });
    run.unwrap();
    let (r, after, buffer) = result.unwrap();
    // Each builder answers where its packet starts: the cursor before it.
    let lens = [0u64, 8, 0, 28, 28, 8, 8, 8, 8, 8, 0, 4];
    let answers: Vec<i64> = lens
        .iter()
        .scan(start, |at, len| {
            *at += len;
            Some(*at as i64)
        })
        .collect();
    assert_eq!(r, answers);
    // Only the cursor moved: begin, end, chunk end, callback, user data and
    // the reserved count are as the guest left them.
    assert_eq!(after, object(COMMANDS, start + 120, COMMANDS + 0x200, 0));
    let expected = [
        &[EVENT_HEADER, 0x2e][..],
        &flip_words(1, 0, 8, 0x1_0000_0002),
        &flip_words(2, -1, 9, u64::MAX),
        &[EVENT_HEADER, 0x2c],
        &[
            EVENT_HEADER,
            0x40f,
            EVENT_HEADER,
            0x410,
            EVENT_HEADER,
            0x407,
        ],
        &[STALL_HEADER, 0],
        &[NOP_1],
        // A NOP's header and first payload dword; the rest is skipped and
        // keeps its bytes.
        &[0xC001_1000, 0, STALE_WORD],
    ]
    .concat();
    assert_eq!(buffer[0x40..0x40 + 120], words(&expected));
    // Nothing outside the appended packets was written.
    assert!(
        buffer[..0x40]
            .iter()
            .chain(&buffer[0x40 + 120..])
            .all(|&b| b == STALE)
    );
}

#[test]
fn builders_reject_canonical_object_aliases_but_allow_adjacent_bytes() {
    const ALIAS: u64 = 0x40_0000_0000;
    // Beginning, cursor, callback and reserved fields overlap. Exact
    // adjacency on either side is safe even in the same backing.
    for (delta, overlap) in [
        (0i64, true),
        (0x10, true),
        (0x20, true),
        (0x30, true),
        (-8, false),
        (0x38, false),
    ] {
        let m = memory();
        let mapping = m
            .resolve(ByteRange::new(GuestVa(DATA), 4096).unwrap())
            .unwrap();
        let lease = m.try_lease_read(mapping).unwrap();
        let (backing, _) = lease.backing_version().unwrap();
        drop(lease);
        m.map(
            ByteRange::new(GuestVa(ALIAS), 4096).unwrap(),
            backing,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
        let cursor = (ALIAS + (CB - DATA)).checked_add_signed(delta).unwrap();
        let before = object(COMMANDS, cursor, cursor + 0x100, 0);
        m.write_exact(GuestVa(CB), &before).unwrap();
        let mut s = Session::new(&m);
        let worker = s.spawn(|g| {
            let answer = g.call(Service::GpuCommandEvent, &[CB, 0x2e, 0])?;
            Ok::<_, Error>((answer, g.read(CB, COMMAND_BUFFER_LEN as usize)))
        });
        let run = s.run(|| worker.is_finished());
        let answer = worker.join().unwrap();
        if overlap {
            assert_eq!(run, Err(Error::UnsupportedProfile), "delta {delta}");
            assert_eq!(answer, Err(Error::Closed));
            let mut after = [0; COMMAND_BUFFER_LEN as usize];
            m.read_exact(GuestVa(CB), &mut after).unwrap();
            assert_eq!(before, after, "refusal must not modify aliased object");
        } else {
            assert_eq!(run, Ok(()));
            let (answer, after) = answer.unwrap();
            assert_eq!(answer, cursor as i64);
            assert_eq!(after, object(COMMANDS, cursor + 8, cursor + 0x100, 0));
        }
    }
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn built_flips_notify_each_display_and_each_parked_waiter() {
    const EVENT: (i64, u32, u32) = (0, 0, 1);
    const TIMEOUT: (i64, u32, u32) = (-1, Errno::ETIMEDOUT.0 as u32, 0);
    each_device(|m, provider| {
        let mut s = Session::with(&m, provider);
        let setup = s.spawn(|g| {
            let a = g.open()?;
            let b = g.open()?;
            let qa = g.queue()?;
            let qb = g.queue()?;
            assert_eq!(g.flip_event(qa, a)?, 0);
            assert_eq!(g.flip_event(qb, b)?, 0);
            Ok::<_, Error>((a, b, qa, qb))
        });
        s.run(|| setup.is_finished()).unwrap();
        let (a, b, qa, qb) = setup.join().unwrap().unwrap();
        let first = s.spawn(move |g| g.queue_wait(qa, false));
        s.serve_until(|d| d.waits().waiting() == 1).unwrap();
        let second = s.spawn(move |g| g.queue_wait(qa, false));
        s.serve_until(|d| d.waits().waiting() == 2).unwrap();
        let flipper = s.spawn(move |g| {
            g.begin(COMMANDS, COMMANDS + 4096);
            g.set_flip(a, -1, 8, 1)?;
            g.set_flip(b, -1, 8, 2)?;
            g.set_flip(a, -1, 8, 3)?;
            g.set_flip(b, -1, 8, 4)?;
            g.submit_built()
        });
        s.run(|| flipper.is_finished()).unwrap();
        assert_eq!(flipper.join().unwrap(), Ok(0));
        assert_eq!(s.dispatcher.waits().waiting(), 0, "one wake per built flip");
        assert_eq!(first.join().unwrap(), Ok(EVENT));
        assert_eq!(second.join().unwrap(), Ok(EVENT));
        let polls = s.spawn(move |g| {
            // Both a-flips were consumed; b's two flips coalesced once.
            Ok::<_, Error>([
                g.queue_wait(qa, true)?,
                g.queue_wait(qb, true)?,
                g.queue_wait(qb, true)?,
            ])
        });
        s.run(|| polls.is_finished()).unwrap();
        assert_eq!(polls.join().unwrap().unwrap(), [TIMEOUT, EVENT, TIMEOUT]);
        s.finish();
    });
}

/// The bounds are inclusive and the guest's own: a packet may end exactly
/// at the chunk end less the reserved dwords, just before its object or
/// start just after it, and padding fills exactly what the guest counts.
#[test]
fn builders_fill_up_to_the_reserve_and_around_their_object() {
    let (run, result, _) = without_device(|g| {
        let event = |g: &mut Guest| g.call(Service::GpuCommandEvent, &[CB, 0x2e, 0]);
        let mut cursors = Vec::new();
        // Two reserved dwords: the flip ends exactly at the reserve.
        g.write(CB, &object(COMMANDS, COMMANDS, COMMANDS + 36, 2));
        g.set_flip(1, 0, 8, 0)?;
        cursors.push(g.cursor());
        // A full chunk still takes no padding and nothing.
        assert_eq!(g.pad()?, (COMMANDS + 28) as i64);
        assert_eq!(
            g.call(Service::GpuCommandWaitSafe, &[CB, 1, 0])?,
            (COMMANDS + 28) as i64
        );
        cursors.push(g.cursor());
        // A cursor inside the reserve: the guest's clamped padding (none)
        // and an empty packet are still answered, with nothing written.
        let inside = object(COMMANDS, COMMANDS + 0x80, COMMANDS + 0x100, 0x30);
        g.write(CB, &inside);
        assert_eq!(g.pad()?, (COMMANDS + 0x80) as i64);
        assert_eq!(
            g.call(Service::GpuCommandWaitSafe, &[CB, 1, 0])?,
            (COMMANDS + 0x80) as i64
        );
        assert_eq!(g.read(CB, COMMAND_BUFFER_LEN as usize), inside);
        assert_eq!(g.read(COMMANDS + 28, 0xe4), [STALE; 0xe4]);
        g.begin(CB - 8, CB + 0x100);
        event(g)?;
        cursors.push(g.cursor());
        g.write(
            CB,
            &object(CB, CB + COMMAND_BUFFER_LEN as u64, CB + 0x100, 0),
        );
        event(g)?;
        cursors.push(g.cursor());
        // The guest's padding: 63 dwords of room less 3 reserved.
        g.write(CB, &object(COMMANDS, COMMANDS + 0x104, COMMANDS + 0x200, 3));
        assert_eq!(g.pad()?, (COMMANDS + 0x104) as i64);
        cursors.push(g.cursor());
        let packets = (
            g.read(COMMANDS, 28),
            g.read(CB - 8, 8),
            g.read(CB + COMMAND_BUFFER_LEN as u64, 8),
            g.read(COMMANDS + 0x104, 0x100),
        );
        Ok((cursors, packets))
    });
    run.unwrap();
    let (cursors, packets) = result.unwrap();
    let after_object = CB + COMMAND_BUFFER_LEN as u64;
    assert_eq!(
        cursors,
        [
            COMMANDS + 28,
            COMMANDS + 28,
            CB,
            after_object + 8,
            COMMANDS + 0x200 - 12
        ]
    );
    assert_eq!(packets.0, words(&flip_words(1, 0, 8, 0)));
    assert_eq!(packets.1, words(&[EVENT_HEADER, 0x2e]));
    assert_eq!(packets.2, packets.1);
    // One 60-dword NOP, then the reserve untouched.
    let mut padded = vec![STALE_WORD; 64];
    padded[..2].copy_from_slice(&[0xC03A_1000, 0]);
    assert_eq!(packets.3, words(&padded));
}

#[test]
fn set_nop_writes_nops_at_an_address_and_answers_it() {
    let set =
        |g: &mut Guest, at: u64, dwords: u64| g.call(Service::GpuCommandSetNop, &[at, dwords]);
    let (run, result, _) = without_device(move |g| {
        let object = g.read(CB, COMMAND_BUFFER_LEN as usize);
        let r = [
            set(g, COMMANDS + 8, 5)?,
            set(g, COMMANDS + 0x40, 1 | 0xFF << 32)?,
            // Nothing to write, so nothing is checked.
            set(g, COMMANDS + 0x80, 0)?,
            set(g, 0, 0)?,
        ];
        // No command-buffer object is read or written.
        assert_eq!(g.read(CB, COMMAND_BUFFER_LEN as usize), object);
        Ok((r, g.read(COMMANDS, 0x100)))
    });
    run.unwrap();
    let (r, buffer) = result.unwrap();
    assert_eq!(
        r,
        [COMMANDS + 8, COMMANDS + 0x40, COMMANDS + 0x80, 0].map(|a| a as i64)
    );
    let mut expected = vec![STALE_WORD; 0x40];
    expected[2..4].copy_from_slice(&[0xC003_1000, 0]);
    expected[0x10] = NOP_1;
    assert_eq!(buffer, words(&expected));
}

/// Padding longer than one NOP, through both NOP services: maximal NOPs,
/// then the rest, each with only its header and first payload dword
/// written.
#[test]
fn long_padding_is_maximal_nops_then_the_rest() {
    const MAX: u64 = 0x4000;
    let second = PADDING + 0x14000;
    let (run, result, _) = without_device(move |g| {
        g.write(PADDING, &vec![STALE; PADDING_BYTES as usize]);
        let set = g.call(Service::GpuCommandSetNop, &[PADDING, MAX + 5])?;
        g.write(CB, &object(second, second, PADDING + PADDING_BYTES, 0));
        let nop = g.call(Service::GpuCommandNop, &[CB, MAX + 1])?;
        Ok((
            set,
            nop,
            g.cursor(),
            g.read(PADDING, PADDING_BYTES as usize),
        ))
    });
    run.unwrap();
    let (set, nop, cursor, bytes) = result.unwrap();
    assert_eq!((set, nop), (PADDING as i64, second as i64));
    assert_eq!(cursor, second + (MAX + 1) * 4);
    let mut expected = vec![STALE_WORD; PADDING_BYTES as usize / 4];
    let mut put = |at: u64, values: &[u32]| {
        let i = ((at - PADDING) / 4) as usize;
        expected[i..i + values.len()].copy_from_slice(values);
    };
    // 0x4000 dwords (count 0x3FFE), then 5; then 0x4000 and the one-dword
    // NOP.
    put(PADDING, &[0xFFFE_1000, 0]);
    put(PADDING + MAX * 4, &[0xC003_1000, 0]);
    put(second, &[0xFFFE_1000, 0]);
    put(second + MAX * 4, &[NOP_1]);
    assert!(bytes == words(&expected));
}

/// What the guest submits after building decodes from its own submission
/// record as the commands it built: the padding is skipped, the events,
/// the stall and the flip are in place, and the stale bytes the padding
/// covers do not turn into a flip.
#[test]
fn a_built_command_buffer_decodes_from_its_submission_record() {
    use nw_gpu::builder::Flip;
    use nw_gpu::decode::{Op, Queue};
    let (run, result, _) = without_device(|g| {
        // A stale flip lies where the padding goes.
        g.write(COMMANDS + 0x2c, &words(&flip_words(1, 0, 8, 0)));
        g.write(CB, &object(COMMANDS, COMMANDS, COMMANDS + 0x100, 2));
        g.call(Service::GpuCommandEvent, &[CB, 0x10, 0])?;
        g.call(Service::GpuCommandStall, &[CB])?;
        g.set_flip(1, 2, 9, 7)?;
        g.call(Service::GpuCommandWaitSafe, &[CB, 1, 2])?;
        assert_eq!(g.pad()?, (COMMANDS + 0x2c) as i64);
        // The record names what the guest would submit.
        let begin = g.field(0);
        let dwords = (g.cursor() - begin) / 4;
        Ok((begin, dwords, g.read(begin, dwords as usize * 4)))
    });
    run.unwrap();
    let (begin, dwords, bytes) = result.unwrap();
    assert_eq!((begin, dwords), (COMMANDS, 0x100 / 4 - 2));
    // A session's end closes its memory: decode a copy at the same address.
    let m = memory();
    m.write_exact(GuestVa(begin), &bytes).unwrap();
    let decoded =
        nw_gpu::decode::decode(&m, Queue::Graphics, GuestVa(begin), dwords as u32).unwrap();
    let ops: Vec<_> = decoded.commands.into_iter().map(|c| c.op).collect();
    let flip = Flip {
        display: 1,
        index: 2,
        mode: 9,
        argument: 7,
    };
    assert_eq!(ops, [Op::Event { event: 0x10 }, Op::Flip(flip)]);
}

/// The `ACQUIRE_MEM` header (7 payload dwords).
const ACQUIRE_HEADER: u32 = 0xC006_5800;

/// The compute builders over the same object, on both memory backends:
/// the compute partial flush, then acquires over all of memory and over a
/// range, each at the cursor, answered with its address, with only the
/// cursor moved. The built buffer decodes on the compute queue as the
/// barrier it stands for.
#[test]
fn compute_builders_append_the_compute_barrier() {
    use Service::*;
    use nw_gpu::decode::{Op, Queue};
    let start = COMMANDS + 0x40;
    for backend in [Backend::Model, Backend::Host] {
        let (run, result, _) = without_device_on(backend, move |g| {
            g.write(CB, &object(COMMANDS, start, COMMANDS + 0x200, 0));
            let mut r = vec![g.call(GpuCommandComputeEvent, &[CB, 7, 0])?];
            r.push(g.acquire(0x380, 0, 0)?);
            // A 32-bit argument's upper bits are not part of it.
            let args = [CB, 0x2_0380 | 0x20 | 0xFF << 32, 0, 0, 0x190 | 0xFF << 32];
            r.push(g.call(GpuCommandComputeAcquire, &args)?);
            r.push(g.call(GpuCommandComputeEvent, &[CB, 7 | 0xFF << 32, 0xFF << 32])?);
            // A range that widens to whole 256-byte units.
            r.push(g.acquire(0x2_D388, 0x20_0001_2345, 0x1000)?);
            let object = g.read(CB, COMMAND_BUFFER_LEN as usize);
            Ok((r, object, g.read(COMMANDS, 0x200)))
        });
        run.unwrap();
        let (r, after, buffer) = result.unwrap();
        let lens = [0u64, 8, 32, 32, 8];
        let answers: Vec<i64> = lens
            .iter()
            .scan(start, |at, len| {
                *at += len;
                Some(*at as i64)
            })
            .collect();
        assert_eq!(r, answers, "{backend:?}");
        assert_eq!(
            after,
            object(COMMANDS, start + 112, COMMANDS + 0x200, 0),
            "{backend:?}: only the cursor moved"
        );
        let whole = |cache| [ACQUIRE_HEADER, 0, u32::MAX, 0xFF_FFFF, 0, 0, 0x190, cache];
        let expected = [
            &[EVENT_HEADER, 0x407][..],
            &whole(0x380),
            &whole(0x2_03A0),
            &[EVENT_HEADER, 0x407],
            // 0x20_0001_2300 to 0x20_0001_3400: 0x11 units.
            &[ACQUIRE_HEADER, 0, 0x11, 0, 0x2000_0123, 0, 0x190, 0x2_D388],
        ]
        .concat();
        assert_eq!(buffer[0x40..0x40 + 112], words(&expected), "{backend:?}");
        assert!(
            buffer[..0x40]
                .iter()
                .chain(&buffer[0x40 + 112..])
                .all(|&b| b == STALE),
            "{backend:?}: nothing else written"
        );
        // A session's end closes its memory: decode a copy of what the
        // guest would submit.
        let m = memory_on(backend);
        m.write_exact(GuestVa(start), &buffer[0x40..0x40 + 112])
            .unwrap();
        let decoded = nw_gpu::decode::decode(&m, Queue::Compute, GuestVa(start), 28).unwrap();
        let ops: Vec<_> = decoded.commands.into_iter().map(|c| c.op).collect();
        let event = Op::Event { event: 7 };
        assert_eq!(
            ops,
            [event.clone(), Op::Acquire, Op::Acquire, event, Op::Acquire]
        );
    }
}

/// A builder that cannot append exactly what was asked stops the session
/// with nothing written: the title reads no builder answer as an error, so
/// an error would drop the command from the submission, and a full chunk
/// would need the guest's own callback.
#[test]
fn builder_refusals_stop_the_session_with_nothing_written() {
    use Service::*;
    type Call = fn(&mut Guest) -> Result<i64, Error>;
    let flip: Call = |g| g.set_flip(1, 0, 8, 0);
    let event: Call = |g| g.call(GpuCommandEvent, &[CB, 0x2e, 0]);
    let nop: Call = |g| g.call(GpuCommandNop, &[CB, 0]);
    let room = |cursor, end| Some(object(COMMANDS, cursor, end, 0));
    let some = room(COMMANDS, COMMANDS + 0x100);
    let cases: [(Option<[u8; COMMAND_BUFFER_LEN as usize]>, Call); 44] = [
        // A compute event other than the compute partial flush, or with a
        // non-zero last argument.
        (some, |g| g.call(GpuCommandComputeEvent, &[CB, 0x0f, 0])),
        (some, |g| g.call(GpuCommandComputeEvent, &[CB, 0x2e, 0])),
        (some, |g| g.call(GpuCommandComputeEvent, &[CB, 0x07, 1])),
        // An acquire with a cache action outside the set (an L0 instruction
        // invalidation, a discard, the forward order), another poll
        // interval, an empty range at a non-zero base, a range past the
        // 48-bit address space or one that wraps.
        (some, |g| g.acquire(0x201, 0, 0)),
        (some, |g| g.acquire(0x2200, 0, 0)),
        (some, |g| g.acquire(0x1_0200, 0, 0)),
        (some, |g| {
            g.call(GpuCommandComputeAcquire, &[CB, 0x200, 0, 0, 0x191])
        }),
        (some, |g| {
            g.call(GpuCommandComputeAcquire, &[CB, 0x200, 0, 0, 0])
        }),
        (some, |g| g.acquire(0x200, 0x1000, 0)),
        (some, |g| g.acquire(0x200, (1 << 48) - 0x100, 0x101)),
        (some, |g| g.acquire(0x200, u64::MAX, 2)),
        // An acquire one dword longer than the room, and a null or
        // read-only object.
        (room(COMMANDS, COMMANDS + 28), |g| g.acquire(0x200, 0, 0)),
        (None, |g| g.call(GpuCommandComputeEvent, &[0, 7, 0])),
        (None, |g| {
            g.call(GpuCommandComputeAcquire, &[ROM, 0x200, 0, 0, 0x190])
        }),
        // A flip one dword short of the chunk, or of the reserve.
        (room(COMMANDS, COMMANDS + 24), flip),
        (Some(object(COMMANDS, COMMANDS, COMMANDS + 28, 1)), flip),
        // A packet from a cursor inside the reserve, or with a reserve
        // larger than the address below the chunk end.
        (
            Some(object(COMMANDS, COMMANDS, COMMANDS + 0x100, 0x41)),
            event,
        ),
        (Some(object(4, 4, 8, 3)), |g| g.call(GpuCommandStall, &[CB])),
        // Padding one dword longer than the room.
        (room(COMMANDS, COMMANDS + 0x100), |g| {
            g.call(GpuCommandNop, &[CB, 0x41])
        }),
        // A misaligned cursor, a cursor past the chunk end, a packet that
        // would wrap the address space.
        (room(COMMANDS + 2, COMMANDS + 0x100), event),
        (room(COMMANDS + 2, COMMANDS + 0x100), nop),
        (room(COMMANDS + 0x100, COMMANDS), event),
        (room(u64::MAX - 3, u64::MAX), event),
        // The packet would overwrite the object itself.
        (room(CB + 8, CB + 0x100), event),
        (room(CB - 4, CB + 0x100), event),
        (room(CB + COMMAND_BUFFER_LEN as u64 - 4, CB + 0x100), event),
        // An unmapped or read-only command buffer, or padding that runs off
        // the end of its mapping.
        (room(HOLE, HOLE + 0x100), flip),
        (room(ROM, ROM + 0x100), event),
        (room(ROM, ROM + 0x100), |g| g.call(GpuCommandStall, &[CB])),
        (room(COMMANDS + 4088, COMMANDS + 4104), |g| {
            g.call(GpuCommandNop, &[CB, 3])
        }),
        // An event outside the set, or a non-zero last argument.
        (room(COMMANDS, COMMANDS + 0x100), |g| {
            g.call(GpuCommandEvent, &[CB, 0x24, 0])
        }),
        (room(COMMANDS, COMMANDS + 0x100), |g| {
            g.call(GpuCommandEvent, &[CB, 0x2e, 1])
        }),
        (room(COMMANDS, COMMANDS + 0x100), |g| {
            g.call(GpuCommandEvent, &[CB, 0x07, 4])
        }),
        // A null, unmapped or read-only object, for every builder.
        (None, |g| g.call(GpuCommandFlip, &[0, 1, 0, 8, 0])),
        (None, |g| g.call(GpuCommandFlip, &[HOLE, 1, 0, 8, 0])),
        (None, |g| g.call(GpuCommandWaitSafe, &[0, 1, 0])),
        (None, |g| g.call(GpuCommandEvent, &[ROM, 0x2e, 0])),
        (None, |g| g.call(GpuCommandNop, &[HOLE, 1])),
        (None, |g| g.call(GpuCommandStall, &[0])),
        // An object whose last bytes are unmapped.
        (None, |g| g.call(GpuCommandStall, &[COMMANDS + 4096 - 0x30])),
        // NOPs at a misaligned, null, unmapped or read-only address, or
        // running off the end of a mapping.
        (None, |g| g.call(GpuCommandSetNop, &[COMMANDS + 2, 1])),
        (None, |g| g.call(GpuCommandSetNop, &[0, 1])),
        (None, |g| g.call(GpuCommandSetNop, &[HOLE, 1])),
        (None, |g| g.call(GpuCommandSetNop, &[ROM, 2])),
    ];
    for backend in [Backend::Model, Backend::Host] {
        for (i, (object, call)) in cases.into_iter().enumerate() {
            let (run, result, m) = without_device_on(backend, move |g| {
                if let Some(object) = object {
                    g.write(CB, &object);
                }
                call(g)
            });
            let case = format!("case {i} on {backend:?}");
            assert_eq!(run, Err(Error::UnsupportedProfile), "{case}");
            assert_eq!(result, Err(Error::Closed), "{case}");
            let read = |at: u64, len: usize| {
                let mut b = vec![0; len];
                m.read_exact(GuestVa(at), &mut b).unwrap();
                b
            };
            let before = object.map_or(vec![0; COMMAND_BUFFER_LEN as usize], Vec::from);
            assert_eq!(read(CB, before.len()), before, "{case}: the object stays");
            assert_eq!(read(COMMANDS, 4096), [STALE; 4096], "{case}");
            assert_eq!(read(CB + 0x38, 0x100), [0; 0x100], "{case}");
            assert_eq!(read(CB - 0x10, 0x10), [0; 0x10], "{case}");
        }
    }
}

/// The per-frame sequence through the builders over the guest's own
/// command-buffer object: each frame renders a buffer, appends a wait until
/// it is safe, the metadata and partial flushes, a parser stall and a flip
/// of it, pads the chunk as the guest does, and submits the buffer with the
/// size the object's cursor gives. The flip status shows each frame once
/// its submission returns, after its pixels.
#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn built_flips_present_each_frame_in_command_order() {
    each_device(|m, provider| {
        let mut s = Session::with(&m, provider);
        let worker = s.spawn(|g| {
            let d = g.open()?;
            assert_eq!(g.attribute(RGBA, 0)?, 0);
            assert_eq!(g.register(d, 0, &[FRAME, FRAME + FRAME_BYTES])?, 0);
            let mut statuses = vec![g.status(d)?];
            for (n, index) in [(1u32, 0i64), (2, 1), (3, 0)] {
                assert_eq!(g.build_frame(d, index, 0xA0 + n, i64::from(n) << 40)?, 0);
                let at = FRAME + index as u64 * FRAME_BYTES;
                assert_eq!(g.pixels(at), expected_frame(0xA0 + n));
                statuses.push(g.status(d)?);
            }
            // A blank flip from the command buffer, as at shutdown.
            g.begin(COMMANDS, COMMANDS + 4096);
            assert_eq!(g.set_flip(d, -1, 8, 0)?, COMMANDS as i64);
            assert_eq!(g.submit_built()?, 0);
            statuses.push(g.status(d)?);
            Ok::<_, Error>(statuses)
        });
        s.run(|| worker.is_finished()).unwrap();
        assert_eq!(
            worker.join().unwrap().unwrap(),
            [
                (0, -1, 0, -1),
                (1, 1 << 40, 0, 0),
                (2, 2 << 40, 0, 1),
                (3, 3 << 40, 0, 0),
                (4, 0, 0, -1),
            ]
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

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan device"]
fn a_built_flip_the_display_refuses_stops_the_session_after_earlier_commands() {
    // No display is open, so the flip's handle is invalid.
    stops(|g| g.draw(&marked(&flip_words(1, 0, 8, 0))), true);
}

/// Threads per group and groups of the compute-barrier program: one thread
/// per pixel.
#[cfg(feature = "gpu")]
const THREADS: u32 = 64;
#[cfg(feature = "gpu")]
const GROUPS: u32 = PIXELS as u32 / THREADS;

/// `out[g * 64 + t] = in[g * 64 + t] + s8`, with V#s in s0..s7, the addend
/// in s8 and the workgroup ID X in s9.
#[cfg(feature = "gpu")]
fn add_program() -> Vec<u32> {
    use nw_shader::testing::asm::*;
    let mut code = vop3(0x143, 0, 9, inline_u32(THREADS), vgpr(0)); // v_mad_u32_u24 v0, s9, 64, v0
    // v1 through the V# at s[4 * resource]..
    let mubuf = |op, resource| mubuf(op, 1, 0, resource, inline_u32(0), 0, true, false, false);
    code.extend(mubuf(OP_BUFFER_LOAD_DWORD, 0));
    code.push(sopp(0x0C, 0)); // s_waitcnt 0
    code.push(vop2(0x25, 1, 8, 1)); // v_add_nc_u32 v1, s8, v1
    code.extend(mubuf(OP_BUFFER_STORE_DWORD, 1));
    code.push(S_ENDPGM);
    code
}

/// The guest's own compute commands: the program at `CODE`, then a dispatch
/// writing `SOURCE + addend` into the buffer at `out`.
#[cfg(feature = "gpu")]
fn add_dispatch(out: u64, addend: u32) -> Vec<u32> {
    use nw_gpu::authoring::{compute_program, dispatch, rsrc2, user_data};
    use nw_shader::testing::buffer_descriptor;
    let v = |base| buffer_descriptor(base, 4, PIXELS as u32, 0x1101_6FAC);
    [
        // User SGPRs 0..9, the group ID X only, one thread-ID VGPR.
        compute_program(
            CODE,
            [THREADS, 1, 1],
            0,
            rsrc2(9, [true, false, false], 1, 0),
        ),
        user_data(&[&v(SOURCE)[..], &v(out)[..], &[addend]].concat()),
        dispatch([GROUPS, 1, 1], true),
    ]
    .concat()
}

/// The compute barrier through the builders: the guest's dispatch writes a
/// buffer, the compute event and an acquire over all of memory follow it,
/// the guest's copy reads that buffer into the second one, and an event
/// and a range acquire over the copy close the compute command buffer.
/// A flip built on the draw command buffer then shows the copy. Each read
/// sees the write before it in command order, across both queues. The
/// dispatch and the copy use the same guest addresses, so the batch's
/// hazards order them even without the acquire: this pins the end-to-end
/// order through the builders, and `nw-vulkan`'s
/// `code_written_through_an_alias_runs_after_the_barrier` pins the
/// aliased case.
#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn a_compute_write_is_seen_after_the_compute_barrier_in_command_order() {
    each_device(|m, provider| {
        m.write_exact(GuestVa(CODE), &words(&add_program()))
            .unwrap();
        // Stale pixels, so only the dispatch and the copy can produce the
        // expected ones.
        m.write_exact(GuestVa(FRAME), &[0x5A; 2 * FRAME_BYTES as usize])
            .unwrap();
        let mut s = Session::with(&m, provider);
        let worker = s.spawn(|g| {
            use Service::*;
            let d = g.open()?;
            assert_eq!(g.attribute(RGBA, 0)?, 0);
            assert_eq!(g.register(d, 0, &[FRAME, FRAME + FRAME_BYTES])?, 0);
            g.begin(COMMANDS, COMMANDS + 2048);
            g.append(&add_dispatch(FRAME, 5));
            g.call(GpuCommandComputeEvent, &[CB, 7, 0])?;
            g.acquire(0x380, 0, 0)?;
            g.append(&copy(FRAME, FRAME + FRAME_BYTES, FRAME_BYTES as u32));
            g.call(GpuCommandComputeEvent, &[CB, 7, 0])?;
            g.acquire(0x2_D388, FRAME + FRAME_BYTES, FRAME_BYTES)?;
            assert_eq!(g.submit_built_compute()?, 0);
            g.begin(COMMANDS + 2048, COMMANDS + 4096);
            g.set_flip(d, 1, 8, 0x77)?;
            assert_eq!(g.submit_built()?, 0);
            Ok::<_, Error>((g.pixels(FRAME), g.pixels(FRAME + FRAME_BYTES), g.status(d)?))
        });
        s.run(|| worker.is_finished()).unwrap();
        let (written, copied, status) = worker.join().unwrap().unwrap();
        let expected: Vec<u32> = (0..PIXELS as u32).map(|i| (0xFF00_0000 | i) + 5).collect();
        assert_eq!(written, expected, "the dispatch wrote its buffer");
        assert_eq!(copied, expected, "the copy read it after the barrier");
        assert_eq!(status, (1, 0x77, 0, 1), "the flip showed the copy");
        s.finish();
    });
}

/// A later refused command cannot erase the event for an already accepted
/// flip. Inspect the ready queue before terminal cleanup discards waiters.
#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn accepted_prefix_flip_notifies_even_when_a_later_flip_is_refused() {
    each_device(|m, provider| {
        let mut s = Session::with(&m, provider);
        let setup = s.spawn(|g| {
            let display = g.open()?;
            let queue = g.queue()?;
            assert_eq!(g.flip_event(queue, display)?, 0);
            Ok::<_, Error>((display, queue))
        });
        s.run(|| setup.is_finished()).unwrap();
        let (display, queue) = setup.join().unwrap().unwrap();
        let waiter = s.spawn(move |g| g.queue_wait(queue, false));
        s.serve_until(|d| d.waits().waiting() == 1).unwrap();
        let flipper = s.spawn(move |g| {
            g.begin(COMMANDS, COMMANDS + 4096);
            g.set_flip(display, -1, 8, 1)?;
            // Only the first display is open; this otherwise valid packet
            // reaches the provider after the accepted blank flip.
            g.set_flip(display + 1, -1, 8, 2)?;
            g.submit_built()
        });
        assert_eq!(
            s.run(|| flipper.is_finished()),
            Err(Error::UnsupportedProfile)
        );
        let counts = s
            .dispatcher
            .gpu
            .as_deref_mut()
            .unwrap()
            .flip_counts()
            .unwrap();
        assert_eq!(counts[display as usize - 1], 1, "the prefix was accepted");
        assert_eq!(
            s.dispatcher.waits().waiting(),
            1,
            "resolved wait awaits completion"
        );
        assert!(
            s.dispatcher.waits().has_ready(),
            "the accepted flip resolved its waiter"
        );
        assert_eq!(flipper.join().unwrap(), Err(Error::Closed));
        assert_eq!(waiter.join().unwrap(), Err(Error::Closed));
        s.finish();
    });
}

#[cfg(feature = "gpu")]
#[path = "dispatch_gpu_capture_tests.rs"]
mod capture_tests;
