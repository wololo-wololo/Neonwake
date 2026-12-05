use std::collections::VecDeque;

use nw_memory::{Backend, Mapping, Protection};

use super::*;
use crate::schedule::tests::Fake;
use crate::schedule::{Binding, Core, Driver, Operation};

#[test]
fn owned_snapshots_are_bounded_retire_in_order_and_do_not_fill_spare_pool() {
    let mut f = fixture(1);
    for i in 0..MAX_PENDING {
        f.memory
            .try_lease(f.mapping)
            .unwrap()
            .write(GuestVa(BASE), &vec![i as u8; BUFFER as usize])
            .unwrap();
        let frame = Frame::capture_registered(
            &f.memory,
            f.mapping,
            ByteRange::new(GuestVa(BASE), BUFFER).unwrap(),
            attributes(),
        )
        .unwrap();
        assert_eq!(
            f.display.submit_captured(frame, i as i64).unwrap(),
            FlipId(i as u64 + 1)
        );
    }
    assert_eq!(f.display.can_submit_captured(), Err(Error::QueueFull));
    let accepted = f.display.status();
    assert_eq!(f.display.submit_captured(blank(), 9), Err(Error::QueueFull));
    assert_eq!(f.display.status(), accepted);
    f.memory
        .try_lease(f.mapping)
        .unwrap()
        .write(GuestVa(BASE), &vec![99; BUFFER as usize])
        .unwrap();
    assert_eq!(f.display.pump(&f.core).unwrap().presented, 0);
    for i in 0..MAX_PENDING {
        assert_eq!(f.display.screen.shown[i].2, vec![i as u8; BUFFER as usize]);
        f.display.screen.release = 1;
        assert_eq!(f.display.pump(&f.core).unwrap().presented, i as u64 + 1);
    }
    assert!(lock(&f.display.inbox).spare.is_empty());
    assert_eq!(f.display.status().pending, 0);
    f.display.submit_captured(blank(), 8).unwrap();
    f.display.screen.hidden = true;
    assert_eq!(f.display.pump(&f.core).unwrap().hidden, 1);
    f.display.finish(&f.core).unwrap();
    assert_eq!(f.display.submit_captured(blank(), 9), Err(Error::Shutdown));
}

#[test]
fn owned_snapshot_shape_and_retirement_failures_are_not_success() {
    let mut f = fixture(1);
    let mut invalid = blank();
    invalid.pixels.push(1);
    assert_eq!(
        f.display.submit_captured(invalid, 0),
        Err(Error::InvalidAttributes)
    );
    assert_eq!(f.display.status().submitted, 0);
    f.display.submit_captured(blank(), 0).unwrap();
    f.display.pump(&f.core).unwrap();
    f.display.screen.bogus = Some(FlipId(99));
    assert_eq!(f.display.pump(&f.core), Err(Error::InvalidRetirement));
    assert_eq!(f.display.status().presented, 0);
    assert_eq!(f.display.finish(&f.core), Err(Error::InvalidRetirement));
    assert!(f.display.screen.finished);
}

impl<D: Driver> Producers for Core<D> {
    fn status(&self, token: Token) -> Result<Status, schedule::Error> {
        Core::status(self, token)
    }
}

/// A shown frame's id, attributes, pixels and version.
type ShownFrame = (
    FlipId,
    Option<Attributes>,
    Vec<u8>,
    Option<(BackingId, u64)>,
);

/// Records shown frames. Presentations retire only when a test releases them.
#[derive(Default)]
struct FakeScreen {
    /// Presentations allowed in flight at once.
    slots: usize,
    queued: VecDeque<FlipId>,
    /// Presentations to retire at the next `retire`.
    release: usize,
    hidden: bool,
    shown: Vec<ShownFrame>,
    error: Option<crate::Error>,
    bogus: Option<FlipId>,
    /// `show` calls still to answer "not now".
    not_ready: usize,
    finished: bool,
}

