//! Audio output services end to end: guest threads call through the model
//! coordinator into the dispatcher and an authored device. Keys and NIDs
//! are synthetic; no host audio device or target data is used. Every test
//! runs over both guest memory backends.
use super::*;
use crate::services::audio_out::{DeviceError, Sample, Stream, Wake};
use std::sync::Mutex;

const OPEN: ImportId = ImportId(0);
const OUTPUT: ImportId = ImportId(1);
const CLOSE: ImportId = ImportId(2);
const VOLUME: ImportId = ImportId(3);
const MIX: ImportId = ImportId(4);
/// The context library's admitted calls, in `CONTEXT_SERVICES` order.
const INIT: ImportId = ImportId(5);
const RESET: ImportId = ImportId(6);
const QUERY: ImportId = ImportId(7);
const CREATE: ImportId = ImportId(8);
const ATTRS: ImportId = ImportId(9);
const USER_NEW: ImportId = ImportId(10);
const PORT_NEW: ImportId = ImportId(11);
const STATE: ImportId = ImportId(12);
const ADVANCE: ImportId = ImportId(13);
const PUSH: ImportId = ImportId(14);
const PORT_ATTRS: ImportId = ImportId(15);
const PORT_DESTROY: ImportId = ImportId(16);
const CONTEXT_SERVICES: [Service; 12] = [
    Service::AudioCtxInitialize,
    Service::AudioCtxResetParam,
    Service::AudioCtxQueryMemory,
    Service::AudioCtxCreate,
    Service::AudioCtxSetAttributes,
    Service::AudioCtxUserCreate,
    Service::AudioCtxPortCreate,
    Service::AudioCtxPortGetState,
    Service::AudioCtxAdvance,
    Service::AudioCtxPush,
    Service::AudioCtxPortSetAttributes,
    Service::AudioCtxPortDestroy,
];
/// Guest addresses of the context sequence's records and outputs.
const PARAM: u64 = BUF;
const SIZE: u64 = BUF + 0x40;
const CTX: u64 = BUF + 0x48;
const USR: u64 = BUF + 0x50;
const PRT: u64 = BUF + 0x58;
const ATTR_RECORDS: u64 = BUF + 0x100;
const ATTR_VALUE: u64 = BUF + 0x180;
const PORT_PARAM: u64 = BUF + 0x200;
const STATE_RECORD: u64 = BUF + 0x300;
const MEMORY: u64 = BUF + 0x1000;
/// The port attribute entries, the buffer address they point to, and the
/// two words; then the PCM buffer itself (one granule).
const PORT_ENTRIES: u64 = BUF + 0x400;
const PCM_PTR: u64 = BUF + 0x480;
const WORD_A: u64 = BUF + 0x490;
const WORD_B: u64 = BUF + 0x4a0;
const PCM: u64 = BUF + 0x3000;
const PCM2: u64 = BUF + 0x3400;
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
    /// The format of the last stream opened.
    format: Option<Format>,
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
    fn open(&mut self, format: Format, _: u32, wake: Wake) -> Result<Box<dyn Stream>, DeviceError> {
        let mut d = self.0.lock().unwrap();
        if d.lost {
            return Err(DeviceError::Lost);
        }
        d.wake = Some(wake);
        d.format = Some(format);
        drop(d);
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

/// A driver over `backend` memory whose imports are the five port-style
/// services (OPEN, OUTPUT, CLOSE, VOLUME, MIX) and the twelve context
/// services (INIT to PORT_DESTROY), with `device` installed at
/// `depth` (or no sink at all).
fn audio_driver(device: Option<&Shared>, depth: u32, backend: Backend) -> Driver {
    const CONTEXT_NIDS: [&[u8]; 12] = [
        b"nid-cinit--",
        b"nid-creset-",
        b"nid-cquery-",
        b"nid-cnew---",
        b"nid-cattrs-",
        b"nid-cuser--",
        b"nid-cport--",
        b"nid-cstate-",
        b"nid-cadv---",
        b"nid-cpush--",
        b"nid-cpattr-",
        b"nid-cpdel--",
    ];
    let mut d = Driver::on(false, ReadLimits::DEFAULT, Limits::DEFAULT, 0, backend);
    let mut catalog = vec![
        (key(b"nid-aopen--"), Service::AudioOutOpen),
        (key(b"nid-aout---"), Service::AudioOutOutput),
        (key(b"nid-aclose-"), Service::AudioOutClose),
        (key(b"nid-avol---"), Service::AudioOutSetVolume),
        (key(b"nid-amix---"), Service::AudioOutSetSpeakerMix),
    ];
    catalog.extend(CONTEXT_NIDS.map(key).into_iter().zip(CONTEXT_SERVICES));
    let providers: Vec<_> = catalog.iter().map(|&(k, s)| s.provider(k)).collect();
    let registry = Registry::new(&providers).unwrap();
    let imports = catalog
        .iter()
        .map(|(k, _)| import(k.nid, Linkage::MissingProvider));
    let bindings = check(&registry, imports).unwrap();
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
        for (import, args) in [(OPEN, MAIN_STEREO_S16), (OPEN, SPEAKER), (INIT, [0; 6])] {
            let mut d = audio_driver(None, 0, backend);
            let guest = d.guests(1).pop().unwrap();
            let worker = d.spawn(guest, move |g| g.raw(import, &args));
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

fn put(g: &mut Guest, at: u64, bytes: &[u8]) {
    g.participant.write(GuestVa(at), bytes).unwrap();
}
fn half(g: &mut Guest, at: u64) -> u32 {
    u32::from_le_bytes(g.read(at, 4).try_into().unwrap())
}
/// 32-bit little-endian words as bytes.
fn le(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// One deviation from the recorded context sequence, each of which must
/// stop the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bad {
    None,
    SkipInit,
    InitTwice,
    SkipReset,
    ResetTwice,
    SkipQuery,
    QueryTwice,
    /// Flips one byte of the context parameter record.
    Param(usize),
    /// A parameter record in unmapped memory.
    ParamFault,
    NullSizeOut,
    Size,
    WorkMemory(u64),
    CreateTwice,
    AttrContext,
    AttrCount,
    /// Flips one byte of the attribute records.
    Attr(usize),
    /// A wrong value byte for the attribute record of this index.
    AttrValue(usize),
    UserOut(u64),
    PortContext,
    /// Flips one byte of the port parameter record.
    Port(usize),
    PortOut(u64),
    StatePort,
    AdvanceContext,
    PushContext,
    PushArg,
}

/// The answers of a completed sequence: the queried size, the context,
/// user and port handles, then each port-state, advance and push answer.
type Answers = Vec<i64>;

/// Runs the recorded context sequence (with `bad` applied), then `ticks`
/// ticks of port state, advance and push. Handles are taken from the
/// outputs and passed back as the recorded caller does.
fn sequence(g: &mut Guest, bad: Bad, ticks: usize) -> Result<Answers, Error> {
    let ok = |answer: i64| {
        assert_eq!(answer, 0, "an admitted context call answers 0");
        Ok::<_, Error>(())
    };
    if bad != Bad::SkipInit {
        ok(g.raw(INIT, &[])?)?;
    }
    if bad == Bad::InitTwice {
        g.raw(INIT, &[])?;
    }
    // The reset writes nothing; the caller then sets the record itself.
    put(g, PARAM, &[0xa5; 0x18]);
    if bad != Bad::SkipReset {
        ok(g.raw(RESET, &[PARAM])?)?;
    }
    if bad == Bad::ResetTwice {
        g.raw(RESET, &[PARAM])?;
    }
    assert_eq!(g.read(PARAM, 0x18), [0xa5; 0x18]);
    let mut param = le(&[3, 36, 0, 2, 256, 1]);
    if let Bad::Param(i) = bad {
        param[i] ^= 1;
    }
    put(g, PARAM, &param);
    let at = if bad == Bad::ParamFault { HOLE } else { PARAM };
    let size_out = if bad == Bad::NullSizeOut { 0 } else { SIZE };
    if bad != Bad::SkipQuery {
        ok(g.raw(QUERY, &[at, size_out])?)?;
    }
    if bad == Bad::QueryTwice {
        g.raw(QUERY, &[at, size_out])?;
    }
    // Without a query the caller would have no size; use the answer of
    // an admitted sequence's query (4 KiB is within the mapping).
    let size = if bad == Bad::SkipQuery {
        0x1000
    } else {
        g.word(SIZE)
    };
    assert!(size > 0 && size <= 0x10_0000, "a size the guest can map");
    let size_arg = if bad == Bad::Size { size + 1 } else { size };
    let memory = match bad {
        Bad::WorkMemory(address) => address,
        _ => MEMORY,
    };
    ok(g.raw(CREATE, &[PARAM, memory, size_arg, CTX])?)?;
    if bad == Bad::CreateTwice {
        g.raw(CREATE, &[PARAM, MEMORY, size, CTX])?;
    }
    let ctx = u64::from(half(g, CTX));
    let mut records = Vec::new();
    // Distinct value bytes, 16 apart in otherwise zero memory.
    for (k, id) in [2u32, 1].into_iter().enumerate() {
        let value = ATTR_VALUE + 0x10 * k as u64;
        records.extend(id.to_le_bytes());
        records.extend([0xcc; 4]);
        records.extend(value.to_le_bytes());
        records.extend(1u64.to_le_bytes());
        let byte = if bad == Bad::AttrValue(k) { 2 } else { 1 };
        put(g, value, &[byte]);
    }
    if let Bad::Attr(i) = bad {
        records[i] ^= 1;
    }
    put(g, ATTR_RECORDS, &records);
    let attr_ctx = if bad == Bad::AttrContext {
        ctx + 1
    } else {
        ctx
    };
    let count = if bad == Bad::AttrCount { 1 } else { 2 };
    ok(g.raw(ATTRS, &[attr_ctx, ATTR_RECORDS, count])?)?;
    let user_out = match bad {
        Bad::UserOut(address) => address,
        _ => USR,
    };
    ok(g.raw(USER_NEW, &[0xff, user_out])?)?;
    let user = half(g, USR);
    let mut port_param = le(&[0, 0x800, 48_000, 2, user]);
    port_param.resize(0x40, 0);
    if let Bad::Port(i) = bad {
        port_param[i] ^= 1;
    }
    put(g, PORT_PARAM, &port_param);
    let port_ctx = if bad == Bad::PortContext {
        ctx + 1
    } else {
        ctx
    };
    let port_out = match bad {
        Bad::PortOut(address) => address,
        _ => PRT,
    };
    ok(g.raw(PORT_NEW, &[port_ctx, PORT_PARAM, port_out])?)?;
    let port = u64::from(half(g, PRT));
    let mut r = vec![size as i64, ctx as i64, i64::from(user), port as i64];
    for _ in 0..ticks {
        let state_port = if bad == Bad::StatePort { ctx } else { port };
        r.push(g.raw(STATE, &[state_port, STATE_RECORD])?);
        let advance = if bad == Bad::AdvanceContext {
            port
        } else {
            ctx
        };
        r.push(g.raw(ADVANCE, &[advance])?);
        let push_ctx = if bad == Bad::PushContext { port } else { ctx };
        let arg = if bad == Bad::PushArg { 2 } else { 1 };
        r.push(g.raw(PUSH, &[push_ctx, arg])?);
    }
    Ok(r)
}

/// A device thread that plays every queued granule until stopped.
fn player(device: &Shared) -> (Arc<AtomicBool>, thread::JoinHandle<()>) {
    let player = Arc::clone(device);
    let stop = Arc::new(AtomicBool::new(false));
    let halt = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !halt.load(Ordering::SeqCst) {
            if !play(&player) {
                thread::yield_now();
            }
        }
    });
    (stop, handle)
}

/// The recorded sequence is admitted, and each tick's push plays one
/// granule of silence on the shared port table: stereo S16, 256 frames at
/// 48 kHz, paced by the device (depth 2, so later pushes block until it
/// plays). The port state is the tolerated non-zero answer.
#[test]
fn the_recorded_context_sequence_reaches_the_tick_and_pushes_silence() {
    const TICKS: usize = 6;
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 2, backend);
        let guest = d.guests(1).pop().unwrap();
        let worker = d.spawn(guest, |g| sequence(g, Bad::None, TICKS));
        let (stop, device_thread) = player(&device);
        let result = d.run(1);
        stop.store(true, Ordering::SeqCst);
        device_thread.join().unwrap();
        result.unwrap();
        let r = worker.join().unwrap().unwrap();
        let handles = &r[1..4];
        assert!(handles.iter().all(|&h| h > 0 && h <= i64::from(u32::MAX)));
        assert!(handles[0] != handles[1] && handles[1] != handles[2] && handles[0] != handles[2]);
        for tick in r[4..].chunks(3) {
            assert_eq!(tick, [err(Errno::EOPNOTSUPP), 0, 0]);
        }
        let dev = device.lock().unwrap();
        let format = dev.format.unwrap();
        assert_eq!(
            (
                format.channels(),
                format.sample(),
                format.granule(),
                format.rate()
            ),
            (2, Sample::S16, 256, 48_000)
        );
        assert_eq!(dev.granules.len(), TICKS);
        assert!(dev.granules.iter().all(|g| *g == vec![0; 256 * 2 * 2]));
    }
}

