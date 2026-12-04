//! Regressions for the #175 integration audit (docs/AUDIT_175_FIXES.md):
//! cancelled producers (S2) and canonical buffer identity across topology
//! edits (S4). They use the display test fixture of the parent module.
use super::*;

#[test]
fn a_producer_cancelled_without_publishing_skips_only_its_flip() {
    let mut f = fixture(2);
    let shown_first = f.fill(1, 0x1212_1212);
    f.flip(Some(1), FlipSource::After(shown_first), 1);
    f.complete();
    // The next submission's walk finds no leaf: its batch is cancelled
    // unpublished, and the scheduler stays usable.
    let cancelled = f.fill(0, 0x3434_3434);
    f.flip(Some(0), FlipSource::After(cancelled), 2);
    f.core.driver_mut().read_error = Some(schedule::Error::NoHit);
    f.complete();
    assert_eq!(f.core.status(cancelled), Err(schedule::Error::NoHit));
    f.pump();
    let status = f.release(1);
    assert_eq!((status.completed, status.skipped), (2, 1));
    let events = f.display.take_events();
    assert_eq!(events[0].outcome, Outcome::Presented);
    assert_eq!(
        events[1].outcome,
        Outcome::Skipped(Error::ProducerCancelled(schedule::Error::NoHit))
    );
    assert_eq!(f.display.screen().shown.len(), 1);
    // A flip queued after the outcome is refused without change, and the
    // display keeps working.
    assert_eq!(
        f.display.submit_flip(
            FlipRequest {
                index: Some(0),
                source: FlipSource::After(cancelled),
                argument: 3,
            },
            &f.core,
        ),
        Err(Error::ProducerCancelled(schedule::Error::NoHit))
    );
    f.core.driver_mut().read_error = None;
    let token = f.fill(0, 0x5656_5656);
    f.flip(Some(0), FlipSource::After(token), 4);
    f.complete();
    f.pump();
    f.release(1);
    assert_eq!(f.display.screen().shown[1].2, pixels(0x5656_5656));
    assert!(lock(&f.display.inbox).waiting.is_empty());
    // Other producer failures stay terminal.
    let token = f.fill(1, 1);
    f.flip(Some(1), FlipSource::After(token), 5);
    f.core.driver_mut().read_error = Some(schedule::Error::DeviceLost);
    f.core.driver_mut().done = f.core.stats().submitted;
    assert!(f.core.poll().is_err());
    assert_eq!(
        f.display.pump(&f.core),
        Err(Error::Producer(schedule::Error::DeviceLost))
    );
}

/// Queues a flip after a producer that the scheduler cancels with `error`.
/// Returns the refusal of a second flip queued after the cancellation, and
/// the display's skipped count once it sees the cancellation.
fn flips_after_cancelled_producer(error: schedule::Error) -> (Error, Result<u64, Error>) {
    let mut f = fixture(2);
    let token = f.fill(0, 0x3434_3434);
    f.flip(Some(0), FlipSource::After(token), 1);
    f.core.driver_mut().read_error = Some(error);
    f.complete();
    assert_eq!(f.core.status(token), Err(error));
    let late = FlipRequest {
        index: Some(1),
        source: FlipSource::After(token),
        argument: 2,
    };
    let refused = f.display.submit_flip(late, &f.core).unwrap_err();
    let pumped = f.display.pump(&f.core).map(|status| status.skipped);
    (refused, pumped)
}

#[test]
fn only_a_walk_result_skips_a_flip() {
    for walk in [
        schedule::Error::NoHit,
        schedule::Error::TraversalLimit,
        schedule::Error::TraversalDepth,
    ] {
        assert_eq!(
            flips_after_cancelled_producer(walk),
            (Error::ProducerCancelled(walk), Ok(1)),
            "{walk:?}"
        );
    }
    // The scheduler cancels these the same way, but the guest did not run
    // as required, so the display stops instead of skipping every frame.
    for failure in [
        schedule::Error::GuestStatus(1),
        schedule::Error::GuestGroups,
    ] {
        assert_eq!(
            flips_after_cancelled_producer(failure),
            (Error::Producer(failure), Err(Error::Producer(failure))),
            "{failure:?}"
        );
    }
}

#[test]
fn buffers_follow_their_canonical_bytes_across_unrelated_topology_edits() {
    let mut f = fixture(2);
    f.memory
        .write_exact(GuestVa(BASE), &pixels(0x0707_0707))
        .unwrap();
    let backing = f.version().0;
    // As a direct-memory edit of the second buffer's pages does: the area's
    // one mapping is replaced by pieces with the same backing and offsets,
    // and the first buffer's piece gets a new mapping handle.
    f.memory.unmap(f.mapping).unwrap();
    let piece = |at: u64, protection| {
        f.memory
            .map(
                ByteRange::new(GuestVa(BASE + at), BUFFER).unwrap(),
                backing,
                at,
                protection,
            )
            .unwrap()
    };
    let first = piece(0, Protection::ReadWrite);
    let second = piece(BUFFER, Protection::Read);
    f.mapping = first;
    // Current bytes, and bytes read at a producer's publication.
    f.flip(Some(0), FlipSource::Current, 1);
    let token = f.fill_bytes(BASE, BUFFER / 2, 0x0808_0808);
    f.flip(Some(0), FlipSource::After(token), 2);
    f.complete();
    f.pump();
    let status = f.release(2);
    assert_eq!((status.completed, status.skipped), (2, 0));
    let shown = &f.display.screen().shown;
    assert_eq!(shown[0].2, pixels(0x0707_0707));
    let half = BUFFER as usize / 2;
    assert_eq!(&shown[1].2[..half], &pixels(0x0808_0808)[..half]);
    assert_eq!(&shown[1].2[half..], &pixels(0x0707_0707)[half..]);

    // Other bytes at the buffer's address are refused, not shown.
    let request = |index| FlipRequest {
        index: Some(index),
        source: FlipSource::Current,
        argument: 0,
    };
    f.memory.unmap(second).unwrap();
    let moved = f
        .memory
        .map(
            ByteRange::new(GuestVa(BASE + BUFFER), BUFFER).unwrap(),
            backing,
            0,
            Protection::Read,
        )
        .unwrap();
    assert_eq!(
        f.display.submit_flip(request(1), &f.core),
        Err(Error::Stale)
    );
    f.memory.unmap(moved).unwrap();
    // Another backing at the same offset.
    let other_backing = f.memory.allocate(2 * BUFFER as usize).unwrap();
    let foreign = f
        .memory
        .map(
            ByteRange::new(GuestVa(BASE + BUFFER), BUFFER).unwrap(),
            other_backing,
            BUFFER,
            Protection::Read,
        )
        .unwrap();
    assert_eq!(
        f.display.submit_flip(request(1), &f.core),
        Err(Error::Stale)
    );
    f.memory.unmap(foreign).unwrap();
    assert_eq!(
        f.display.submit_flip(request(1), &f.core),
        Err(Error::Memory(nw_memory::Error::OutOfBounds))
    );
    assert_eq!(f.display.status().submitted, 2);
}
