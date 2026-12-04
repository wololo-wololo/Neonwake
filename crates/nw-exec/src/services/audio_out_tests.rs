//! Authored audio output port tests over a manual device. No host audio
//! device, clock or target data is used.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

/// What one manual stream received and how far it has "played".
#[derive(Default)]
struct Device {
    granules: Vec<Vec<u8>>,
    played: u64,
    lost: bool,
    /// Refuse `queue` only, while `played` still answers.
    refuse_queue: bool,
    /// Report this instead of `played` (a broken device).
    bogus: Option<u64>,
    closed: bool,
    depth: u32,
    wake: Option<Wake>,
}
type Shared = Arc<Mutex<Device>>;

struct Manual {
    /// Formats this device refuses.
    refuse: Option<Format>,
    lose_on_open: bool,
    streams: Arc<Mutex<Vec<Shared>>>,
}
struct ManualStream(Shared);
impl Sink for Manual {
    fn open(
        &mut self,
        format: Format,
        depth: u32,
        wake: Wake,
    ) -> Result<Box<dyn Stream>, DeviceError> {
        if self.lose_on_open {
            return Err(DeviceError::Lost);
        }
        if self.refuse == Some(format) {
            return Err(DeviceError::Unsupported);
        }
        let device = Arc::new(Mutex::new(Device {
            depth,
            wake: Some(wake),
            ..Device::default()
        }));
        self.streams.lock().unwrap().push(Arc::clone(&device));
        Ok(Box::new(ManualStream(device)))
    }
}
impl Stream for ManualStream {
    fn queue(&mut self, granule: &[u8]) -> Result<(), DeviceError> {
        let mut d = self.0.lock().unwrap();
        if d.lost || d.refuse_queue {
            return Err(DeviceError::Lost);
        }
        // The port must never exceed the depth it opened with.
        assert!(d.granules.len() as u64 - d.played < u64::from(d.depth));
        d.granules.push(granule.to_vec());
        Ok(())
    }
    fn played(&self) -> Result<u64, DeviceError> {
        let d = self.0.lock().unwrap();
        if d.lost {
            return Err(DeviceError::Lost);
        }
        Ok(d.bogus.unwrap_or(d.played))
    }
}
impl Drop for ManualStream {
    fn drop(&mut self) {
        self.0.lock().unwrap().closed = true;
    }
}

struct Rig {
    ports: Ports<u32>,
    streams: Arc<Mutex<Vec<Shared>>>,
    wakes: Arc<AtomicUsize>,
}
fn rig_with(depth: u32, refuse: Option<Format>, lose_on_open: bool) -> Rig {
    let streams = Arc::new(Mutex::new(Vec::new()));
    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakes);
    let sink = Manual {
        refuse,
        lose_on_open,
        streams: Arc::clone(&streams),
    };
    let wake: Wake = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    Rig {
        ports: Ports::new(Box::new(sink), depth, wake).unwrap(),
        streams,
        wakes,
    }
}
fn rig(depth: u32) -> Rig {
    rig_with(depth, None, false)
}
impl Rig {
    fn device(&self, i: usize) -> Shared {
        Arc::clone(&self.streams.lock().unwrap()[i])
    }
    fn play(&self, i: usize, n: u64) {
        let d = self.device(i);
        let mut d = d.lock().unwrap();
        d.played += n;
        assert!(d.played <= d.granules.len() as u64);
    }
    fn out(&mut self, h: u64, g: Option<&[u8]>, token: u32) -> Result<Step, Errno> {
        self.ports
            .output(h, g, || Ok::<_, ()>(token))
            .expect("block never fails here")
    }
    fn progress(&mut self) -> Vec<(u32, Result<(), Errno>)> {
        let mut done = Vec::new();
        self.ports.progress(|t, r| done.push((t, r)));
        done
    }
}
fn stereo(granule: u32) -> Format {
    Format::new(2, Sample::S16, granule, RATE).unwrap()
}
fn granule(format: Format, fill: u8) -> Vec<u8> {
    vec![fill; format.granule_bytes()]
}

#[test]
fn eio_is_freebsd_code() {
    assert_eq!(Errno::EIO.0, 5);
}