/// Every value or order other than the recorded one stops the session as
/// unsupported. A deviation before the port opens leaves no stream.
#[test]
fn any_other_value_or_order_stops_the_session() {
    let mut cases = vec![
        Bad::SkipInit,
        Bad::InitTwice,
        Bad::SkipReset,
        Bad::ResetTwice,
        Bad::SkipQuery,
        Bad::QueryTwice,
        Bad::ParamFault,
        Bad::NullSizeOut,
        Bad::Size,
        Bad::WorkMemory(0),
        Bad::WorkMemory(ROM),
        Bad::WorkMemory(BUF + BUF_LEN as u64 - 0xfff),
        Bad::CreateTwice,
        Bad::AttrContext,
        Bad::AttrCount,
        Bad::AttrValue(0),
        Bad::AttrValue(1),
        Bad::UserOut(0),
        Bad::UserOut(HOLE),
        Bad::UserOut(ROM),
        Bad::PortContext,
        Bad::PortOut(0),
        Bad::PortOut(HOLE),
        Bad::PortOut(ROM),
        Bad::StatePort,
        Bad::AdvanceContext,
        Bad::PushContext,
        Bad::PushArg,
    ];
    cases.extend((0..0x18).map(Bad::Param));
    // Every record byte but the padding after each id.
    cases.extend(
        (0..0x30)
            .filter(|i| !(4..8).contains(&(i % 0x18)))
            .map(Bad::Attr),
    );
    // Every port record byte but the 4 after the 32-bit user handle.
    cases.extend(
        (0..0x40)
            .filter(|i| !(0x14..0x18).contains(i))
            .map(Bad::Port),
    );
    for backend in BACKENDS {
        for &bad in &cases {
            let device = Shared::default();
            let error = stopped(&device, move |g| sequence(g, bad, 1).map(|_| 0), backend);
            assert_eq!(error, Error::UnsupportedProfile, "{bad:?}");
            let opened = device.lock().unwrap().wake.is_some();
            let late = matches!(
                bad,
                Bad::StatePort | Bad::AdvanceContext | Bad::PushContext | Bad::PushArg
            );
            assert_eq!(opened, late, "{bad:?}");
        }
    }
}

