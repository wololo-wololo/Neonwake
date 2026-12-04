//! GPU submission and display services end to end (#141): guest threads
//! call through a canonical coordinator into the dispatcher and the
//! installed provider, which executes on Vulkan with validation and
//! synchronization validation on. Keys, NIDs, records and commands are
//! authored; no target data is used. Only the no-provider test runs
//! without the `gpu` feature.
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
use nw_vulkan::provider::{MAX_DISPLAYS, Provider};
#[cfg(feature = "gpu")]
use nw_vulkan::schedule::Scheduler;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DATA: u64 = 0x10000;
/// The attribute record the guest registers with.
const RECORD: u64 = DATA;
/// Where the guest asks for the flip status record.
const STATUS_OUT: u64 = DATA + 0x100;
const STACK: u64 = DATA + 0xf00;
const ROM: u64 = 0x20000;
const HOLE: u64 = 0x30000;
const COMMANDS: u64 = 0x20_0001_0000;
const FRAME: u64 = 0x20_0010_0000;
const SOURCE: u64 = 0x20_0020_0000;
const FLAG: u64 = 0x20_0030_0000;
/// A 16x8 RGBA8 buffer.
const PIXELS: usize = 128;
const RGBA_16X8: [u32; 4] = [16, 8, 16, 0];
const LONG: Duration = Duration::from_secs(30);
/// The services, in import order: import i is `GPU[i]`.
const GPU: [Service; 8] = [
    Service::DisplayOpen,
    Service::DisplayClose,
    Service::DisplayRegisterBuffer,
    Service::DisplayUnregisterBuffer,
    Service::DisplayFlip,
    Service::DisplayFlipStatus,
    Service::GpuSubmit,
    Service::GpuCompleted,
];
const NIDS: [&[u8]; 8] = [
    b"nid-dopen--",
    b"nid-dclose-",
    b"nid-dreg---",
    b"nid-dunreg-",
    b"nid-dflip--",
    b"nid-dstat--",
    b"nid-gsubmit",
    b"nid-gdone--",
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
/// A frame's commands: copy the source into the frame, overwrite its first
/// 16 pixels with `value`, then release `flag`.
fn frame(value: u32, flag: u32) -> Vec<u32> {
    [
        copy(SOURCE, FRAME, (PIXELS * 4) as u32),
        fill(FRAME, value, 64),
        release(FLAG, flag),
    ]
    .concat()
}

fn expected_frame(value: u32) -> Vec<u32> {
    (0..PIXELS as u32)
        .map(|i| if i < 16 { value } else { 0xFF00_0000 | i })
        .collect()
}

struct Guest(Participant<CheckedCanonicalPort>);
impl Guest {
    fn call(&mut self, service: Service, args: &[u64]) -> Result<i64, Error> {
        let import = GPU.iter().position(|&s| s == service).unwrap() as u32;
        let mut regs = [0; 6];
        regs[..args.len()].copy_from_slice(args);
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
    fn write(&mut self, address: u64, data: &[u32]) {
        self.0.write(GuestVa(address), &words(data)).unwrap();
    }
    fn read(&mut self, address: u64, count: usize) -> Vec<u32> {
        let mut b = vec![0; count * 4];
        self.0.read(GuestVa(address), &mut b).unwrap();
        b.as_chunks::<4>()
            .0
            .iter()
            .map(|w| u32::from_le_bytes(*w))
            .collect()
    }
    /// Writes `commands` and submits them on `queue`.
    fn submit(&mut self, queue: u64, commands: &[u32]) -> Result<i64, Error> {
        self.write(COMMANDS, commands);
        self.call(
            Service::GpuSubmit,
            &[queue, COMMANDS, commands.len() as u64],
        )
    }
    /// The flip status record: (flips, argument, index, reserved).
    fn status(&mut self, display: i64) -> Result<(i64, u64, u32, u32), Error> {
        let r = self.call(Service::DisplayFlipStatus, &[display as u64, STATUS_OUT])?;
        assert_eq!(r, 0);
        let w = self.read(STATUS_OUT, 6);
        let wide = |i: usize| u64::from(w[i]) | u64::from(w[i + 1]) << 32;
        Ok((wide(0) as i64, wide(2), w[4], w[5]))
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
    /// A session with `provider` installed.
    #[cfg(feature = "gpu")]
    fn with(memory: &Memory, provider: Provider) -> Self {
        let mut s = Self::new(memory);
        s.dispatcher.install_gpu(provider).unwrap();
        s
    }
    #[cfg(feature = "gpu")]
    fn provider(&mut self) -> &mut Provider {
        self.dispatcher.gpu.as_deref_mut().unwrap()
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
    let worker = s.spawn(|g| g.call(Service::DisplayOpen, &[]));
    assert_eq!(
        s.run(|| worker.is_finished()),
        Err(Error::UnsupportedProfile)
    );
}

#[test]
fn the_eight_gpu_signatures_are_pinned() {
    // Written out, not shared with the table: a changed width, sign, record
    // length or null rule must fail here as well as in the table.
    let u32_ = Arg::Int {
        width: Width::W32,
        signed: false,
    };
    let u64_ = Arg::Int {
        width: Width::W64,
        signed: false,
    };
    let status = Ret::Int {
        width: Width::W32,
        signed: true,
    };
    let size = Ret::Int {
        width: Width::W64,
        signed: true,
    };
    let attributes = Arg::In {
        len: Len::Fixed(16),
        null: Null::Rejected,
    };
    let flip_status = Arg::Out {
        len: Len::Fixed(24),
        null: Null::Rejected,
    };
    let expected: [(Service, &[Arg], Ret); 8] = [
        (Service::DisplayOpen, &[], status),
        (Service::DisplayClose, &[u32_], status),
        (
            Service::DisplayRegisterBuffer,
            &[u32_, u32_, u64_, attributes],
            status,
        ),
        (Service::DisplayUnregisterBuffer, &[u32_, u32_], status),
        (Service::DisplayFlip, &[u32_, u32_, u64_], status),
        (Service::DisplayFlipStatus, &[u32_, flip_status], status),
        (Service::GpuSubmit, &[u32_, u64_, u32_], size),
        (Service::GpuCompleted, &[u64_], status),
    ];
    assert_eq!(GPU.map(Service::is_gpu), [true; 8]);
    assert_eq!(Service::ALL.iter().filter(|s| s.is_gpu()).count(), 8);
    for (service, args, ret) in expected {
        let signature = service.signature();
        assert_eq!((signature.args, signature.ret), (args, ret), "{service:?}");
    }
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
            s.dispatcher.install_gpu(extra),
            Err(DispatchError::Duplicate(0))
        );
        s.finish();
    });
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn submitted_commands_render_registered_buffers_that_flip_in_order() {
    each_device(|m, provider| {
        let mut s = Session::with(&m, provider);
        let worker = s.spawn(|g| {
            let mut r = Vec::new();
            let d = g.call(Service::DisplayOpen, &[])?;
            g.write(RECORD, &RGBA_16X8);
            r.push(g.call(
                Service::DisplayRegisterBuffer,
                &[d as u64, 0, FRAME, RECORD],
            )?);
            let before = g.status(d)?;
            // One frame on each queue; the second submission is numbered after the first.
            for (frame, queue) in [(1u32, 1u64), (2, 0)] {
                let id = g.submit(queue, &self::frame(0xA0 + frame, frame))?;
                r.push(id);
                r.push(g.call(Service::GpuCompleted, &[id as u64])?);
                r.push(g.call(Service::GpuCompleted, &[id as u64 + 1])?);
                // The submission is complete: its bytes are in guest memory.
                assert_eq!(g.read(FRAME, PIXELS), expected_frame(0xA0 + frame));
                assert_eq!(g.read(FLAG, 1), [frame]);
                let argument = u64::from(frame) << 32 | 7;
                r.push(g.call(Service::DisplayFlip, &[d as u64, 0, argument])?);
                assert_eq!(g.status(d)?, (i64::from(frame), argument, 0, 0));
            }
            Ok::<_, Error>((d, before, r))
        });
        s.run(|| worker.is_finished()).unwrap();
        let (d, before, r) = worker.join().unwrap().unwrap();
        assert!((1..=MAX_DISPLAYS as i64).contains(&d));
        assert_eq!(before, (0, 0, u32::MAX, 0), "no flip yet");
        assert_eq!(r, [0, 1, 1, 0, 0, 2, 1, 0, 0]);
        let flip = s.provider().flip_status(d as u32).unwrap().1.unwrap();
        assert_eq!(
            flip.after, 2,
            "the flip follows the submission that rendered it"
        );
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
            let d = g.call(DisplayOpen, &[])?;
            let du = d as u64;
            let mut r = Vec::new();
            let register = |g: &mut Guest, record: &[u32], at: u64| {
                g.write(RECORD, record);
                g.call(DisplayRegisterBuffer, &[du, 0, at, RECORD])
            };
            // Handles and indices: EBADF, EBADF, EINVAL, EINVAL.
            r.push(g.call(DisplayFlip, &[du + 1, 0, 0])?);
            r.push(g.call(DisplayFlip, &[0, 0, 0])?);
            r.push(g.call(DisplayFlip, &[du, 0, 0])?);
            r.push(g.call(DisplayRegisterBuffer, &[du, 99, FRAME, RECORD])?);
            // Records: an unknown format and a short pitch (EINVAL), a null,
            // unmapped or read-only record pointer (EFAULT x3).
            r.push(register(g, &[16, 8, 16, 2], FRAME)?);
            r.push(register(g, &[16, 8, 15, 0], FRAME)?);
            r.push(g.call(DisplayRegisterBuffer, &[du, 0, FRAME, 0])?);
            r.push(g.call(DisplayRegisterBuffer, &[du, 0, FRAME, HOLE])?);
            r.push(g.call(DisplayFlipStatus, &[du, ROM])?);
            // Ranges: unmapped, and past the end of its mapping (EFAULT x2).
            r.push(register(g, &RGBA_16X8, HOLE)?);
            r.push(register(g, &[16, 65, 16, 0], FRAME)?);
            // Registered once; again is EBUSY.
            r.push(register(g, &RGBA_16X8, FRAME)?);
            r.push(register(g, &RGBA_16X8, FRAME)?);
            // An unknown queue is EINVAL and submits nothing.
            r.push(g.call(GpuSubmit, &[2, COMMANDS, 1])?);
            // An unmapped command buffer is a bad pointer (EFAULT): decoding
            // refuses it before anything runs, and the session goes on.
            r.push(g.call(GpuSubmit, &[0, HOLE, 4])?);
            r.push(g.call(GpuCompleted, &[1])?);
            // A stale index: unregistered, it neither flips nor unregisters.
            r.push(g.call(DisplayUnregisterBuffer, &[du, 0])?);
            r.push(g.call(DisplayUnregisterBuffer, &[du, 0])?);
            r.push(g.call(DisplayFlip, &[du, 0, 0])?);
            // A stale handle: closed, every call with it is EBADF.
            r.push(g.call(DisplayClose, &[du])?);
            r.push(g.call(DisplayClose, &[du])?);
            r.push(g.call(DisplayFlipStatus, &[du, STATUS_OUT])?);
            r.push(register(g, &RGBA_16X8, FRAME)?);
            // Capacity: every display open, then EAGAIN.
            for _ in 0..MAX_DISPLAYS {
                assert!(g.call(DisplayOpen, &[])? > 0);
            }
            r.push(g.call(DisplayOpen, &[])?);
            Ok::<_, Error>(r)
        });
        s.run(|| worker.is_finished()).unwrap();
        let r = worker.join().unwrap().unwrap();
        let (ebadf, einval, efault) = (err(Errno::EBADF), err(Errno::EINVAL), err(Errno::EFAULT));
        let ebusy = err(Errno::EBUSY);
        assert_eq!(
            r,
            [
                ebadf,
                ebadf,
                einval,
                einval,
                einval,
                einval,
                efault,
                efault,
                efault,
                efault,
                efault,
                0,
                ebusy,
                einval,
                efault,
                0,
                0,
                einval,
                einval,
                0,
                ebadf,
                ebadf,
                ebadf,
                err(Errno::EAGAIN),
            ]
        );
        s.finish();
    });
}

