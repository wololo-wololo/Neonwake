//! Regressions for the remaining #144 display gaps (docs/DISPLAY_GAPS_PLAN.md):
//! a cancelled producer whose outcome the scheduler no longer keeps (G1), and
//! a buffer whose canonical bytes are mapped through several mappings (G2).
//! They use the display test fixture of the parent module.
use super::*;

#[test]
fn a_cancelled_producer_is_skipped_after_the_scheduler_forgets_its_outcome() {
    let mut f = fixture(2);
    let cancelled = f.fill(0, 0x3434_3434);
    f.flip(Some(0), FlipSource::After(cancelled), 1);
    f.core.driver_mut().read_error = Some(schedule::Error::NoHit);
    f.complete();
    // More walks miss before the display looks again than the scheduler keeps
    // outcomes for, so it can no longer say what happened to `cancelled`.
    for _ in 0..schedule::MAX_WALK_OUTCOMES {
        f.fill(1, 1);
        f.complete();
    }
    assert_eq!(f.core.status(cancelled), Err(schedule::Error::StaleToken));
    let status = f.pump();
    assert_eq!((status.completed, status.skipped), (1, 1));
    let events = f.display.take_events();
    assert_eq!(
        events[0].outcome,
        Outcome::Skipped(Error::ProducerCancelled(schedule::Error::NoHit))
    );
    assert!(lock(&f.display.inbox).waiting.is_empty());
    // The display keeps working.
    f.core.driver_mut().read_error = None;
    let token = f.fill(0, 0x5656_5656);
    f.flip(Some(0), FlipSource::After(token), 2);
    f.complete();
    f.pump();
    f.release(1);
    assert_eq!(f.display.screen().shown[0].2, pixels(0x5656_5656));
    assert_eq!(f.display.status().completed, 2);
}

#[test]
fn a_cancellation_the_display_must_stop_for_is_kept_after_it_is_forgotten() {
    let mut f = fixture(2);
    let failed = f.fill(0, 0x3434_3434);
    f.flip(Some(0), FlipSource::After(failed), 1);
    f.core.driver_mut().read_error = Some(schedule::Error::GuestStatus(1));
    f.complete();
    f.core.driver_mut().read_error = Some(schedule::Error::NoHit);
    for _ in 0..schedule::MAX_WALK_OUTCOMES {
        f.fill(1, 1);
        f.complete();
    }
    assert_eq!(f.core.status(failed), Err(schedule::Error::StaleToken));
    assert_eq!(
        f.display.pump(&f.core),
        Err(Error::Producer(schedule::Error::GuestStatus(1)))
    );
}

#[test]
fn without_the_cancellation_observer_a_forgotten_outcome_stays_terminal() {
    let mut f = fixture(2);
    assert!(f.core.set_cancellation_observer(None).is_some());
    let cancelled = f.fill(0, 0x3434_3434);
    f.flip(Some(0), FlipSource::After(cancelled), 1);
    f.core.driver_mut().read_error = Some(schedule::Error::NoHit);
    f.complete();
    // While the scheduler keeps the outcome, `status` still skips the flip.
    let second = f.fill(1, 0x4545_4545);
    f.flip(Some(1), FlipSource::After(second), 2);
    f.complete();
    assert_eq!(f.pump().skipped, 2);
    let third = f.fill(1, 0x4545_4545);
    f.flip(Some(1), FlipSource::After(third), 3);
    f.complete();
    for _ in 0..schedule::MAX_WALK_OUTCOMES {
        f.fill(1, 1);
        f.complete();
    }
    // Once it is forgotten, the display cannot tell a cancellation from an
    // unobserved publication.
    assert_eq!(
        f.display.pump(&f.core),
        Err(Error::Producer(schedule::Error::StaleToken))
    );
}

/// Replaces the buffers' one mapping with pieces of `piece` bytes each, of
/// the same backing at their own offsets, and returns them.
fn split(f: &mut Fixture, piece: u64, protection: Protection) -> Vec<Mapping> {
    let backing = f.version().0;
    f.memory.unmap(f.mapping).unwrap();
    let pieces: Vec<Mapping> = (0..2 * BUFFER / piece)
        .map(|i| {
            f.memory
                .map(
                    ByteRange::new(GuestVa(BASE + i * piece), piece).unwrap(),
                    backing,
                    i * piece,
                    protection,
                )
                .unwrap()
        })
        .collect();
    f.mapping = pieces[0];
    pieces
}

#[test]
fn a_buffer_split_across_mappings_of_its_own_bytes_is_still_captured() {
    let mut f = fixture(2);
    f.memory
        .write_exact(GuestVa(BASE), &pixels(0x0707_0707))
        .unwrap();
    // As a protection change of a page inside the buffer does: the buffer's
    // bytes are now reached through two mappings, at contiguous offsets.
    let pieces = split(&mut f, BUFFER / 2, Protection::ReadWrite);
    let version = f.version();
    f.flip(Some(0), FlipSource::Current, 1);
    // A producer that writes only the first piece: the frame is read under
    // leases of both pieces at its publication.
    f.mapping = pieces[0];
    let token = f.fill_bytes(BASE, BUFFER / 2, 0x0808_0808);
    f.flip(Some(0), FlipSource::After(token), 2);
    f.complete();
    f.pump();
    let status = f.release(2);
    assert_eq!((status.completed, status.skipped), (2, 0));
    let shown = &f.display.screen().shown;
    assert_eq!(shown[0].2, pixels(0x0707_0707));
    assert_eq!(shown[0].3, Some(version));
    let half = BUFFER as usize / 2;
    assert_eq!(&shown[1].2[..half], &pixels(0x0808_0808)[..half]);
    assert_eq!(&shown[1].2[half..], &pixels(0x0707_0707)[half..]);
    assert_eq!(shown[1].3, Some((version.0, version.1 + 1)));
}