#[test]
fn format_admits_exact_subset_only() {
    for channels in 0..=9 {
        for g in [
            0,
            1,
            255,
            256,
            257,
            512,
            768,
            1792,
            2047,
            2048,
            2049,
            2304,
            u32::MAX,
        ] {
            for rate in [0, 44_100, 47_999, RATE, 48_001, 96_000] {
                for sample in [Sample::S16, Sample::F32] {
                    let ok = matches!(channels, 1 | 2 | 8)
                        && g.is_multiple_of(256)
                        && (256..=2048).contains(&g)
                        && rate == RATE;
                    let got = Format::new(channels, sample, g, rate);
                    assert_eq!(got.is_ok(), ok, "{channels} {g} {rate} {sample:?}");
                    if !ok {
                        assert_eq!(got, Err(Errno::EINVAL));
                    }
                }
            }
        }
    }
}

/// The data-format word picks one of six authored (channels, sample)
/// pairs; every other word is EINVAL, and the granule and rate are still
/// checked by `Format::new`.
#[test]
fn format_word_names_exactly_six_layouts() {
    let expected = [
        (1, Sample::S16),
        (2, Sample::S16),
        (8, Sample::S16),
        (1, Sample::F32),
        (2, Sample::F32),
        (8, Sample::F32),
    ];
    for (param, (channels, sample)) in (0u32..).zip(expected) {
        let f = Format::from_param(param, 256, RATE).unwrap();
        assert_eq!(
            (f.channels(), f.sample(), f.granule()),
            (channels, sample, 256)
        );
        assert_eq!(Format::from_param(param, 300, RATE), Err(Errno::EINVAL));
        assert_eq!(Format::from_param(param, 256, 44_100), Err(Errno::EINVAL));
    }
    for param in [6, 7, 8, 0x100, 1 << 31, u32::MAX] {
        assert_eq!(Format::from_param(param, 256, RATE), Err(Errno::EINVAL));
    }
}

/// Handles are answered in a 32-bit signed result: the last one issued
/// is `i32::MAX`, and the open after it is EAGAIN with no stream opened.
#[test]
fn handles_stop_at_the_largest_positive_int() {
    let mut r = rig(1);
    let f = stereo(256);
    r.ports.next = MAX_HANDLE;
    assert_eq!(r.ports.open(f), Ok(i32::MAX as u64));
    assert_eq!(r.ports.open(f), Err(Errno::EAGAIN));
    assert_eq!(
        r.streams.lock().unwrap().len(),
        1,
        "no stream for the refusal"
    );
    assert!(r.ports.is_open(i32::MAX as u64));
}

#[test]
fn granule_bytes_are_exact_and_within_one_copy() {
    let f = Format::new(1, Sample::S16, 256, RATE).unwrap();
    assert_eq!(f.granule_bytes(), 512);
    let f = Format::new(2, Sample::F32, 1024, RATE).unwrap();
    assert_eq!(f.granule_bytes(), 8192);
    let largest = Format::new(8, Sample::F32, GRANULE_MAX, RATE).unwrap();
    assert_eq!(largest.granule_bytes(), crate::services::MAX_COPY as usize);
}

#[test]
fn depth_is_bounded() {
    for depth in [0, MAX_DEPTH + 1] {
        let sink = Manual {
            refuse: None,
            lose_on_open: false,
            streams: Arc::default(),
        };
        assert!(Ports::<u32>::new(Box::new(sink), depth, Arc::new(|| {})).is_none());
    }
}

#[test]
fn handles_are_real_unique_and_never_reused() {
    let mut r = rig(2);
    let f = stereo(256);
    let a = r.ports.open(f).unwrap();
    let b = r.ports.open(f).unwrap();
    assert_ne!(a, 0);
    assert_ne!(a, b);
    assert_eq!(r.ports.close(a), Ok(None));
    assert!(r.device(0).lock().unwrap().closed, "close drops the stream");
    let c = r.ports.open(f).unwrap();
    assert!(c != a && c != b);
    for bad in [0, a, u64::MAX] {
        assert_eq!(r.ports.granule_bytes(bad), Err(Errno::EBADF));
        assert_eq!(r.out(bad, Some(&granule(f, 1)), 0), Err(Errno::EBADF));
        assert_eq!(r.ports.close(bad), Err(Errno::EBADF));
    }
    assert_eq!(r.ports.open_ports(), 2);
}

