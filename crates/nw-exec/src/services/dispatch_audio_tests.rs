//! Audio output services end to end: guest threads call through the model
//! coordinator into the dispatcher and an authored device. Keys and NIDs
//! are synthetic; no host audio device or target data is used. Every test
//! runs over both guest memory backends.
use super::*;
use crate::services::audio_out::{DeviceError, Stream, Wake};
use std::sync::Mutex;

const OPEN: ImportId = ImportId(0);
const OUTPUT: ImportId = ImportId(1);
const CLOSE: ImportId = ImportId(2);
const VOLUME: ImportId = ImportId(3);
const MIX: ImportId = ImportId(4);
/// A context-library call: bound to a diagnostic trap, as every import of
/// that library is until its records are decoded.
const CONTEXT: ImportId = ImportId(5);
const BACKENDS: [Backend; 2] = [Backend::Model, Backend::Host];
/// Stereo S16, 256 frames: 1 KiB per granule.
const GRANULE: usize = 256 * 2 * 2;
/// `(user, port type, index, granule frames, rate, data format)`: a main
/// port, stereo S16 (format word 1).
const MAIN_STEREO_S16: [u64; 6] = [255, 0, 0, 256, 48_000, 1];
/// A controller-speaker open (type 4); its format is never read.
const SPEAKER: [u64; 6] = [1, 4, 0, 512, 48_000, 4];
/// The unity volume level.
const UNITY: u64 = 0x8000;

#[derive(Default)]
struct Device {
    granules: Vec<Vec<u8>>,
    played: u64,
    lost: bool,
    /// Plays one queued granule on every `played` query and wakes, so
    /// room appears within the epoch that blocked a caller.
    eager: bool,
    wake: Option<Wake>,
}
type Shared = Arc<Mutex<Device>>;
struct TestSink(Shared);
struct TestStream(Shared);
impl Sink for TestSink {
    fn open(&mut self, _: Format, _: u32, wake: Wake) -> Result<Box<dyn Stream>, DeviceError> {
        self.0.lock().unwrap().wake = Some(wake);
        Ok(Box::new(TestStream(Arc::clone(&self.0))))
    }
}
impl Stream for TestStream {
    fn queue(&mut self, granule: &[u8]) -> Result<(), DeviceError> {
        self.0.lock().unwrap().granules.push(granule.to_vec());
        Ok(())
    }
    fn played(&self) -> Result<u64, DeviceError> {
        let mut d = self.0.lock().unwrap();
        if d.lost {
            return Err(DeviceError::Lost);
        }
        let played = d.played;
        if d.eager && d.granules.len() as u64 > played {
            d.played += 1;
            let wake = d.wake.clone().unwrap();
            drop(d);
            wake();
        }
        Ok(played)
    }
}
/// Plays one more granule (if any is queued) and wakes the driver, as a
/// device thread would.
fn play(device: &Shared) -> bool {
    let mut d = device.lock().unwrap();
    if d.granules.len() as u64 <= d.played {
        return false;
    }
    d.played += 1;
    let wake = d.wake.clone().unwrap();
    drop(d);
    wake();
    true
}