#[test]
fn split_buffers_refuse_holes_other_bytes_and_too_many_pieces() {
    let request = |index| FlipRequest {
        index: Some(index),
        source: FlipSource::Current,
        argument: 0,
    };
    // A hole inside the buffer.
    let mut f = fixture(2);
    let pieces = split(&mut f, BUFFER / 2, Protection::ReadWrite);
    f.memory.unmap(pieces[1]).unwrap();
    assert_eq!(
        f.display.submit_flip(request(0), &f.core),
        Err(Error::Memory(nw_memory::Error::OutOfBounds))
    );
    // A piece of the same backing at another offset.
    let backing = f.version().0;
    let swapped = f
        .memory
        .map(
            ByteRange::new(GuestVa(BASE + BUFFER / 2), BUFFER / 2).unwrap(),
            backing,
            BUFFER + BUFFER / 2,
            Protection::ReadWrite,
        )
        .unwrap();
    assert_eq!(
        f.display.submit_flip(request(0), &f.core),
        Err(Error::Stale)
    );
    f.memory.unmap(swapped).unwrap();
    // A piece of another backing at the right offset.
    let other = f.memory.allocate(2 * BUFFER as usize).unwrap();
    f.memory
        .map(
            ByteRange::new(GuestVa(BASE + BUFFER / 2), BUFFER / 2).unwrap(),
            other,
            BUFFER / 2,
            Protection::ReadWrite,
        )
        .unwrap();
    assert_eq!(
        f.display.submit_flip(request(0), &f.core),
        Err(Error::Stale)
    );
    // A piece the CPU cannot read is refused, never read around.
    let mut f = fixture(2);
    let pieces = split(&mut f, BUFFER / 2, Protection::ReadWrite);
    f.memory.protect(pieces[1], Protection::None).unwrap();
    assert_eq!(
        f.display.submit_flip(request(0), &f.core),
        Err(Error::Memory(nw_memory::Error::Permission))
    );
    // Exactly `MAX_PIECES` mappings are read; one more is refused.
    for pieces in [MAX_PIECES as u64, MAX_PIECES as u64 + 1] {
        let mut f = fixture(2);
        let bytes = pieces * 4;
        let a = Attributes {
            width: pieces as u32,
            height: 1,
            pitch: pieces as u32,
            ..attributes()
        };
        let backing = f.memory.allocate(bytes as usize).unwrap();
        let start = 0x80000;
        let whole = f
            .memory
            .map(
                ByteRange::new(GuestVa(start), bytes).unwrap(),
                backing,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
        let expected: Vec<u8> = (0..bytes).map(|i| i as u8).collect();
        f.memory.write_exact(GuestVa(start), &expected).unwrap();
        f.display.register_buffers(4, &[GuestVa(start)], a).unwrap();
        f.memory.unmap(whole).unwrap();
        for i in 0..pieces {
            f.memory
                .map(
                    ByteRange::new(GuestVa(start + i * 4), 4).unwrap(),
                    backing,
                    i * 4,
                    Protection::ReadWrite,
                )
                .unwrap();
        }
        if pieces == MAX_PIECES as u64 {
            let split_start = start + 0x10_000;
            let split_backing = f.memory.allocate(bytes as usize).unwrap();
            for i in 0..pieces {
                f.memory
                    .map(
                        ByteRange::new(GuestVa(split_start + i * 4), 4).unwrap(),
                        split_backing,
                        i * 4,
                        Protection::ReadWrite,
                    )
                    .unwrap();
            }
            let group = f
                .display
                .register_buffers(5, &[GuestVa(split_start)], a)
                .unwrap();
            assert_eq!(f.display.change_attributes(group, a), Ok(()));
            f.flip(Some(4), FlipSource::Current, 1);
            f.pump();
            assert_eq!(f.display.screen().shown[0].2, expected);
        } else {
            let over_start = start + 0x20_000;
            let over_backing = f.memory.allocate(bytes as usize).unwrap();
            for i in 0..pieces {
                f.memory
                    .map(
                        ByteRange::new(GuestVa(over_start + i * 4), 4).unwrap(),
                        over_backing,
                        i * 4,
                        Protection::ReadWrite,
                    )
                    .unwrap();
            }
            assert_eq!(
                f.display.register_buffers(5, &[GuestVa(over_start)], a),
                Err(Error::Capacity)
            );
            assert_eq!(
                f.display.submit_flip(request(4), &f.core),
                Err(Error::Capacity)
            );
            assert_eq!(f.display.status().submitted, 0);
        }
    }
}
