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
/// The command-buffer record the builders advance.
const CB: u64 = DATA + 0x500;
const STACK: u64 = DATA + 0xf00;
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
/// The services, in import order: import i is `GPU[i]`.
const GPU: [Service; 14] = [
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
    Service::GpuCommandFlip,
    Service::GpuCommandWaitSafe,
    Service::GpuCommandEvent,
];
const NIDS: [&[u8]; 14] = [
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
    b"nid-cflip--",
    b"nid-csafe--",
    b"nid-cevent-",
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

struct Guest(Participant<CheckedCanonicalPort>);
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
    /// Points the command-buffer record at `at`, with room up to `end`.
    fn begin(&mut self, at: u64, end: u64) {
        self.write(CB, &[at.to_le_bytes(), end.to_le_bytes()].concat());
    }
    /// The command-buffer record's cursor.
    fn cursor(&mut self) -> u64 {
        u64::from_le_bytes(self.read(CB, 8).try_into().unwrap())
    }
    /// Submits the command buffer from `start` to the record's cursor.
    fn submit_built(&mut self, start: u64) -> Result<i64, Error> {
        let dwords = (self.cursor() - start) / 4;
        let mut record = [0; SUBMISSION_LEN as usize];
        record[..8].copy_from_slice(&start.to_le_bytes());
        record[8..12].copy_from_slice(&(dwords as u32).to_le_bytes());
        self.write(SUBMIT, &record);
        self.call(Service::GpuSubmitDraw, &[SUBMIT])
    }
    fn set_flip(&mut self, d: i64, index: i64, mode: u64, argument: i64) -> Result<i64, Error> {
        let args = [CB, d as u64, index as u64, mode, argument as u64];
        self.call(Service::GpuCommandFlip, &args)
    }
    /// Writes a frame's commands (see `frame`) for buffer `index`, appends
    /// a wait until it is safe, a color metadata flush and a flip of it with
    /// `argument` through the builders, and submits the whole buffer.
    #[cfg(feature = "gpu")]
    fn build_frame(&mut self, d: i64, index: i64, value: u32, argument: i64) -> Result<i64, Error> {
        let commands = frame(FRAME + index as u64 * FRAME_BYTES, value, value);
        self.write(COMMANDS, &words(&commands));
        self.begin(COMMANDS + commands.len() as u64 * 4, COMMANDS + 4096);
        let built = [
            self.call(Service::GpuCommandWaitSafe, &[CB, d as u64, index as u64])?,
            self.call(Service::GpuCommandEvent, &[CB, 0x2e, 0])?,
            self.set_flip(d, index, 8, argument)?,
        ];
        assert_eq!(built, [0; 3]);
        self.submit_built(COMMANDS)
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
            _kernel: kernel,
        }
    }
    /// A guest thread running `body`. The GPU services keep no per-thread
    /// state, so it is not attached as a dispatcher thread.
    fn spawn<T: Send + 'static>(
        &mut self,
        body: impl FnOnce(&mut Guest) -> T + Send + 'static,
    ) -> JoinHandle<T> {
        let mut guest = Guest(self.coordinator.enter().unwrap());
        thread::spawn(move || {
            let result = body(&mut guest);
            guest.0.exit();
            result
        })
    }
    /// Serves epochs until `finished`. The first host failure or
    /// refusal aborts the session and is returned.
    fn run(&mut self, finished: impl Fn() -> bool) -> Result<(), Error> {
        let limit = Instant::now() + LONG;
        while !finished() {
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
            let calls: Vec<_> = sealed.calls().collect();
            let served = calls.into_iter().try_for_each(|(id, call)| {
                self.dispatcher
                    .answer(&self.coordinator, &mut sealed, id, call)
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
        .filter(|s| s.is_gpu() || s.is_command() || *s == Service::GpuDebugRegister);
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
        len: Len::Fixed(16),
        null: Null::Rejected,
        write: true,
    };
    let expected: [(Service, &[Arg]); 14] = [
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
    ];
    assert_eq!(GPU.map(Service::is_gpu)[..10], [true; 10]);
    assert!(!Service::GpuDebugRegister.is_gpu(), "needs no provider");
    assert_eq!(Service::ALL.iter().filter(|s| s.is_gpu()).count(), 10);
    // The builders need no provider either, and are the only commands.
    assert_eq!(GPU.map(Service::is_command)[11..], [true; 3]);
    assert!(GPU[11..].iter().all(|s| !s.is_gpu()));
    assert_eq!(Service::ALL.iter().filter(|s| s.is_command()).count(), 3);
    assert_eq!(COMMAND_BUFFER_LEN, 16);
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
                    g.begin(COMMANDS + commands.len() as u64 * 4, COMMANDS + 4096);
                    assert_eq!(g.set_flip(d, 3, 9, frame as i64)?, 0);
                    assert_eq!(g.submit_built(COMMANDS)?, 0);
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

/// The words a flip appends: the 7-dword NOP header, "NWFL", the display,
/// the buffer index, the mode and the argument (low dword first).
fn flip_words(d: u32, index: i32, mode: u32, argument: u64) -> [u32; 7] {
    let (low, high) = (argument as u32, (argument >> 32) as u32);
    [0xC005_1000, 0x4E57_464C, d, index as u32, mode, low, high]
}

/// The two-dword `EVENT_WRITE` header.
const EVENT_HEADER: u32 = 0xC000_4600;

#[test]
fn builders_append_their_packets_and_advance_the_cursor() {
    // No provider is needed: the builders only write the command buffer.
    let m = memory();
    let mut s = Session::new(&m);
    let start = COMMANDS + 0x40;
    let worker = s.spawn(move |g| {
        use Service::*;
        g.begin(start, COMMANDS + 0x100);
        let mut r = Vec::new();
        r.push(g.call(GpuCommandEvent, &[CB, 0x2e, 0])?);
        // Nothing is appended: the cursor does not move.
        r.push(g.call(GpuCommandWaitSafe, &[CB, 1, 0])?);
        assert_eq!(g.cursor(), start + 8);
        r.push(g.set_flip(1, 0, 8, 0x1_0000_0002)?);
        // A 32-bit argument's upper bits are not part of it.
        r.push(g.set_flip(2 | 0xFF << 32, -1, 9 | 0xFF << 32, -1)?);
        r.push(g.call(GpuCommandEvent, &[CB, 0x2c | 0xFF << 32, 0xFF << 32])?);
        let cursor = g.cursor();
        let end = g.read(CB + 8, 8);
        let built = g.read(start, (cursor - start) as usize);
        let around = (g.read(COMMANDS, 0x40), g.read(cursor, 0x100 - 0x40 - 72));
        Ok::<_, Error>((r, cursor, end, built, around))
    });
    s.run(|| worker.is_finished()).unwrap();
    let (r, cursor, end, built, around) = worker.join().unwrap().unwrap();
    assert_eq!(r, [0; 5]);
    assert_eq!(cursor, start + 72, "18 dwords appended");
    assert_eq!(end, (COMMANDS + 0x100).to_le_bytes(), "the end stays");
    let expected = [
        &[EVENT_HEADER, 0x2e][..],
        &flip_words(1, 0, 8, 0x1_0000_0002),
        &flip_words(2, -1, 9, u64::MAX),
        &[EVENT_HEADER, 0x2c],
    ]
    .concat();
    assert_eq!(built, words(&expected));
    // Nothing outside the appended packets was written.
    assert!(around.0.iter().chain(&around.1).all(|&b| b == 0));
}

/// The boundaries are inclusive: a packet may end exactly at the buffer's
/// end, and may end just before or start just after its own record.
#[test]
fn builders_fill_up_to_the_end_and_around_their_record() {
    let m = memory();
    let mut s = Session::new(&m);
    let worker = s.spawn(|g| {
        let event = |g: &mut Guest| g.call(Service::GpuCommandEvent, &[CB, 0x2e, 0]);
        let mut cursors = Vec::new();
        g.begin(COMMANDS, COMMANDS + 28);
        g.set_flip(1, 0, 8, 0)?;
        cursors.push(g.cursor());
        g.begin(CB - 8, CB + 0x100);
        event(g)?;
        cursors.push(g.cursor());
        g.begin(CB + 16, CB + 0x100);
        event(g)?;
        cursors.push(g.cursor());
        let packets = (g.read(COMMANDS, 28), g.read(CB - 8, 8), g.read(CB + 16, 8));
        Ok::<_, Error>((cursors, packets))
    });
    s.run(|| worker.is_finished()).unwrap();
    let (cursors, packets) = worker.join().unwrap().unwrap();
    assert_eq!(cursors, [COMMANDS + 28, CB, CB + 24]);
    assert_eq!(packets.0, words(&flip_words(1, 0, 8, 0)));
    assert_eq!(packets.1, words(&[EVENT_HEADER, 0x2e]));
    assert_eq!(packets.2, packets.1);
}

/// A builder that cannot append exactly what was asked stops the session
/// with nothing written: the title reads no builder answer, so an error
/// would drop the command from the submission.
#[test]
fn builder_refusals_stop_the_session_with_nothing_written() {
    type Case = (Option<(u64, u64)>, fn(&mut Guest) -> Result<i64, Error>);
    let flip: fn(&mut Guest) -> Result<i64, Error> = |g| g.set_flip(1, 0, 8, 0);
    let event: fn(&mut Guest) -> Result<i64, Error> =
        |g| g.call(Service::GpuCommandEvent, &[CB, 0x2e, 0]);
    let cases: [Case; 14] = [
        // A flip one dword short of room, a misaligned cursor, a cursor
        // past the end, one whose packet would wrap the address space.
        (Some((COMMANDS, COMMANDS + 24)), flip),
        (Some((COMMANDS + 2, COMMANDS + 0x100)), event),
        (Some((COMMANDS + 0x100, COMMANDS)), event),
        (Some((u64::MAX - 3, u64::MAX)), event),
        // The packet would overwrite the record itself.
        (Some((CB + 8, CB + 0x100)), event),
        (Some((CB - 4, CB + 0x100)), event),
        // An unmapped or read-only command buffer.
        (Some((HOLE, HOLE + 0x100)), flip),
        (Some((ROM, ROM + 0x100)), event),
        // An event outside the set, or a non-zero last argument.
        (Some((COMMANDS, COMMANDS + 0x100)), |g| {
            g.call(Service::GpuCommandEvent, &[CB, 0x24, 0])
        }),
        (Some((COMMANDS, COMMANDS + 0x100)), |g| {
            g.call(Service::GpuCommandEvent, &[CB, 0x2e, 1])
        }),
        // A null, unmapped or read-only record, for any builder.
        (None, |g| g.call(Service::GpuCommandFlip, &[0, 1, 0, 8, 0])),
        (None, |g| {
            g.call(Service::GpuCommandFlip, &[HOLE, 1, 0, 8, 0])
        }),
        (None, |g| g.call(Service::GpuCommandWaitSafe, &[0, 1, 0])),
        (None, |g| g.call(Service::GpuCommandEvent, &[ROM, 0x2e, 0])),
    ];
    for (i, (begin, call)) in cases.into_iter().enumerate() {
        let m = memory();
        let mut s = Session::new(&m);
        let worker = s.spawn(move |g| {
            if let Some((at, end)) = begin {
                g.begin(at, end);
            }
            call(g)
        });
        assert_eq!(
            s.run(|| worker.is_finished()),
            Err(Error::UnsupportedProfile),
            "case {i}"
        );
        assert_eq!(worker.join().unwrap(), Err(Error::Closed), "case {i}");
        let read = |at: u64, len: usize| {
            let mut b = vec![0; len];
            m.read_exact(GuestVa(at), &mut b).unwrap();
            b
        };
        let record = begin.map_or([0; 16], |(at, end)| {
            let mut r = [0; 16];
            r[..8].copy_from_slice(&at.to_le_bytes());
            r[8..].copy_from_slice(&end.to_le_bytes());
            r
        });
        assert_eq!(read(CB, 16), record, "case {i}: the cursor stays");
        assert_eq!(read(COMMANDS, 4096), [0; 4096], "case {i}");
        assert_eq!(read(CB + 16, 0x100), [0; 0x100], "case {i}");
        assert_eq!(read(CB - 0x10, 0x10), [0; 0x10], "case {i}");
    }
}

/// The per-frame sequence through the builders: each frame renders a
/// buffer, appends a wait until it is safe, a metadata flush and a flip of
/// it, and submits the command buffer. The flip status shows each frame
/// once its submission returns, after its pixels.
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
            assert_eq!(g.set_flip(d, -1, 8, 0)?, 0);
            assert_eq!(g.submit_built(COMMANDS)?, 0);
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
fn a_built_flip_the_display_refuses_stops_the_session_after_earlier_commands() {
    // No display is open, so the flip's handle is invalid.
    stops(|g| g.draw(&marked(&flip_words(1, 0, 8, 0))), true);
}