/// A driver over `backend` memory whose imports are the five audio
/// services (OPEN, OUTPUT, CLOSE, VOLUME, MIX) and one CONTEXT trap, with
/// `device` installed at `depth` (or no sink at all).
fn audio_driver(device: Option<&Shared>, depth: u32, backend: Backend) -> Driver {
    let mut d = Driver::on(false, ReadLimits::DEFAULT, Limits::DEFAULT, 0, backend);
    let catalog = [
        (key(b"nid-aopen--"), Service::AudioOutOpen),
        (key(b"nid-aout---"), Service::AudioOutOutput),
        (key(b"nid-aclose-"), Service::AudioOutClose),
        (key(b"nid-avol---"), Service::AudioOutSetVolume),
        (key(b"nid-amix---"), Service::AudioOutSetSpeakerMix),
    ];
    let context = key(b"nid-actx---");
    let mut providers: Vec<_> = catalog.iter().map(|&(k, s)| s.provider(k)).collect();
    providers.push(Provider {
        key: context,
        signature: Service::FileClose.signature(),
        status: Status::DiagnosticTrap,
    });
    let registry = Registry::new(&providers).unwrap();
    let mut imports: Vec<_> = catalog
        .iter()
        .map(|(k, _)| import(k.nid, Linkage::MissingProvider))
        .collect();
    imports.push(import(context.nid, Linkage::UnresolvedWeakPolicy));
    let bindings = check(&registry, imports.into_iter()).unwrap();
    let services = d.kernel.services();
    let clock = GuestClock::new(services.clone(), NonZeroU64::new(1_000_000_000).unwrap());
    d.dispatcher = Dispatcher::new(
        &registry,
        &bindings,
        &catalog,
        services,
        clock,
        Limits::DEFAULT,
        ReadPath {
            limits: ReadLimits::DEFAULT,
            notifier: d.coordinator.notifier(),
        },
    )
    .unwrap();
    if let Some(device) = device {
        d.dispatcher
            .install_audio(Box::new(TestSink(Arc::clone(device))), depth)
            .unwrap();
    }
    d
}
fn blocked(d: &mut Driver) -> bool {
    d.dispatcher
        .audio
        .as_mut()
        .is_some_and(|a| a.ports().has_pending())
}
/// Runs one guest body that must stop the session; returns the driver's
/// error after checking the guest saw its session close.
fn stopped(
    device: &Shared,
    body: impl FnOnce(&mut Guest) -> Result<i64, Error> + Send + 'static,
    backend: Backend,
) -> Error {
    let mut d = audio_driver(Some(device), 1, backend);
    let guest = d.guests(1).pop().unwrap();
    let worker = d.spawn(guest, body);
    let error = d.run(1).unwrap_err();
    assert_eq!(worker.join().unwrap(), Err(Error::Closed));
    error
}

#[test]
fn install_is_checked_once() {
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 2, backend);
        let again = d
            .dispatcher
            .install_audio(Box::new(TestSink(Arc::clone(&device))), 2);
        assert_eq!(again, Err(DispatchError::Duplicate(0)));
        let mut e = audio_driver(None, 0, backend);
        for depth in [0, MAX_DEPTH + 1] {
            let sink = Box::new(TestSink(Arc::clone(&device)));
            assert_eq!(
                e.dispatcher.install_audio(sink, depth),
                Err(DispatchError::Limits)
            );
        }
    }
}

#[test]
fn a_call_without_an_installed_sink_stops_the_session() {
    for backend in BACKENDS {
        for args in [MAIN_STEREO_S16, SPEAKER] {
            let mut d = audio_driver(None, 0, backend);
            let guest = d.guests(1).pop().unwrap();
            let worker = d.spawn(guest, move |g| g.raw(OPEN, &args));
            assert_eq!(d.run(1), Err(Error::UnsupportedProfile));
            assert_eq!(worker.join().unwrap(), Err(Error::Closed));
        }
    }
}