impl Screen for FakeScreen {
    fn ready(&mut self) -> Result<bool, crate::Error> {
        Ok(self.queued.len() < self.slots)
    }
    fn show(&mut self, id: FlipId, frame: &Frame) -> Result<Option<Shown>, crate::Error> {
        if let Some(e) = self.error {
            return Err(e);
        }
        assert!(self.queued.len() < self.slots, "show without room");
        if self.not_ready > 0 {
            self.not_ready -= 1;
            return Ok(None);
        }
        self.shown
            .push((id, frame.attributes, frame.pixels.clone(), frame.version));
        if self.hidden {
            return Ok(Some(Shown::Hidden));
        }
        self.queued.push_back(id);
        Ok(Some(Shown::Presented))
    }
    fn retire(&mut self, done: &mut Vec<FlipId>) -> Result<(), crate::Error> {
        if let Some(id) = self.bogus.take() {
            done.push(id);
        }
        while self.release > 0
            && let Some(id) = self.queued.pop_front()
        {
            self.release -= 1;
            done.push(id);
        }
        Ok(())
    }
    fn finish(&mut self) -> Result<(), crate::Error> {
        assert!(self.queued.is_empty() || self.error.is_none());
        self.queued.clear();
        self.finished = true;
        Ok(())
    }
}

const BASE: u64 = 0x10000;
const BUFFER: u64 = 4 * 2 * 4;

fn attributes() -> Attributes {
    Attributes {
        format: PixelFormat::Bgra8Srgb,
        tiling: Tiling::Linear,
        width: 4,
        height: 2,
        pitch: 4,
    }
}

/// Two adjacent buffers in one backing, and a second backing for other work.
struct Fixture {
    memory: Memory,
    core: Core<Fake>,
    display: Display<FakeScreen>,
    mapping: Mapping,
    other: Mapping,
}