#[test]
fn port_cap_and_refused_opens_make_no_handle() {
    let f = stereo(512);
    let mut r = rig_with(1, Some(f), false);
    assert_eq!(r.ports.open(f), Err(Errno::EOPNOTSUPP));
    assert_eq!(r.ports.open_ports(), 0);
    let g = stereo(256);
    let handles: Vec<_> = (0..MAX_PORTS).map(|_| r.ports.open(g).unwrap()).collect();
    assert_eq!(r.ports.open(g), Err(Errno::EAGAIN));
    assert_eq!(r.streams.lock().unwrap().len(), MAX_PORTS);
    r.ports.close(handles[3]).unwrap();
    assert!(r.ports.open(g).is_ok());

    let mut lost = rig_with(1, None, true);
    assert_eq!(lost.ports.open(g), Err(Errno::EIO));
    assert_eq!(lost.ports.open_ports(), 0);
}

#[test]
fn wrong_length_is_einval_and_queues_nothing() {
    let mut r = rig(2);
    let f = stereo(256);
    let h = r.ports.open(f).unwrap();
    for len in [0, 1, f.granule_bytes() - 1, f.granule_bytes() + 1] {
        assert_eq!(r.out(h, Some(&vec![0; len]), 0), Err(Errno::EINVAL));
    }
    assert!(r.device(0).lock().unwrap().granules.is_empty());
}

#[test]
fn granules_are_copied_in_order_and_block_at_depth() {
    let mut r = rig(2);
    let f = Format::new(8, Sample::F32, 256, RATE).unwrap();
    let h = r.ports.open(f).unwrap();
    let mut source = granule(f, 1);
    assert_eq!(r.out(h, Some(&source), 0), Ok(Step::Done));
    // The guest buffer is the guest's again once the call returns.
    source.fill(9);
    assert_eq!(r.out(h, Some(&granule(f, 2)), 0), Ok(Step::Done));
    assert_eq!(r.out(h, Some(&granule(f, 3)), 7), Ok(Step::Blocked));
    assert!(r.ports.has_pending());
    // A second caller on the same port is refused, not queued silently.
    assert_eq!(r.out(h, Some(&granule(f, 4)), 8), Err(Errno::EBUSY));
    assert_eq!(r.out(h, None, 8), Err(Errno::EBUSY));
    // Without device progress nothing completes, however often it polls.
    for _ in 0..10 {
        assert!(r.progress().is_empty());
    }
    r.play(0, 1);
    assert_eq!(r.progress(), vec![(7, Ok(()))]);
    assert!(!r.ports.has_pending());
    let d = r.device(0);
    let fills: Vec<u8> = d.lock().unwrap().granules.iter().map(|g| g[0]).collect();
    assert_eq!(fills, [1, 2, 3]);
    assert!(
        d.lock()
            .unwrap()
            .granules
            .iter()
            .all(|g| g.len() == f.granule_bytes())
    );
}

#[test]
fn drain_waits_until_everything_played() {
    let mut r = rig(3);
    let f = stereo(256);
    let h = r.ports.open(f).unwrap();
    assert_eq!(r.out(h, None, 0), Ok(Step::Done));
    for i in 0..3 {
        assert_eq!(r.out(h, Some(&granule(f, i)), 0), Ok(Step::Done));
    }
    assert_eq!(r.out(h, None, 5), Ok(Step::Blocked));
    r.play(0, 2);
    assert!(r.progress().is_empty());
    r.play(0, 1);
    assert_eq!(r.progress(), vec![(5, Ok(()))]);
    assert_eq!(r.out(h, None, 0), Ok(Step::Done));
}

#[test]
fn close_returns_blocked_caller_and_ports_are_independent() {
    let mut r = rig(1);
    let f = stereo(256);
    let (a, b) = (r.ports.open(f).unwrap(), r.ports.open(f).unwrap());
    for h in [a, b] {
        assert_eq!(r.out(h, Some(&granule(f, 1)), 0), Ok(Step::Done));
    }
    assert_eq!(r.out(a, Some(&granule(f, 2)), 10), Ok(Step::Blocked));
    assert_eq!(r.out(b, Some(&granule(f, 2)), 20), Ok(Step::Blocked));
    assert_eq!(r.ports.close(a), Ok(Some(10)));
    r.play(0, 1);
    assert!(r.progress().is_empty(), "the closed port's device is gone");
    r.play(1, 1);
    assert_eq!(r.progress(), vec![(20, Ok(()))]);
    assert_eq!(r.device(0).lock().unwrap().granules.len(), 1);
}