#[test]
fn guest_errors_are_typed_and_touch_no_device() {
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 2, backend);
        let r = d.solo(|g| {
            let h = g.raw(OPEN, &MAIN_STEREO_S16).unwrap();
            g.fill(BUF, GRANULE, 7);
            vec![
                h,
                g.raw(OPEN, &[255, 0, 0, 256, 48_000, 6]).unwrap(),
                g.raw(OPEN, &[255, 0, 0, 256, 48_000, 9]).unwrap(),
                g.raw(OPEN, &[255, 0, 0, 300, 48_000, 1]).unwrap(),
                g.raw(OPEN, &[255, 0, 0, 256, 44_100, 1]).unwrap(),
                // High bits above the 32-bit arguments are ignored.
                g.raw(OPEN, &[255, 1 << 32, 1 << 32, 256, 48_000, (1 << 32) | 1])
                    .unwrap(),
                g.raw(OUTPUT, &[99, BUF]).unwrap(),
                g.raw(OUTPUT, &[h as u64, HOLE]).unwrap(),
                // A granule that runs past the end of its mapping is EFAULT.
                g.raw(OUTPUT, &[h as u64, DATA + 4096 - 16]).unwrap(),
                g.raw(CLOSE, &[99]).unwrap(),
                // Read-only memory is a valid source.
                g.raw(OUTPUT, &[h as u64, ROM]).unwrap(),
                g.raw(CLOSE, &[h as u64]).unwrap(),
                g.raw(CLOSE, &[h as u64]).unwrap(),
                g.raw(OUTPUT, &[h as u64, BUF]).unwrap(),
            ]
        });
        assert!(r[0] > 0);
        let einval = err(Errno::EINVAL);
        assert_eq!(&r[1..5], [einval; 4]);
        assert!(r[5] > r[0], "a second, distinct handle");
        let (ebadf, efault) = (err(Errno::EBADF), err(Errno::EFAULT));
        assert_eq!(&r[6..], [ebadf, efault, efault, ebadf, 0, 0, ebadf, ebadf]);
        let d = device.lock().unwrap();
        assert_eq!(d.granules.len(), 1, "only the read-only granule was queued");
        assert_eq!(d.granules[0], vec![0; GRANULE]);
    }
}

/// A controller-speaker port's whole life: open, set the volume and the
/// mix level, output, then flush and close. There is no host
/// controller speaker, so the open is a documented negative answer (in the
/// 32-bit result and its 64-bit extension), and every call on that answer
/// is EBADF. The session goes on and no device stream is opened.
#[test]
fn a_controller_speaker_open_is_enodev_and_its_answer_names_no_port() {
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 1, backend);
        let r = d.solo(|g| {
            let h = g.raw(OPEN, &SPEAKER)?;
            let port = h as u64;
            g.fill(BUF, GRANULE, 1);
            Ok::<_, Error>([
                h,
                g.raw(VOLUME, &[port, 1, DATA])?,
                g.raw(MIX, &[port, UNITY])?,
                g.raw(OUTPUT, &[port, BUF])?,
                g.raw(OUTPUT, &[port, 0])?,
                g.raw(CLOSE, &[port])?,
            ])
        });
        let r = r.unwrap();
        assert_eq!(r[0], err(Errno::ENODEV));
        assert!(i32::try_from(r[0]).unwrap() < 0, "negative as a 32-bit int");
        assert_eq!(r[1..], [err(Errno::EBADF); 5]);
        let dev = device.lock().unwrap();
        assert!(dev.wake.is_none(), "no stream was opened");
        assert!(dev.granules.is_empty());
    }
}

/// A port type or index whose behaviour is not established stops the
/// session instead of being guessed at.
#[test]
fn an_unestablished_port_type_or_index_stops_the_session() {
    for backend in BACKENDS {
        for args in [
            [255, 1, 0, 256, 48_000, 1],
            [255, 127, 0, 256, 48_000, 1],
            [255, 0, 1, 256, 48_000, 1],
        ] {
            let device = Shared::default();
            let error = stopped(&device, move |g| g.raw(OPEN, &args), backend);
            assert_eq!(error, Error::UnsupportedProfile);
            assert!(device.lock().unwrap().wake.is_none());
        }
    }
}

/// No volume or mix level is applied to a stream, so a setter on an open
/// port stops the session instead of answering a success nothing honours.
#[test]
fn a_level_setter_on_an_open_port_stops_the_session() {
    for backend in BACKENDS {
        for (import, args) in [(VOLUME, [1, DATA]), (MIX, [UNITY, 0])] {
            let device = Shared::default();
            let error = stopped(
                &device,
                move |g| {
                    let h = g.raw(OPEN, &MAIN_STEREO_S16)?;
                    g.raw(import, &[h as u64, args[0], args[1]])
                },
                backend,
            );
            assert_eq!(error, Error::UnsupportedProfile);
        }
    }
}