fn fixture(slots: usize) -> Fixture {
    let memory = Memory::with_backend(4096, Backend::Model);
    let id = memory.allocate(2 * BUFFER as usize).unwrap();
    let mapping = memory
        .map(
            ByteRange::new(GuestVa(BASE), 2 * BUFFER).unwrap(),
            id,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let other_id = memory.allocate(64).unwrap();
    let other = memory
        .map(
            ByteRange::new(GuestVa(0x40000), 64).unwrap(),
            other_id,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let mut core = Core::new(Fake::default(), memory.clone(), 8, 1 << 16).unwrap();
    let screen = FakeScreen {
        slots,
        ..FakeScreen::default()
    };
    let mut display = Display::new(memory.clone(), screen);
    core.set_observer(Some(display.observer()));
    core.set_cancellation_observer(Some(display.cancellation_observer()));
    let group = display
        .register_buffers(0, &[GuestVa(BASE), GuestVa(BASE + BUFFER)], attributes())
        .unwrap();
    assert_eq!(group, 0);
    Fixture {
        memory,
        core,
        display,
        mapping,
        other,
    }
}

impl Fixture {
    /// Submits a fill of slot `index` with `value`.
    fn fill(&mut self, index: u64, value: u32) -> Token {
        self.fill_bytes(BASE + index * BUFFER, BUFFER, value)
    }
    /// Submits a fill of `len` bytes at `address` of the buffers' mapping.
    fn fill_bytes(&mut self, address: u64, len: u64, value: u32) -> Token {
        let binding = Binding {
            mapping: self.mapping,
            range: ByteRange::new(GuestVa(address), len).unwrap(),
            write: true,
        };
        self.core
            .submit(&[binding], &[Operation::Fill { target: 0, value }])
            .unwrap()
    }
    /// Completes all submitted work; the installed observer captures frames.
    fn complete(&mut self) {
        self.core.driver_mut().done = self.core.stats().submitted;
        self.core.poll().unwrap();
    }
    /// Runs `before` inside the scheduler's observer, ahead of the display's.
    fn intercept(&mut self, mut before: impl FnMut() + Send + 'static) {
        let mut display = self.display.observer();
        self.core.set_observer(Some(Box::new(move |published| {
            before();
            display(published);
        })));
    }
    fn flip(&mut self, index: Option<usize>, source: FlipSource, argument: i64) -> FlipId {
        self.display
            .submit_flip(
                FlipRequest {
                    index,
                    source,
                    argument,
                },
                &self.core,
            )
            .unwrap()
    }
    fn pump(&mut self) -> FlipStatus {
        self.display.pump(&self.core).unwrap()
    }
    fn release(&mut self, count: usize) -> FlipStatus {
        self.display.screen_mut().release += count;
        self.pump()
    }
    fn version(&self) -> (BackingId, u64) {
        self.memory
            .try_lease_read(self.mapping)
            .unwrap()
            .backing_version()
            .unwrap()
    }
}

fn pixels(value: u32) -> Vec<u8> {
    value.to_le_bytes().repeat(BUFFER as usize / 4)
}

#[test]
fn attributes_refuse_tiled_and_invalid_layouts() {
    let ok = attributes();
    assert_eq!(ok.bytes(), Ok(32));
    let bad = [
        (
            Attributes {
                tiling: Tiling::Tiled,
                ..ok
            },
            Error::UnsupportedTiling,
        ),
        (Attributes { pitch: 3, ..ok }, Error::InvalidAttributes),
        (Attributes { width: 0, ..ok }, Error::InvalidAttributes),
        (Attributes { height: 0, ..ok }, Error::InvalidAttributes),
        (
            Attributes {
                width: MAX_EXTENT + 1,
                pitch: MAX_EXTENT + 1,
                ..ok
            },
            Error::InvalidAttributes,
        ),
        (
            Attributes {
                width: MAX_EXTENT,
                height: MAX_EXTENT,
                pitch: MAX_EXTENT,
                ..ok
            },
            Error::Capacity,
        ),
    ];
    for (attributes, error) in bad {
        assert_eq!(attributes.bytes(), Err(error), "{attributes:?}");
    }
}

#[test]
fn registration_checks_slots_groups_overlap_and_mappings() {
    let mut f = fixture(2);
    let d = &mut f.display;
    let a = attributes();
    assert_eq!(
        d.register_buffers(0, &[GuestVa(0x40000)], a),
        Err(Error::SlotOccupied)
    );
    assert_eq!(
        d.register_buffers(16, &[GuestVa(0x40000)], a),
        Err(Error::InvalidIndex)
    );
    assert_eq!(d.register_buffers(2, &[], a), Err(Error::InvalidIndex));
    assert_eq!(
        d.register_buffers(15, &[GuestVa(0x40000), GuestVa(0x40020)], a),
        Err(Error::InvalidIndex)
    );
    // Overlaps a registered buffer, and two new ones overlap each other.
    assert_eq!(
        d.register_buffers(2, &[GuestVa(BASE + 8)], a),
        Err(Error::Overlap)
    );
    assert_eq!(
        d.register_buffers(2, &[GuestVa(0x40000), GuestVa(0x40010)], a),
        Err(Error::Overlap)
    );
    // Unmapped, and crossing the end of the mapping.
    assert!(matches!(
        d.register_buffers(2, &[GuestVa(0x90000)], a),
        Err(Error::Memory(_))
    ));
    assert!(matches!(
        d.register_buffers(2, &[GuestVa(0x40000 + 48)], a),
        Err(Error::Memory(_))
    ));
    // Three more groups fit; a fifth does not.
    for (slot, offset) in [(2, 0), (3, 32)] {
        d.register_buffers(slot, &[GuestVa(0x40000 + offset)], a)
            .unwrap();
    }
    let memory = f.memory.clone();
    let id = memory.allocate(64).unwrap();
    memory
        .map(
            ByteRange::new(GuestVa(0x50000), 64).unwrap(),
            id,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    d.register_buffers(4, &[GuestVa(0x50000)], a).unwrap();
    assert_eq!(
        d.register_buffers(5, &[GuestVa(0x50020)], a),
        Err(Error::NoGroup)
    );
    d.unregister(3).unwrap();
    assert_eq!(d.unregister(3), Err(Error::UnknownGroup));
    d.register_buffers(5, &[GuestVa(0x50020)], a).unwrap();
}

#[test]
fn current_flip_shows_bytes_at_submission_and_retires_in_order() {
    let mut f = fixture(2);
    f.memory.write_exact(GuestVa(BASE), &pixels(7)).unwrap();
    let version = f.version();
    let id = f.flip(Some(0), FlipSource::Current, 41);
    // Writing after the flip was queued does not change the queued frame.
    f.memory.write_exact(GuestVa(BASE), &pixels(8)).unwrap();
    assert!(f.display.in_use(0));
    let status = f.pump();
    assert_eq!((status.completed, status.pending), (0, 1));
    assert_eq!(f.display.screen().shown[0].2, pixels(7));
    assert_eq!(f.display.screen().shown[0].3, Some(version));
    // Not complete until the presentation retires.
    assert_eq!(f.pump().completed, 0);
    let status = f.release(1);
    assert_eq!(
        (
            status.completed,
            status.presented,
            status.current,
            status.argument
        ),
        (1, 1, Some(0), 41)
    );
    let events = f.display.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(
        (events[0].id, events[0].outcome, events[0].version),
        (id, Outcome::Presented, Some(version))
    );
    // On screen, so still in use until a later flip replaces it.
    assert!(f.display.in_use(0));
    f.flip(Some(1), FlipSource::Current, 42);
    f.pump();
    assert!(f.display.in_use(0) && f.display.in_use(1));
    f.release(1);
    assert!(!f.display.in_use(0) && f.display.in_use(1));
    f.display.finish(&f.core).unwrap();
    assert!(f.display.screen().finished);
}

#[test]
fn gpu_ordered_flips_capture_the_exact_published_version() {
    let mut f = fixture(2);
    let base = f.version().1;
    let first = f.fill(0, 0x1111_1111);
    f.flip(Some(0), FlipSource::After(first), 1);
    // Waiting for its producer: nothing is shown yet.
    assert_eq!(f.pump().pending, 1);
    assert!(f.display.screen().shown.is_empty());
    f.complete();
    // A CPU write after the publication but before presentation, to the
    // same buffer, must not reach the queued frame.
    f.memory
        .write_exact(GuestVa(BASE), &pixels(0xdead))
        .unwrap();
    let second = f.fill(1, 0x2222_2222);
    f.flip(Some(1), FlipSource::After(second), 2);
    f.complete();
    f.pump();
    let shown = &f.display.screen().shown;
    assert_eq!(shown.len(), 2);
    let backing = shown[0].3.unwrap().0;
    assert_eq!(shown[0].2, pixels(0x1111_1111));
    assert_eq!(shown[0].3, Some((backing, base + 1)));
    // The CPU write made base + 2; the second fill published base + 3.
    assert_eq!(shown[1].2, pixels(0x2222_2222));
    assert_eq!(shown[1].3, Some((backing, base + 3)));
    let status = f.release(2);
    assert_eq!((status.completed, status.current), (2, Some(1)));
}

#[test]
fn changing_buffers_show_every_version_in_order() {
    let mut f = fixture(2);
    let mut expected = Vec::new();
    for frame in 0..12u32 {
        let index = (frame % 2) as usize;
        // The guest renders only into a buffer that is free.
        while f.display.in_use(index) {
            f.release(1);
        }
        let value = 0x0101_0101 * (frame + 1);
        let token = f.fill(index as u64, value);
        f.flip(Some(index), FlipSource::After(token), i64::from(frame));
        f.complete();
        f.pump();
        expected.push((index, value));
    }
    while f.pump().pending > 0 {
        f.release(1);
    }
    let shown = &f.display.screen().shown;
    assert_eq!(shown.len(), expected.len());
    let mut last = 0;
    for ((_, _, bytes, version), (_, value)) in shown.iter().zip(&expected) {
        assert_eq!(bytes, &pixels(*value));
        let version = version.unwrap().1;
        assert!(version > last, "versions must only grow");
        last = version;
    }
    let status = f.display.status();
    assert_eq!((status.completed, status.argument), (12, 11));
    let events = f.display.take_events();
    let order: Vec<_> = events.iter().map(|e| e.argument).collect();
    assert_eq!(order, (0..12).collect::<Vec<_>>());
}

#[test]
fn missed_publications_are_refused_and_other_producers_show_current_bytes() {
    // Already published when the flip was queued.
    let mut f = fixture(2);
    let token = f.fill(0, 1);
    f.complete();
    assert_eq!(
        f.display.submit_flip(
            FlipRequest {
                index: Some(0),
                source: FlipSource::After(token),
                argument: 0
            },
            &f.core
        ),
        Err(Error::MissedPublication)
    );
    assert_eq!(f.display.status().submitted, 0);

    // Published while the display's observer was not installed.
    let mut f = fixture(2);
    let token = f.fill(0, 1);
    f.flip(Some(0), FlipSource::After(token), 0);
    assert!(f.core.set_observer(None).is_some());
    f.complete();
    assert_eq!(f.display.pump(&f.core), Err(Error::MissedPublication));
    assert_eq!(f.display.status().completed, 0);

    // CPU readmission publishes too, and is observed.
    let mut f = fixture(2);
    let token = f.fill(0, 0x77);
    f.flip(Some(0), FlipSource::After(token), 0);
    f.core.driver_mut().done = 1;
    let memory = f.memory.clone();
    assert!(f.core.cpu_readmission(&memory, &[token]).unwrap());
    f.pump();
    assert_eq!(f.display.screen().shown[0].2, pixels(0x77));

    // The producer wrote another backing: the buffer's bytes when it
    // published, which include everything submitted before it.
    let mut f = fixture(2);
    let before = f.fill(0, 5);
    let binding = Binding {
        mapping: f.other,
        range: ByteRange::new(GuestVa(0x40000), 16).unwrap(),
        write: true,
    };
    let fill = [Operation::Fill {
        target: 0,
        value: 3,
    }];
    f.core.driver_mut().done = 1;
    f.core.poll().unwrap();
    let token = f.core.submit(&[binding], &fill).unwrap();
    f.flip(Some(0), FlipSource::After(token), 0);
    assert_eq!(f.core.status(before), Ok(Status::CpuVisible));
    f.complete();
    f.pump();
    let version = f.version();
    assert_eq!(f.display.screen().shown[0].2, pixels(5));
    assert_eq!(f.display.screen().shown[0].3, Some(version));

    // The producer failed.
    let mut f = fixture(2);
    let token = f.fill(0, 1);
    f.flip(Some(0), FlipSource::After(token), 0);
    f.core.driver_mut().query_error = true;
    assert!(f.core.poll().is_err());
    assert!(matches!(f.display.pump(&f.core), Err(Error::Producer(_))));
    assert_eq!(f.display.status().completed, 0);
}

#[test]
fn cpu_writes_after_a_publication_never_reach_its_frame() {
    let mut f = fixture(2);
    let base = f.version().1;
    let memory = f.memory.clone();
    // A CPU writer woken by the publication runs before the observer, and
    // writes both the buffer and other bytes of its backing.
    f.intercept(move || {
        memory.write_exact(GuestVa(BASE), &pixels(0xdead)).unwrap();
        memory
            .write_exact(GuestVa(BASE + BUFFER), &pixels(0xbeef))
            .unwrap();
    });
    let token = f.fill(0, 0x1111_1111);
    f.flip(Some(0), FlipSource::After(token), 1);
    f.complete();
    f.pump();
    let (backing, now) = f.version();
    assert_eq!(now, base + 3, "two CPU writes followed the publication");
    // The second buffer starts at another canonical offset.
    let token = f.fill(1, 0x2222_2222);
    f.flip(Some(1), FlipSource::After(token), 2);
    f.complete();
    f.pump();
    let shown = &f.display.screen().shown;
    assert_eq!(shown[0].2, pixels(0x1111_1111));
    assert_eq!(shown[0].3, Some((backing, base + 1)));
    assert_eq!(shown[1].2, pixels(0x2222_2222));
    assert_eq!(shown[1].3, Some((backing, base + 4)));
}

/// Submits one fill per write binding, in order, as one submission.
fn fill_bindings(f: &mut Fixture, ranges: &[(u64, u64, u32)]) -> Token {
    let bindings: Vec<_> = ranges
        .iter()
        .map(|&(address, len, _)| Binding {
            mapping: f.mapping,
            range: ByteRange::new(GuestVa(address), len).unwrap(),
            write: true,
        })
        .collect();
    let fills: Vec<_> = (0..ranges.len())
        .map(|target| Operation::Fill {
            target,
            value: ranges[target].2,
        })
        .collect();
    f.core.submit(&bindings, &fills).unwrap()
}

#[test]
fn buffers_written_through_overlapping_bindings_are_captured_from_the_publication() {
    let mut f = fixture(2);
    let base = f.version().1;
    let memory = f.memory.clone();
    let published = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = published.clone();
    // At the publication, record the canonical bytes it produced, then let a
    // CPU writer overwrite the whole buffer before the display's observer.
    f.intercept(move || {
        let mut bytes = vec![0; 2 * BUFFER as usize];
        memory.read_exact(GuestVa(BASE), &mut bytes).unwrap();
        *seen.lock().unwrap() = bytes;
        memory.write_exact(GuestVa(BASE), &pixels(0xdead)).unwrap();
        memory
            .write_exact(GuestVa(BASE + BUFFER), &pixels(0xdead))
            .unwrap();
    });
    // Buffer 0 is written through a binding and a smaller one inside it, and
    // buffer 1 through a binding adjacent to both: three bindings, one run.
    let token = fill_bindings(
        &mut f,
        &[
            (BASE, BUFFER / 2, 0x3333_3333),
            (BASE, BUFFER, 0x4444_4444),
            (BASE + BUFFER, BUFFER, 0x5555_5555),
        ],
    );
    f.flip(Some(0), FlipSource::After(token), 1);
    f.complete();
    f.pump();
    let (backing, now) = f.version();
    assert_eq!(now, base + 3, "two CPU writes followed the publication");
    let published = published.lock().unwrap().clone();
    assert_ne!(&published[..BUFFER as usize], &pixels(0xdead)[..]);
    let shown = &f.display.screen().shown;
    assert_eq!(shown[0].2, &published[..BUFFER as usize]);
    assert_eq!(shown[0].3, Some((backing, base + 1)));

    // A CPU writer that only holds the backing does not skip such a flip.
    let mut f = fixture(2);
    let memory = f.memory.clone();
    let mapping = f.mapping;
    let held = std::sync::Arc::new(std::sync::Mutex::new(None));
    let hold = held.clone();
    f.intercept(move || {
        *hold.lock().unwrap() = Some(memory.try_lease(mapping).unwrap());
    });
    let token = fill_bindings(
        &mut f,
        &[(BASE, BUFFER / 2, 0x3333_3333), (BASE, BUFFER, 0x4444_4444)],
    );
    f.flip(Some(0), FlipSource::After(token), 1);
    f.complete();
    held.lock().unwrap().take();
    f.pump();
    let status = f.release(1);
    assert_eq!((status.completed, status.skipped), (1, 0), "{status:?}");
    assert_eq!(f.display.screen().shown.len(), 1);
}

#[test]
fn partly_written_buffers_read_canonical_bytes_at_the_publication() {
    let mut f = fixture(2);
    f.memory
        .write_exact(GuestVa(BASE), &pixels(0x0909_0909))
        .unwrap();
    let base = f.version().1;
    // The producer writes only the first half of the buffer.
    let token = f.fill_bytes(BASE, BUFFER / 2, 0x4444_4444);
    f.flip(Some(0), FlipSource::After(token), 1);
    f.complete();
    f.pump();
    let shown = &f.display.screen().shown;
    let half = BUFFER as usize / 2;
    assert_eq!(&shown[0].2[..half], &pixels(0x4444_4444)[..half]);
    assert_eq!(&shown[0].2[half..], &pixels(0x0909_0909)[half..]);
    assert_eq!(shown[0].3.unwrap().1, base + 1);

    // If a CPU writer holds the backing at the publication, that one flip is
    // skipped: nothing is shown for it, and later flips continue.
    let memory = f.memory.clone();
    let mapping = f.mapping;
    let held = std::sync::Arc::new(std::sync::Mutex::new(None));
    let hold = held.clone();
    f.intercept(move || {
        *hold.lock().unwrap() = Some(memory.try_lease(mapping).unwrap());
    });
    let token = f.fill_bytes(BASE + BUFFER, BUFFER / 2, 0x5555_5555);
    f.flip(Some(1), FlipSource::After(token), 2);
    f.complete();
    held.lock().unwrap().take();
    let status = f.release(1);
    assert_eq!((status.completed, status.skipped), (2, 1));
    assert_eq!(status.current, Some(1));
    let events = f.display.take_events();
    assert_eq!(
        events[1].outcome,
        Outcome::Skipped(Error::Memory(nw_memory::Error::Busy))
    );
    assert_eq!(f.display.screen().shown.len(), 1);
    // A buffer that a write covers is captured even while the CPU holds it.
    let token = f.fill(0, 0x6666_6666);
    f.flip(Some(0), FlipSource::After(token), 3);
    f.complete();
    held.lock().unwrap().take();
    f.pump();
    assert_eq!(f.display.screen().shown[1].2, pixels(0x6666_6666));
}

#[test]
fn a_screen_that_is_not_ready_gets_the_same_frame_again() {
    let mut f = fixture(2);
    f.display.screen_mut().not_ready = 2;
    f.flip(Some(0), FlipSource::Current, 1);
    f.flip(Some(1), FlipSource::Current, 2);
    assert_eq!(f.pump().pending, 2);
    assert_eq!(f.pump().pending, 2);
    assert!(f.display.screen().shown.is_empty());
    f.pump();
    let shown: Vec<_> = f.display.screen().shown.iter().map(|s| s.0).collect();
    assert_eq!(shown, vec![FlipId(1), FlipId(2)]);
    let status = f.release(2);
    assert_eq!((status.completed, status.presented), (2, 2));
}

#[test]
fn full_queue_and_bad_index_are_refused_without_change() {
    let mut f = fixture(1);
    for argument in 0..MAX_PENDING as i64 {
        f.flip(Some(0), FlipSource::Current, argument);
    }
    let request = FlipRequest {
        index: Some(1),
        source: FlipSource::Current,
        argument: 9,
    };
    assert_eq!(
        f.display.submit_flip(request, &f.core),
        Err(Error::QueueFull)
    );
    let before = f.display.status();
    assert_eq!(before.pending, MAX_PENDING);
    // Only one screen slot: shown one at a time, completed in order.
    for done in 1..=MAX_PENDING as u64 {
        let status = f.release(1);
        assert_eq!(status.completed, done.min(status.completed));
    }
    while f.pump().pending > 0 {
        f.release(1);
    }
    assert_eq!(f.display.status().completed, MAX_PENDING as u64);
    for index in [Some(2), Some(MAX_BUFFERS), Some(usize::MAX)] {
        assert_eq!(
            f.display.submit_flip(
                FlipRequest {
                    index,
                    source: FlipSource::Current,
                    argument: 0
                },
                &f.core
            ),
            Err(Error::InvalidIndex)
        );
    }
}

#[test]
fn hidden_and_blank_flips_complete_only_after_earlier_presentations() {
    let mut f = fixture(2);
    f.flip(Some(0), FlipSource::Current, 1);
    f.pump();
    f.display.screen_mut().hidden = true;
    f.flip(Some(1), FlipSource::Current, 2);
    f.flip(None, FlipSource::Current, 3);
    let status = f.pump();
    // The hidden flips are done but wait for the first presentation.
    assert_eq!((status.completed, status.pending), (0, 3));
    let status = f.release(1);
    assert_eq!(
        (status.completed, status.presented, status.hidden),
        (3, 1, 2)
    );
    // A blank flip leaves no buffer on screen.
    assert_eq!((status.current, status.argument), (None, 3));
    assert!(!f.display.in_use(0) && !f.display.in_use(1));
    // A blank frame carries no pixels.
    let blank = &f.display.screen().shown[2];
    assert!(blank.1.is_none() && blank.2.is_empty() && blank.3.is_none());
}

#[test]
fn screen_failures_stop_without_completion() {
    let mut f = fixture(2);
    f.display.screen_mut().error = Some(crate::Error::Vulkan(ash::vk::Result::ERROR_DEVICE_LOST));
    f.flip(Some(0), FlipSource::Current, 1);
    let lost = Error::Screen(crate::Error::Vulkan(ash::vk::Result::ERROR_DEVICE_LOST));
    assert_eq!(f.display.pump(&f.core), Err(lost));
    assert_eq!(f.display.pump(&f.core), Err(lost));
    assert_eq!(f.display.status().completed, 0);
    assert_eq!(
        f.display.submit_flip(
            FlipRequest {
                index: Some(1),
                source: FlipSource::Current,
                argument: 0
            },
            &f.core
        ),
        Err(lost)
    );
    // The screen is still asked to finish; one whose state is unknown
    // refuses by itself and keeps its resources.
    assert_eq!(f.display.finish(&f.core), Err(lost));
    assert!(f.display.screen().finished);

    let mut f = fixture(2);
    f.flip(Some(0), FlipSource::Current, 1);
    f.pump();
    f.display.screen_mut().bogus = Some(FlipId(99));
    assert_eq!(f.display.pump(&f.core), Err(Error::InvalidRetirement));
    assert_eq!(f.display.status().completed, 0);
}

#[test]
fn attribute_changes_apply_to_later_flips_and_busy_groups_stay() {
    let mut f = fixture(2);
    f.flip(Some(0), FlipSource::Current, 1);
    let narrow = Attributes {
        width: 2,
        ..attributes()
    };
    f.display.change_attributes(0, narrow).unwrap();
    f.flip(Some(1), FlipSource::Current, 2);
    assert_eq!(f.display.unregister(0), Err(Error::Busy));
    while f.pump().pending > 0 {
        f.release(1);
    }
    let shown = &f.display.screen().shown;
    assert_eq!(shown[0].1, Some(attributes()));
    assert_eq!(shown[1].1, Some(narrow));
    // Growing past the mapping is refused and changes nothing.
    let tall = Attributes {
        height: 3,
        ..attributes()
    };
    assert!(matches!(
        f.display.change_attributes(0, tall),
        Err(Error::Memory(_)) | Err(Error::Overlap)
    ));
    // Slot 1 is still on screen.
    assert_eq!(f.display.unregister(0), Err(Error::Busy));
    let status = f.display.status();
    assert_eq!(status.current, Some(1));
    f.flip(None, FlipSource::Current, 3);
    while f.pump().pending > 0 {
        f.release(1);
    }
    f.display.unregister(0).unwrap();
}

#[test]
fn completion_events_are_bounded_and_drops_counted() {
    let mut f = fixture(4);
    f.display.screen_mut().hidden = true;
    let total = MAX_EVENTS + 3;
    for argument in 0..total as i64 {
        f.flip(None, FlipSource::Current, argument);
        f.pump();
    }
    let status = f.display.status();
    assert_eq!(status.completed, total as u64);
    assert_eq!(status.dropped_events, 3);
    let events = f.display.take_events();
    assert_eq!(events.len(), MAX_EVENTS);
    assert_eq!(events[0].argument, 3);
    assert!(f.display.take_events().is_empty());
}

#[test]
fn overlap_is_checked_on_canonical_bytes_and_within_a_group() {
    let mut f = fixture(2);
    let memory = f.memory.clone();
    let id = memory.allocate(256).unwrap();
    for va in [0x60000, 0x70000] {
        memory
            .map(
                ByteRange::new(GuestVa(va), 256).unwrap(),
                id,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
    }
    let a = attributes();
    let d = &mut f.display;
    let group = d
        .register_buffers(2, &[GuestVa(0x60000), GuestVa(0x60020)], a)
        .unwrap();
    // Another address of the same canonical bytes.
    assert_eq!(
        d.register_buffers(4, &[GuestVa(0x70010)], a),
        Err(Error::Overlap)
    );
    d.register_buffers(4, &[GuestVa(0x70040)], a).unwrap();
    // A wider pitch would make the group's own buffers overlap.
    let wide = Attributes { pitch: 8, ..a };
    assert_eq!(d.change_attributes(group, wide), Err(Error::Overlap));
    // A publication that owns the backing refuses registration unchanged.
    let binding = Binding {
        mapping: memory
            .resolve(ByteRange::new(GuestVa(0x60080), 16).unwrap())
            .unwrap(),
        range: ByteRange::new(GuestVa(0x60080), 16).unwrap(),
        write: true,
    };
    let token = f
        .core
        .submit(
            &[binding],
            &[Operation::Fill {
                target: 0,
                value: 1,
            }],
        )
        .unwrap();
    assert_eq!(
        f.display.register_buffers(5, &[GuestVa(0x600a0)], a),
        Err(Error::Memory(nw_memory::Error::Busy))
    );
    f.complete();
    assert_eq!(f.core.status(token), Ok(Status::CpuVisible));
    f.display
        .register_buffers(5, &[GuestVa(0x600a0)], a)
        .unwrap();
}

// Regressions for the #175 integration audit (docs/AUDIT_175_FIXES.md).
#[path = "audit_tests.rs"]
mod audit;

// Regressions for the remaining #144 gaps (docs/DISPLAY_GAPS_PLAN.md).
#[path = "gap_tests.rs"]
mod gaps;