#[test]
fn device_loss_is_eio_for_blocked_and_later_callers() {
    let mut r = rig(1);
    let f = stereo(256);
    let h = r.ports.open(f).unwrap();
    assert_eq!(r.out(h, Some(&granule(f, 1)), 0), Ok(Step::Done));
    assert_eq!(r.out(h, Some(&granule(f, 2)), 3), Ok(Step::Blocked));
    r.device(0).lock().unwrap().lost = true;
    assert_eq!(r.progress(), vec![(3, Err(Errno::EIO))]);
    // It stays failed even if the device later looks healthy.
    r.device(0).lock().unwrap().lost = false;
    assert_eq!(r.out(h, Some(&granule(f, 4)), 0), Err(Errno::EIO));
    assert_eq!(r.out(h, None, 0), Err(Errno::EIO));
    assert_eq!(r.device(0).lock().unwrap().granules.len(), 1);
    assert_eq!(r.ports.close(h), Ok(None));
}

#[test]
fn queue_failure_is_eio() {
    let mut r = rig(2);
    let f = stereo(256);
    let h = r.ports.open(f).unwrap();
    r.device(0).lock().unwrap().refuse_queue = true;
    assert_eq!(r.out(h, Some(&granule(f, 1)), 0), Err(Errno::EIO));
    // A failed queue fails the port even if the device later recovers.
    r.device(0).lock().unwrap().refuse_queue = false;
    assert_eq!(r.out(h, Some(&granule(f, 2)), 0), Err(Errno::EIO));
    assert_eq!(r.out(h, None, 0), Err(Errno::EIO));
    assert!(r.device(0).lock().unwrap().granules.is_empty());
}

#[test]
fn queue_failure_while_completing_is_eio() {
    struct Flaky(Shared);
    impl Stream for Flaky {
        fn queue(&mut self, g: &[u8]) -> Result<(), DeviceError> {
            let mut d = self.0.lock().unwrap();
            if d.granules.len() == 1 {
                return Err(DeviceError::Lost);
            }
            d.granules.push(g.to_vec());
            Ok(())
        }
        fn played(&self) -> Result<u64, DeviceError> {
            Ok(self.0.lock().unwrap().played)
        }
    }
    struct FlakySink(Shared);
    impl Sink for FlakySink {
        fn open(&mut self, _: Format, _: u32, _: Wake) -> Result<Box<dyn Stream>, DeviceError> {
            Ok(Box::new(Flaky(Arc::clone(&self.0))))
        }
    }
    let device: Shared = Arc::default();
    let sink = FlakySink(Arc::clone(&device));
    let mut ports = Ports::<u32>::new(Box::new(sink), 1, Arc::new(|| {})).unwrap();
    let f = stereo(256);
    let h = ports.open(f).unwrap();
    let g = granule(f, 0);
    assert_eq!(
        ports.output(h, Some(&g), || Ok::<_, ()>(0)),
        Ok(Ok(Step::Done))
    );
    assert_eq!(
        ports.output(h, Some(&g), || Ok::<_, ()>(4)),
        Ok(Ok(Step::Blocked))
    );
    device.lock().unwrap().played = 1;
    let mut done = Vec::new();
    ports.progress(|t, r| done.push((t, r)));
    assert_eq!(done, vec![(4, Err(Errno::EIO))]);
}

#[test]
fn a_device_that_breaks_monotonicity_fails_the_port() {
    let mut r = rig(2);
    let f = stereo(256);
    let h = r.ports.open(f).unwrap();
    assert_eq!(r.out(h, Some(&granule(f, 1)), 0), Ok(Step::Done));
    // More played than queued is a device bug, never progress.
    r.device(0).lock().unwrap().bogus = Some(2);
    assert_eq!(r.out(h, Some(&granule(f, 2)), 0), Err(Errno::EIO));
    r.device(0).lock().unwrap().bogus = None;
    assert_eq!(r.out(h, None, 0), Err(Errno::EIO));
}