#[cfg(feature = "gpu")]
/// Submits a marker write, then `commands`, which the provider refuses.
/// The session stops; the marker is published only if `published` (the
/// commands decoded, so the command processor ran up to the refused one).
fn refused(queue: u64, commands: Vec<u32>, published: bool) {
    each_device(|m, provider| {
        let mut s = Session::with(&m, provider);
        let marked = [write_data(FLAG, &[0xAB]), commands.clone()].concat();
        let worker = s.spawn(move |g| g.submit(queue, &marked));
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
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn a_draw_the_executor_refuses_stops_the_session_after_earlier_commands() {
    refused(
        0,
        [
            packet(op::NUM_INSTANCES, &[1]),
            packet(op::DRAW_INDEX_AUTO, &[3, 2]),
        ]
        .concat(),
        true,
    );
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn malformed_commands_stop_the_session_before_anything_runs() {
    refused(1, packet(op::DISPATCH_DIRECT, &[1, 1]), false);
}

#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn a_provider_over_another_address_space_is_refused() {
    // The provider runs over its own fresh memory, not the session's.
    each_device(|_other, provider| {
        let m = memory();
        let mut s = Session::with(&m, provider);
        let worker = s.spawn(|g| g.call(Service::DisplayOpen, &[]));
        assert_eq!(s.run(|| worker.is_finished()), Err(Error::StaleCapability));
        assert_eq!(worker.join().unwrap(), Err(Error::Closed));
        assert_eq!(s.provider().open_display(), Ok(1), "nothing was opened");
        s.finish();
    });
}

/// Threaded: one guest renders and flips frames while another polls the
/// flip status, through epochs that serve both guests' calls. Each record
/// the reader gets names the frame whose argument and buffer index it
/// reports, and counts only grow, so the reader sees the writer's flips in
/// submission order across epochs. Within one sealed epoch calls are served
/// one at a time, so a torn record cannot occur by construction.
#[cfg(feature = "gpu")]
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn a_concurrent_status_reader_sees_whole_flips_in_order() {
    const FRAMES: u32 = 6;
    each_device(|m, provider| {
        let mut s = Session::with(&m, provider);
        // The display and buffer exist before either guest calls.
        let setup = s.spawn(|g| {
            let d = g.call(Service::DisplayOpen, &[])?;
            g.write(RECORD, &RGBA_16X8);
            let r = g.call(
                Service::DisplayRegisterBuffer,
                &[d as u64, 3, FRAME, RECORD],
            )?;
            assert_eq!(r, 0);
            Ok::<_, Error>(d)
        });
        s.run(|| setup.is_finished()).unwrap();
        let d = setup.join().unwrap().unwrap();
        let writer = s.spawn(move |g| {
            for frame in 1..=FRAMES {
                g.submit(1, &self::frame(frame, frame))?;
                g.call(Service::DisplayFlip, &[d as u64, 3, u64::from(frame)])?;
            }
            Ok::<_, Error>(())
        });
        let reader = s.spawn(move |g| {
            let mut seen = Vec::new();
            loop {
                let (flips, argument, index, _) = g.status(d)?;
                seen.push((flips, argument, index));
                if flips == i64::from(FRAMES) {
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
        for &(flips, argument, index) in &seen {
            match flips {
                0 => assert_eq!((argument, index), (0, u32::MAX)),
                n => assert_eq!((argument, index), (n as u64, 3)),
            }
        }
        s.finish();
    });
}