#[test]
fn context_work_memory_has_a_fixed_marshalling_bound() {
    // The marshaller runs before checking the size argument. Its admission
    // cost must use this fixed bound rather than the guest-provided length.
    assert!(matches!(
        Service::AudioCtxCreate.signature().args[1],
        Arg::Buffer {
            len: Len::Fixed(0x1000),
            null: Null::Rejected,
            write: true,
        }
    ));
}

#[test]
fn a_failed_context_port_open_leaves_the_handle_unwritten() {
    let sentinel = [0xa5; 8];
    for backend in BACKENDS {
        let device = Shared::default();
        device.lock().unwrap().lost = true;
        let mut d = audio_driver(Some(&device), 1, backend);
        let guest = d.guests(1).pop().unwrap();
        let worker = d.spawn(guest, move |g| {
            put(g, PRT, &sentinel);
            sequence(g, Bad::None, 0)
        });

        assert_eq!(d.run(1), Err(Error::UnsupportedHost));
        assert_eq!(worker.join().unwrap(), Err(Error::Closed));

        let mut output = [0; 8];
        d.memory.read_exact(GuestVa(PRT), &mut output).unwrap();
        assert_eq!(output, sentinel);
        let audio = d.dispatcher.audio.as_mut().unwrap();
        assert_eq!(audio.context.at(Stage::User), Ok(()));
        assert_eq!(audio.ports().open_ports(), 0);
    }
}