#[test]
fn block_failure_keeps_no_pending_state() {
    let mut r = rig(1);
    let f = stereo(256);
    let h = r.ports.open(f).unwrap();
    assert_eq!(r.out(h, Some(&granule(f, 1)), 0), Ok(Step::Done));
    let got = r
        .ports
        .output(h, Some(&granule(f, 2)), || Err::<u32, _>("host"));
    assert_eq!(got, Err("host"));
    assert!(!r.ports.has_pending());
    assert_eq!(r.device(0).lock().unwrap().granules.len(), 1);
}

#[test]
fn drain_returns_every_token_and_keeps_ports() {
    let mut r = rig(1);
    let f = stereo(256);
    let hs: Vec<_> = (0..3).map(|_| r.ports.open(f).unwrap()).collect();
    for (i, &h) in hs.iter().enumerate() {
        assert_eq!(r.out(h, Some(&granule(f, 0)), 0), Ok(Step::Done));
        assert_eq!(r.out(h, None, i as u32 + 1), Ok(Step::Blocked));
    }
    let mut tokens = r.ports.drain();
    tokens.sort_unstable();
    assert_eq!(tokens, [1, 2, 3]);
    assert!(!r.ports.has_pending());
    assert_eq!(r.ports.open_ports(), 3);
    for i in 0..3 {
        r.play(i, 1);
    }
    assert!(r.progress().is_empty());
}

#[test]
fn streams_receive_the_wake_and_depth() {
    let mut r = rig(4);
    r.ports.open(stereo(256)).unwrap();
    let d = r.device(0);
    let wake = d.lock().unwrap().wake.clone().unwrap();
    assert_eq!(d.lock().unwrap().depth, 4);
    wake();
    assert_eq!(r.wakes.load(Ordering::SeqCst), 1);
}

/// A device thread plays granules in real time and wakes the driver; the
/// driver only answers a blocked caller after a wake. Repeated 100 times.
#[test]
fn device_thread_progress_wakes_driver() {
    for _ in 0..100 {
        let signal = Arc::new((Mutex::new(0u64), Condvar::new()));
        let streams: Arc<Mutex<Vec<Shared>>> = Arc::default();
        let sink = Manual {
            refuse: None,
            lose_on_open: false,
            streams: Arc::clone(&streams),
        };
        let s = Arc::clone(&signal);
        let wake: Wake = Arc::new(move || {
            *s.0.lock().unwrap() += 1;
            s.1.notify_all();
        });
        let mut ports = Ports::<u32>::new(Box::new(sink), 2, wake).unwrap();
        let f = stereo(256);
        let h = ports.open(f).unwrap();
        let device = Arc::clone(&streams.lock().unwrap()[0]);
        const TOTAL: u64 = 16;
        let player = std::thread::spawn(move || {
            let mut played = 0;
            while played < TOTAL {
                let mut d = device.lock().unwrap();
                if (d.granules.len() as u64) > played {
                    played += 1;
                    d.played = played;
                    let wake = d.wake.clone().unwrap();
                    drop(d);
                    wake();
                } else {
                    drop(d);
                    std::thread::yield_now();
                }
            }
        });
        let mut seen = 0;
        for i in 0..TOTAL as u32 {
            match ports.output(h, Some(&granule(f, i as u8)), || Ok::<_, ()>(i)) {
                Ok(Ok(Step::Done)) => continue,
                Ok(Ok(Step::Blocked)) => {}
                other => panic!("{other:?}"),
            }
            loop {
                let mut done = Vec::new();
                ports.progress(|t, r| done.push((t, r)));
                if let Some(&(t, r)) = done.first() {
                    assert_eq!((t, r), (i, Ok(())));
                    break;
                }
                let mut wakes = signal.0.lock().unwrap();
                while *wakes == seen {
                    wakes = signal.1.wait(wakes).unwrap();
                }
                seen = *wakes;
            }
        }
        player.join().unwrap();
        // Every granule has played, so a drain finishes within the call.
        assert_eq!(
            ports.output(h, None, || Ok::<_, ()>(99)),
            Ok(Ok(Step::Done))
        );
        let d = streams.lock().unwrap()[0].lock().unwrap().granules.clone();
        assert_eq!(d.len() as u64, TOTAL);
        assert!(d.iter().enumerate().all(|(i, g)| g[0] == i as u8));
    }
}

/// The host sink refuses 8 channels before touching a device.
#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn host_sink_refuses_unestablished_channel_order() {
    let mut ports = Ports::<u32>::new(Box::new(HostSink), 2, Arc::new(|| {})).unwrap();
    let f = Format::new(8, Sample::S16, 256, RATE).unwrap();
    assert_eq!(ports.open(f), Err(Errno::EOPNOTSUPP));
    assert_eq!(ports.open_ports(), 0);
}

