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