/// The padding after an attribute id and the 4 bytes after the port
/// record's 32-bit user handle are not values, so they are not read.
#[test]
fn padding_is_not_read() {
    for backend in BACKENDS {
        for bad in [Bad::Attr(5), Bad::Attr(0x18 + 7), Bad::Port(0x15)] {
            let device = Shared::default();
            device.lock().unwrap().eager = true;
            let mut d = audio_driver(Some(&device), 1, backend);
            let r = d.solo(move |g| sequence(g, bad, 1));
            assert_eq!(r.unwrap()[4..], [err(Errno::EOPNOTSUPP), 0, 0], "{bad:?}");
        }
    }
}

/// One port attribute entry: id, 4 padding bytes (never read), value
/// address, value size.
fn entry(id: u32, at: u64, size: u64) -> Vec<u8> {
    [
        &id.to_le_bytes()[..],
        &[0xcc; 4],
        &at.to_le_bytes(),
        &size.to_le_bytes(),
    ]
    .concat()
}
/// The recorded port attribute entries naming the PCM buffer `pcm`
/// (through its address at PCM_PTR), then the two words if `words` is
/// given.
fn port_entries(g: &mut Guest, pcm: u64, words: Option<[u32; 2]>) -> Vec<u8> {
    put(g, PCM_PTR, &pcm.to_le_bytes());
    let mut entries = entry(0, PCM_PTR, 8);
    if let Some([a, b]) = words {
        put(g, WORD_A, &a.to_le_bytes());
        put(g, WORD_B, &b.to_le_bytes());
        entries.extend(entry(8, WORD_A, 4));
        entries.extend(entry(4, WORD_B, 4));
    }
    entries
}
/// Calls the port attribute service on `port` with `entries` at
/// PORT_ENTRIES and their own count.
fn set_port(g: &mut Guest, port: u64, entries: &[u8]) -> Result<i64, Error> {
    put(g, PORT_ENTRIES, entries);
    let count = (entries.len() / 0x18) as u64;
    g.raw(PORT_ATTRS, &[port, PORT_ENTRIES, count])
}
/// A granule whose every byte depends on its position and on `tick`.
fn pattern(tick: usize) -> Vec<u8> {
    (0..GRANULE)
        .map(|i| (i * 7 + tick * 13 + 1) as u8)
        .collect()
}

/// The recorded tick, as the title runs it: name the PCM buffer (with or
/// without the two words), then port state, advance and push. Each push
/// plays the buffer's bytes as they are at the push (written after the
/// attribute call), through the shared port table at depth 2 against a
/// device thread; a push with no new attribute call reads the same buffer
/// again.
#[test]
fn a_push_plays_the_named_buffer_read_at_push_time() {
    const TICKS: usize = 6;
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 2, backend);
        let guest = d.guests(1).pop().unwrap();
        let worker = d.spawn(guest, |g| {
            let r = sequence(g, Bad::None, 0)?;
            let (ctx, port) = (r[1] as u64, r[3] as u64);
            let mut answers = Vec::new();
            for tick in 0..TICKS {
                let words = (tick % 2 == 1).then_some([tick as u32, u32::MAX]);
                g.fill(PCM, GRANULE, 0xee);
                let entries = port_entries(g, PCM, words);
                answers.push(set_port(g, port, &entries)?);
                answers.push(g.raw(STATE, &[port, STATE_RECORD])?);
                answers.push(g.raw(ADVANCE, &[ctx])?);
                put(g, PCM, &pattern(tick));
                answers.push(g.raw(PUSH, &[ctx, 1])?);
            }
            put(g, PCM, &pattern(TICKS));
            answers.push(g.raw(PUSH, &[ctx, 1])?);
            Ok::<_, Error>(answers)
        });
        let (stop, device_thread) = player(&device);
        let result = d.run(1);
        stop.store(true, Ordering::SeqCst);
        device_thread.join().unwrap();
        result.unwrap();
        let answers = worker.join().unwrap().unwrap();
        let eopnotsupp = err(Errno::EOPNOTSUPP);
        for tick in answers[..4 * TICKS].chunks(4) {
            assert_eq!(tick, [0, eopnotsupp, 0, 0]);
        }
        assert_eq!(answers[4 * TICKS..], [0]);
        let words = d.dispatcher.audio.as_ref().unwrap().context.words();
        assert_eq!(words, Some([5, u32::MAX]), "the last words given");
        let dev = device.lock().unwrap();
        let format = dev.format.unwrap();
        assert_eq!(
            (format.channels(), format.sample(), format.granule()),
            (2, Sample::S16, 256)
        );
        let expected: Vec<_> = (0..=TICKS).map(pattern).collect();
        assert_eq!(dev.granules, expected);
    }
}