/// The full port contract over the default Windows device: depth blocking,
/// device-driven completion and drain. Plays silence. Needs a device.
#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
#[ignore = "needs a host audio output device"]
fn host_sink_completes_from_the_device() {
    let signal = Arc::new((Mutex::new(0u64), Condvar::new()));
    let s = Arc::clone(&signal);
    let wake: Wake = Arc::new(move || {
        *s.0.lock().unwrap() += 1;
        s.1.notify_all();
    });
    let mut ports = Ports::<u32>::new(Box::new(HostSink), 2, wake).unwrap();
    let f = Format::new(2, Sample::F32, 256, RATE).unwrap();
    let h = ports.open(f).unwrap();
    let silence = vec![0u8; f.granule_bytes()];
    let mut blocked = 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let finish = |ports: &mut Ports<u32>, token: u32| loop {
        let mut done = Vec::new();
        ports.progress(|t, r| done.push((t, r)));
        if let Some(&first) = done.first() {
            assert_eq!(first, (token, Ok(())));
            return;
        }
        assert!(std::time::Instant::now() < deadline, "device stopped");
        let wakes = signal.0.lock().unwrap();
        let seen = *wakes;
        drop(
            signal
                .1
                .wait_timeout_while(wakes, std::time::Duration::from_millis(100), |w| *w == seen)
                .unwrap(),
        );
    };
    for i in 0..24 {
        match ports.output(h, Some(&silence), || Ok::<_, ()>(i)) {
            Ok(Ok(Step::Done)) => {}
            Ok(Ok(Step::Blocked)) => {
                blocked += 1;
                finish(&mut ports, i);
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(blocked > 0, "a 2-deep port must block on real playback");
    match ports.output(h, None, || Ok::<_, ()>(99)) {
        Ok(Ok(Step::Done)) => {}
        Ok(Ok(Step::Blocked)) => finish(&mut ports, 99),
        other => panic!("{other:?}"),
    }
    assert_eq!(ports.close(h), Ok(None));
}

/// A port keeps its copy buffer across blocks, so only its first block
/// allocates, and `has_pending` (an O(1) count) follows every way a blocked
/// caller leaves: progress, close and drain.
#[test]
fn copy_buffer_is_reused_and_blocked_count_is_exact() {
    let mut r = rig(1);
    let f = stereo(256);
    let (a, b) = (r.ports.open(f).unwrap(), r.ports.open(f).unwrap());
    assert_eq!(r.out(a, Some(&granule(f, 1)), 0), Ok(Step::Done));
    assert_eq!(r.out(a, Some(&granule(f, 2)), 1), Ok(Step::Blocked));
    let first = r.ports.ports[&a].copy.as_ptr();
    assert!(r.ports.has_pending());
    r.play(0, 1);
    assert_eq!(r.progress(), vec![(1, Ok(()))]);
    assert!(!r.ports.has_pending());
    // The answered port still holds its buffer's capacity for the next block.
    assert!(r.ports.ports[&a].copy.capacity() >= f.granule_bytes());
    assert_eq!(r.out(a, Some(&granule(f, 3)), 2), Ok(Step::Blocked));
    assert_eq!(r.ports.ports[&a].copy.as_ptr(), first);
    assert_eq!(r.ports.ports[&a].copy, granule(f, 3));
    assert_eq!(r.ports.close(a), Ok(Some(2)));
    assert!(!r.ports.has_pending());
    assert_eq!(r.out(b, Some(&granule(f, 4)), 3), Ok(Step::Done));
    assert_eq!(r.out(b, None, 4), Ok(Step::Blocked));
    assert_eq!(r.ports.drain(), vec![4]);
    assert!(!r.ports.has_pending());
    assert_eq!(r.out(b, None, 5), Ok(Step::Blocked));
    assert!(r.ports.has_pending());
    r.play(1, 1);
    assert_eq!(r.progress(), vec![(5, Ok(()))]);
    assert!(!r.ports.has_pending());
    let queued = r.device(0).lock().unwrap().granules.clone();
    assert_eq!(queued, vec![granule(f, 1), granule(f, 2)]);
}