/// The context library stays refused, initialization included: its first
/// call stops the session and touches no port.
#[test]
fn a_context_library_call_stops_the_session_before_any_port() {
    for backend in BACKENDS {
        let device = Shared::default();
        let error = stopped(&device, |g| g.raw(CONTEXT, &[]), backend);
        assert_eq!(error, Error::MissingImport);
        assert!(device.lock().unwrap().wake.is_none());
    }
}

#[test]
fn output_copies_blocks_at_depth_and_flushes_before_close() {
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 2, backend);
        let guest = d.guests(1).pop().unwrap();
        let worker = d.spawn(guest, |g| {
            let h = g.raw(OPEN, &MAIN_STEREO_S16)? as u64;
            let mut r = Vec::new();
            for i in 0..6u8 {
                g.fill(BUF, GRANULE, i + 1);
                r.push(g.raw(OUTPUT, &[h, BUF])?);
            }
            // The flush: an output of no buffer, then the close.
            r.push(g.raw(OUTPUT, &[h, 0])?);
            r.push(g.raw(CLOSE, &[h])?);
            Ok::<_, Error>(r)
        });
        let player = Arc::clone(&device);
        let stop = Arc::new(AtomicBool::new(false));
        let halt = Arc::clone(&stop);
        let device_thread = thread::spawn(move || {
            while !halt.load(Ordering::SeqCst) {
                if !play(&player) {
                    thread::yield_now();
                }
            }
        });
        let result = d.run(1);
        stop.store(true, Ordering::SeqCst);
        device_thread.join().unwrap();
        result.unwrap();
        assert_eq!(worker.join().unwrap(), Ok(vec![0; 8]));
        let dev = device.lock().unwrap();
        let firsts: Vec<u8> = dev.granules.iter().map(|g| g[0]).collect();
        assert_eq!(firsts, [1, 2, 3, 4, 5, 6]);
        assert!(dev.granules.iter().all(|g| g.len() == GRANULE));
        assert_eq!(
            dev.played, 6,
            "the flush returned only after everything played"
        );
    }
}

#[test]
fn without_device_progress_a_full_port_stays_blocked() {
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 1, backend);
        let guest = d.guests(1).pop().unwrap();
        let _worker = d.spawn(guest, |g| {
            let h = g.raw(OPEN, &MAIN_STEREO_S16)? as u64;
            g.raw(OUTPUT, &[h, BUF])?;
            g.raw(OUTPUT, &[h, BUF])
        });
        d.run_while(|d| !blocked(d)).unwrap();
        // Many driver turns and real time pass; nothing completes it.
        let until = Instant::now() + Duration::from_millis(50);
        d.run_while(|_| Instant::now() < until).unwrap();
        assert!(blocked(&mut d));
        // A blocked caller alone is no driver work until the device wakes.
        assert!(!d.dispatcher.has_ready());
        assert_eq!(device.lock().unwrap().granules.len(), 1);
        // Cancellation hands the blocked token back.
        assert_eq!(d.cancel(), 1);
    }
}

#[test]
fn closing_a_port_cancels_its_blocked_caller() {
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 1, backend);
        let [writer, closer]: [Guest; 2] = d.guests(2).try_into().ok().unwrap();
        let handle = Arc::new(AtomicUsize::new(0));
        let h1 = Arc::clone(&handle);
        let w = d.spawn(writer, move |g| {
            let h = g.raw(OPEN, &MAIN_STEREO_S16)?;
            h1.store(h as usize, Ordering::SeqCst);
            Ok::<_, Error>([
                g.raw(OUTPUT, &[h as u64, BUF])?,
                g.raw(OUTPUT, &[h as u64, BUF])?,
            ])
        });
        let step = Arc::new(AtomicUsize::new(0));
        let go = Arc::clone(&step);
        let c = d.spawn(closer, move |g| {
            await_step(g, &go, 1)?;
            g.raw(CLOSE, &[handle.load(Ordering::SeqCst) as u64])
        });
        d.run_while(|d| !blocked(d)).unwrap();
        step.store(1, Ordering::SeqCst);
        d.run(2).unwrap();
        assert_eq!(c.join().unwrap(), Ok(0));
        assert_eq!(w.join().unwrap(), Ok([0, err(Errno::ECANCELED)]));
    }
}