/// The two words are stored as given, any value, never interpreted; a
/// call with the buffer entry alone replaces the buffer and keeps them.
#[test]
fn port_attribute_words_are_stored_uninterpreted() {
    for backend in BACKENDS {
        let device = Shared::default();
        device.lock().unwrap().eager = true;
        let mut d = audio_driver(Some(&device), 1, backend);
        let r = d.solo(|g| {
            let r = sequence(g, Bad::None, 0)?;
            let (ctx, port) = (r[1] as u64, r[3] as u64);
            let entries = port_entries(g, PCM, Some([0, 0x8000_0001]));
            let first = set_port(g, port, &entries)?;
            put(g, PCM2, &pattern(1));
            let entries = port_entries(g, PCM2, None);
            let second = set_port(g, port, &entries)?;
            Ok::<_, Error>([first, second, g.raw(PUSH, &[ctx, 1])?])
        });
        assert_eq!(r, Ok([0; 3]));
        let context = &d.dispatcher.audio.as_ref().unwrap().context;
        assert_eq!(context.words(), Some([0, 0x8000_0001]));
        assert_eq!(context.buffer(), Some(PCM2));
        assert_eq!(device.lock().unwrap().granules, [pattern(1)]);
    }
}

/// One deviation from the recorded port attribute call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BadAttr {
    /// Another issued handle: the context or the user.
    Handle(u64),
    /// Another count over the three recorded entries.
    Count(u64),
    /// Flips one byte of the three recorded entries.
    Byte(usize),
    EntriesFault,
    PointerFault,
    /// The named PCM buffer at this address.
    Buffer(u64),
    /// The value address of the word entry at this byte offset faults.
    WordFault(usize),
}

/// Every other port attribute call stops the session as unsupported. A
/// stopped call queues nothing and stores nothing: the buffer and words
/// an earlier admitted call stored are unchanged.
#[test]
fn any_other_port_attribute_call_stops_the_session() {
    let mut cases = vec![
        BadAttr::Handle(u64::from(CONTEXT)),
        BadAttr::Handle(u64::from(USER)),
        BadAttr::Count(0),
        BadAttr::Count(2),
        BadAttr::Count(4),
        BadAttr::EntriesFault,
        BadAttr::PointerFault,
        BadAttr::Buffer(HOLE),
        BadAttr::Buffer(0),
        // Runs past the end of its mapping.
        BadAttr::Buffer(DATA + 4096 - 16),
        BadAttr::WordFault(0x18),
        BadAttr::WordFault(0x30),
    ];
    // Each entry's id and value size bytes.
    cases.extend(
        (0..0x48)
            .filter(|i| matches!(i % 0x18, 0..4 | 16..24))
            .map(BadAttr::Byte),
    );
    for backend in BACKENDS {
        for &bad in &cases {
            let device = Shared::default();
            let body = move |g: &mut Guest| {
                let port = sequence(g, Bad::None, 0)?[3] as u64;
                // An admitted call first, whose stored state must survive.
                let entries = port_entries(g, PCM2, Some([7, 9]));
                assert_eq!(set_port(g, port, &entries)?, 0);
                let pcm = match bad {
                    BadAttr::Buffer(at) => at,
                    _ => PCM,
                };
                let mut entries = port_entries(g, pcm, Some([1, 2]));
                let (mut handle, mut count, mut at) = (port, 3, PORT_ENTRIES);
                let hole = HOLE.to_le_bytes();
                match bad {
                    BadAttr::Handle(h) => handle = h,
                    BadAttr::Count(n) => count = n,
                    BadAttr::Byte(i) => entries[i] ^= 1,
                    BadAttr::EntriesFault => at = HOLE,
                    BadAttr::PointerFault => entries[8..16].copy_from_slice(&hole),
                    BadAttr::WordFault(e) => entries[e + 8..e + 16].copy_from_slice(&hole),
                    _ => {}
                }
                // A fourth admissible-looking entry, for the count of 4.
                entries.extend(entry(0, PCM_PTR, 8));
                put(g, PORT_ENTRIES, &entries);
                g.raw(PORT_ATTRS, &[handle, at, count])
            };
            let mut d = audio_driver(Some(&device), 1, backend);
            let guest = d.guests(1).pop().unwrap();
            let worker = d.spawn(guest, body);
            assert_eq!(d.run(1), Err(Error::UnsupportedProfile), "{bad:?}");
            assert_eq!(worker.join().unwrap(), Err(Error::Closed), "{bad:?}");
            assert!(device.lock().unwrap().granules.is_empty(), "{bad:?}");
            let context = &d.dispatcher.audio.as_ref().unwrap().context;
            let stored = (context.buffer(), context.words());
            assert_eq!(stored, (Some(PCM2), Some([7, 9])), "{bad:?}");
        }
    }
}

/// Outputs and the record of the declined creates, and the bytes an
/// output holds until a call writes it.
const SLOT_OUT: u64 = BUF + 0x500;
const USER_OUT: u64 = BUF + 0x508;
const SLOT_PARAM: u64 = BUF + 0x540;
const UNSET: [u8; 4] = [0xa5; 4];
/// The recorded non-main port records' first four words: a per-slot port,
/// then the two per-user ports.
const SLOT_HEAD: [u32; 4] = [0x100, 0x100, 48_000, 0];
const USER_HEADS: [[u32; 4]; 2] = [[3, 0x100, 48_000, 0], [6, 0x200, 48_000, 0]];
/// The recorded slot count; the per-tick loop names every slot.
const SLOTS: usize = 36;
/// The handle the title stores for a refused create, as a 32-bit handle
/// argument and as the sign-extended register.
const FAILED: [u64; 2] = [u32::MAX as u64, u64::MAX];

/// A port parameter record: four head words, the user handle, then zeros.
fn port_record(head: [u32; 4], user: u32) -> Vec<u8> {
    let mut record = le(&[head[0], head[1], head[2], head[3], user]);
    record.resize(0x40, 0);
    record
}

/// The title's sequence once the main port exists: a slot create is
/// declined (EOPNOTSUPP, nothing written), the title stores -1 for it, and
/// each tick names a buffer on all 36 slots through -1 (EBADF each, nothing
/// stored) before naming the main buffer, advancing and pushing. Every
/// push still plays the main mix as it is at the push, through one port,
/// against a device thread at depth 2.
#[test]
fn a_declined_slot_and_its_attribute_calls_leave_the_main_mix_playing() {
    const TICKS: usize = 3;
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 2, backend);
        let guest = d.guests(1).pop().unwrap();
        let worker = d.spawn(guest, |g| {
            let r = sequence(g, Bad::None, 0)?;
            let (ctx, user, port) = (r[1] as u64, r[2] as u32, r[3] as u64);
            put(g, SLOT_PARAM, &port_record(SLOT_HEAD, user));
            put(g, SLOT_OUT, &UNSET);
            let mut answers = vec![g.raw(PORT_NEW, &[ctx, SLOT_PARAM, SLOT_OUT])?];
            assert_eq!(
                g.read(SLOT_OUT, 4),
                UNSET,
                "a declined create writes nothing"
            );
            for tick in 0..TICKS {
                for slot in 0..SLOTS {
                    let words = (slot % 2 == 1).then_some([slot as u32, 1]);
                    let entries = port_entries(g, PCM2, words);
                    answers.push(set_port(g, FAILED[slot % 2], &entries)?);
                }
                let entries = port_entries(g, PCM, None);
                answers.push(set_port(g, port, &entries)?);
                answers.push(g.raw(ADVANCE, &[ctx])?);
                put(g, PCM, &pattern(tick));
                answers.push(g.raw(PUSH, &[ctx, 1])?);
            }
            Ok::<_, Error>(answers)
        });
        let (stop, device_thread) = player(&device);
        let result = d.run(1);
        stop.store(true, Ordering::SeqCst);
        device_thread.join().unwrap();
        result.unwrap();
        let answers = worker.join().unwrap().unwrap();
        assert_eq!(answers[0], err(Errno::EOPNOTSUPP));
        assert_eq!(answers.len(), 1 + TICKS * (SLOTS + 3));
        for tick in answers[1..].chunks(SLOTS + 3) {
            assert_eq!(tick[..SLOTS], [err(Errno::EBADF); SLOTS]);
            assert_eq!(tick[SLOTS..], [0, 0, 0]);
        }
        let audio = d.dispatcher.audio.as_mut().unwrap();
        // Only the main buffer was stored; the slot calls stored nothing.
        let stored = (audio.context.buffer(), audio.context.words());
        assert_eq!(stored, (Some(PCM), None));
        assert!(
            audio.ports().is_open(1) && !audio.ports().is_open(2),
            "one port"
        );
        let expected: Vec<_> = (0..TICKS).map(pattern).collect();
        assert_eq!(device.lock().unwrap().granules, expected);
    }
}