#[test]
fn a_lost_device_answers_the_blocked_caller_eio() {
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 1, backend);
        let guest = d.guests(1).pop().unwrap();
        let w = d.spawn(guest, |g| {
            let h = g.raw(OPEN, &MAIN_STEREO_S16)? as u64;
            Ok::<_, Error>([
                g.raw(OUTPUT, &[h, BUF])?,
                g.raw(OUTPUT, &[h, BUF])?,
                g.raw(OUTPUT, &[h, BUF])?,
            ])
        });
        d.run_while(|d| !blocked(d)).unwrap();
        let wake = {
            let mut dev = device.lock().unwrap();
            dev.lost = true;
            dev.wake.clone().unwrap()
        };
        wake();
        d.run(1).unwrap();
        let eio = err(Errno::EIO);
        assert_eq!(w.join().unwrap(), Ok([0, eio, eio]));
    }
}

/// Room that appears in the epoch where the caller blocked is answered in
/// a later epoch (the coordinator refuses completing a wait that started
/// in the same epoch), not as a host failure.
#[test]
fn room_within_the_blocking_epoch_is_answered_in_the_next() {
    for backend in BACKENDS {
        let device = Shared::default();
        device.lock().unwrap().eager = true;
        let mut d = audio_driver(Some(&device), 1, backend);
        let r = d.solo(|g| {
            let h = g.raw(OPEN, &MAIN_STEREO_S16)? as u64;
            (0..8)
                .map(|_| g.raw(OUTPUT, &[h, BUF]))
                .collect::<Result<Vec<_>, _>>()
        });
        assert_eq!(r, Ok(vec![0; 8]));
        assert_eq!(device.lock().unwrap().granules.len(), 8);
    }
}

/// Device progress with no blocked caller is not driver work: a playing
/// stream must not seal (quiesce every guest thread) once per granule.
#[test]
fn device_progress_without_a_blocked_caller_seals_no_epoch() {
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 2, backend);
        let r = d.solo(|g| {
            let h = g.raw(OPEN, &MAIN_STEREO_S16).unwrap() as u64;
            [g.raw(OUTPUT, &[h, BUF]), g.raw(OUTPUT, &[h, BUF])]
        });
        assert_eq!(r, [Ok(0), Ok(0)]);
        assert!(!d.dispatcher.has_ready());
        assert!(play(&device) && play(&device));
        assert!(
            !d.dispatcher.has_ready(),
            "no caller waits for this progress"
        );
    }
}

/// The target imports no initialization call for port-style output, so the
/// first audio call a session makes is an open, and it must succeed on a
/// fresh dispatcher with nothing before it.
#[test]
fn the_first_call_of_a_session_opens_a_port_without_an_init() {
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 1, backend);
        assert!(device.lock().unwrap().wake.is_none(), "no stream before");
        let r = d.solo(|g| {
            let h = g.raw(OPEN, &MAIN_STEREO_S16)?;
            Ok::<_, Error>([h, g.raw(OUTPUT, &[h as u64, BUF])?])
        });
        let [handle, output] = r.unwrap();
        assert!(handle > 0, "the open answered a handle");
        assert_eq!(output, 0);
        let dev = device.lock().unwrap();
        assert!(dev.wake.is_some(), "the open opened a device stream");
        assert_eq!(dev.granules.len(), 1);
    }
}