/// The per-user helpers' calls and stray handles are declined, writing
/// and reading nothing, before the sequence starts and after the main
/// port exists, and the sequence and its push are unaffected: a port call
/// on a handle never issued is EBADF (the port handle before the port
/// exists included, and with entries the call would fault on), a user
/// other than the system user and a per-user port record are EOPNOTSUPP.
#[test]
fn per_user_and_stray_handle_calls_are_declined_and_write_nothing() {
    for backend in BACKENDS {
        let device = Shared::default();
        device.lock().unwrap().eager = true;
        let mut d = audio_driver(Some(&device), 1, backend);
        let r = d.solo(|g| {
            put(g, USER_OUT, &UNSET);
            put(g, SLOT_OUT, &UNSET);
            for output in [0, HOLE, ROM] {
                assert_eq!(g.raw(USER_NEW, &[1, output])?, err(Errno::EOPNOTSUPP));
            }
            let port = u64::from(PORT);
            let early = [
                g.raw(PORT_DESTROY, &[FAILED[0]])?,
                g.raw(USER_NEW, &[1, USER_OUT])?,
                g.raw(STATE, &[port, STATE_RECORD])?,
                g.raw(PORT_ATTRS, &[port, PORT_ENTRIES, 1])?,
            ];
            let r = sequence(g, Bad::None, 0)?;
            let (ctx, user) = (r[1] as u64, r[2] as u32);
            let mut late = Vec::new();
            for handle in [FAILED[0], FAILED[1], 0, port + 1] {
                late.push(g.raw(PORT_DESTROY, &[handle])?);
                late.push(g.raw(STATE, &[handle, STATE_RECORD])?);
                // Unmapped entries and an unrecorded count: nothing is read.
                late.push(g.raw(PORT_ATTRS, &[handle, HOLE, 99])?);
            }
            let mut declined = Vec::new();
            for id in [1, 0x1000_0001, u64::MAX, 0xfe] {
                declined.push(g.raw(USER_NEW, &[id, USER_OUT])?);
            }
            for head in USER_HEADS {
                for named in [user, u32::MAX] {
                    put(g, SLOT_PARAM, &port_record(head, named));
                    declined.push(g.raw(PORT_NEW, &[ctx, SLOT_PARAM, SLOT_OUT])?);
                }
            }
            put(g, SLOT_PARAM, &port_record(SLOT_HEAD, user));
            for output in [0, HOLE, ROM] {
                declined.push(g.raw(USER_NEW, &[1, output])?);
                declined.push(g.raw(PORT_NEW, &[ctx, SLOT_PARAM, output])?);
            }
            let outputs = [g.read(USER_OUT, 4), g.read(SLOT_OUT, 4)];
            let push = g.raw(PUSH, &[ctx, 1])?;
            Ok::<_, Error>((early, late, declined, outputs, push))
        });
        let (early, late, declined, outputs, push) = r.unwrap();
        let (ebadf, eopnotsupp) = (err(Errno::EBADF), err(Errno::EOPNOTSUPP));
        assert_eq!(early, [ebadf, eopnotsupp, ebadf, ebadf]);
        assert_eq!(late, [ebadf; 12]);
        assert_eq!(declined, [eopnotsupp; 14]);
        assert_eq!(outputs, [UNSET; 2], "a declined create writes nothing");
        assert_eq!(push, 0);
        assert_eq!(device.lock().unwrap().granules, [vec![0; GRANULE]]);
    }
}

type Body = fn(&mut Guest) -> Result<i64, Error>;
/// Runs the recorded sequence to the main port, then `call` with the
/// context and user handles.
fn after_port(
    g: &mut Guest,
    call: impl FnOnce(&mut Guest, u64, u32) -> Result<i64, Error>,
) -> Result<i64, Error> {
    let r = sequence(g, Bad::None, 0)?;
    call(g, r[1] as u64, r[2] as u32)
}
/// A port create on `ctx` with `record`.
fn port_create(g: &mut Guest, ctx: u64, record: &[u8]) -> Result<i64, Error> {
    put(g, SLOT_PARAM, record);
    g.raw(PORT_NEW, &[ctx, SLOT_PARAM, SLOT_OUT])
}

/// What stays unestablished still stops the session: a declined record
/// before the main port or on another context, an unrecorded record, a
/// second main port, destroying any issued handle (the context before the
/// port included), and port state on an issued handle of another kind.
#[test]
fn issued_handles_and_unrecorded_creates_still_stop_the_session() {
    let cases: [(&str, Body); 10] = [
        ("slot before the main port", |g| {
            g.raw(INIT, &[])?;
            port_create(g, u64::from(CONTEXT), &port_record(SLOT_HEAD, USER))
        }),
        ("slot on another context", |g| {
            after_port(g, |g, ctx, user| {
                port_create(g, ctx + 1, &port_record(SLOT_HEAD, user))
            })
        }),
        ("slot with a non-zero tail", |g| {
            after_port(g, |g, ctx, user| {
                let mut record = port_record(SLOT_HEAD, user);
                record[0x3f] = 1;
                port_create(g, ctx, &record)
            })
        }),
        ("an unrecorded head", |g| {
            after_port(g, |g, ctx, user| {
                port_create(g, ctx, &port_record([0x100, 0x100, 48_000, 2], user))
            })
        }),
        ("a second main port", |g| {
            after_port(g, |g, ctx, user| {
                port_create(g, ctx, &port_record([0, 0x800, 48_000, 2], user))
            })
        }),
        ("destroy the context", |g| {
            after_port(g, |g, ctx, _| g.raw(PORT_DESTROY, &[ctx]))
        }),
        ("destroy the user", |g| {
            after_port(g, |g, _, user| g.raw(PORT_DESTROY, &[u64::from(user)]))
        }),
        ("destroy the port", |g| {
            after_port(g, |g, _, _| g.raw(PORT_DESTROY, &[u64::from(PORT)]))
        }),
        ("destroy the context before the port", |g| {
            g.raw(INIT, &[])?;
            g.raw(RESET, &[PARAM])?;
            put(g, PARAM, &le(&[3, 36, 0, 2, 256, 1]));
            g.raw(QUERY, &[PARAM, SIZE])?;
            g.raw(CREATE, &[PARAM, MEMORY, 0x1000, CTX])?;
            g.raw(PORT_DESTROY, &[u64::from(CONTEXT)])
        }),
        ("state on the user", |g| {
            after_port(g, |g, _, user| {
                g.raw(STATE, &[u64::from(user), STATE_RECORD])
            })
        }),
    ];
    for backend in BACKENDS {
        for (name, body) in cases {
            let device = Shared::default();
            let error = stopped(&device, body, backend);
            assert_eq!(error, Error::UnsupportedProfile, "{name}");
            assert!(device.lock().unwrap().granules.is_empty(), "{name}");
        }
    }
}

/// A push completes only from device progress: with the port at its depth
/// and no progress, it stays blocked however long the driver runs.
#[test]
fn without_device_progress_a_push_stays_blocked() {
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 1, backend);
        let guest = d.guests(1).pop().unwrap();
        let _worker = d.spawn(guest, |g| sequence(g, Bad::None, 2));
        d.run_while(|d| !blocked(d)).unwrap();
        let until = Instant::now() + Duration::from_millis(50);
        d.run_while(|_| Instant::now() < until).unwrap();
        assert!(blocked(&mut d));
        assert!(!d.dispatcher.has_ready());
        assert_eq!(device.lock().unwrap().granules.len(), 1);
        assert_eq!(d.cancel(), 1);
    }
}

/// A device failure under a blocked push stops the session instead of
/// answering a status the context library has not established.
#[test]
fn a_lost_device_under_a_push_stops_the_session() {
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 1, backend);
        let guest = d.guests(1).pop().unwrap();
        let worker = d.spawn(guest, |g| sequence(g, Bad::None, 2));
        d.run_while(|d| !blocked(d)).unwrap();
        let wake = {
            let mut dev = device.lock().unwrap();
            dev.lost = true;
            dev.wake.clone().unwrap()
        };
        wake();
        assert_eq!(d.run(1), Err(Error::UnsupportedHost));
        assert_eq!(worker.join().unwrap(), Err(Error::Closed));
    }
}

/// Port-style calls cannot reach the context port: its table handle is
/// EBADF to them (not a session stop, as a setter on an open port is),
/// and the context port keeps playing afterwards.
#[test]
fn port_style_calls_cannot_reach_the_context_port() {
    for backend in BACKENDS {
        let device = Shared::default();
        device.lock().unwrap().eager = true;
        let mut d = audio_driver(Some(&device), 1, backend);
        let r = d.solo(|g| {
            let ctx = sequence(g, Bad::None, 0)?[1] as u64;
            g.fill(BUF + 0x2000, GRANULE, 9);
            // The first port opened in a fresh table is handle 1.
            let classic = [
                g.raw(OUTPUT, &[1, BUF + 0x2000])?,
                g.raw(OUTPUT, &[1, 0])?,
                g.raw(VOLUME, &[1, 1, DATA])?,
                g.raw(MIX, &[1, UNITY])?,
                g.raw(CLOSE, &[1])?,
            ];
            let push = g.raw(PUSH, &[ctx, 1])?;
            Ok::<_, Error>((classic, push))
        });
        let (classic, push) = r.unwrap();
        assert_eq!(classic, [err(Errno::EBADF); 5]);
        assert_eq!(push, 0);
        let dev = device.lock().unwrap();
        assert_eq!(dev.granules, [vec![0; GRANULE]], "only the push played");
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

/// Two pushers at once (one blocked, one arriving) is not established, so
/// the second stops the session instead of answering a status.
#[test]
fn a_second_pusher_while_one_is_blocked_stops_the_session() {
    for backend in BACKENDS {
        let device = Shared::default();
        let mut d = audio_driver(Some(&device), 1, backend);
        let [first, second]: [Guest; 2] = d.guests(2).try_into().ok().unwrap();
        let _a = d.spawn(first, |g| sequence(g, Bad::None, 2));
        let step = Arc::new(AtomicUsize::new(0));
        let go = Arc::clone(&step);
        let b = d.spawn(second, move |g| {
            await_step(g, &go, 1)?;
            let ctx = u64::from(half(g, CTX));
            g.raw(PUSH, &[ctx, 1])
        });
        d.run_while(|d| !blocked(d)).unwrap();
        step.store(1, Ordering::SeqCst);
        assert_eq!(d.run(2), Err(Error::UnsupportedProfile));
        assert_eq!(b.join().unwrap(), Err(Error::Closed));
    }
}

/// A push on a port whose device already failed stops the session at the
/// call (no block), as a host failure.
#[test]
fn a_push_on_a_failed_device_stops_the_session() {
    for backend in BACKENDS {
        let device = Shared::default();
        let lose = Arc::clone(&device);
        let error = stopped(
            &device,
            move |g| {
                let ctx = sequence(g, Bad::None, 0)?[1] as u64;
                lose.lock().unwrap().lost = true;
                g.raw(PUSH, &[ctx, 1])
            },
            backend,
        );
        assert_eq!(error, Error::UnsupportedHost);
        assert!(device.lock().unwrap().granules.is_empty());
    }
}
