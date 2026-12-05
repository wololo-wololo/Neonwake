//! Counting-semantic tests over the canonical wait table, using authored tokens.
use super::*;

fn finish(w: &mut Waits<u32>) -> Vec<(u32, Outcome)> {
    let mut out = Vec::new();
    w.complete_with(
        |_| false,
        |token, done| {
            out.push((token, done.outcome));
            Ok::<(), (u32, ())>(())
        },
    )
    .unwrap();
    out
}

#[test]
fn semaphore_grants_are_fifo_and_delete_preserves_already_resolved_success() {
    let mut w = Waits::new(Limits::DEFAULT);
    let sem = w.semaphore(0, 3).unwrap();
    for i in 0..3 {
        let t = w.thread().unwrap();
        assert_eq!(
            w.wait(t, Wait::Semaphore(sem), None, Duration::ZERO, 0, || Ok(i)),
            Ok(None)
        );
    }
    assert_eq!(w.semaphore_signal(sem, 4), Err(WaitError::Count));
    assert!(finish(&mut w).is_empty());
    assert_eq!(w.semaphore_signal(sem, 1), Ok(1));
    assert_eq!(w.close(sem), Ok(2));
    assert_eq!(
        finish(&mut w),
        [
            (0, Outcome::Acquired),
            (1, Outcome::Deleted),
            (2, Outcome::Deleted)
        ]
    );
    assert_eq!(w.semaphore_signal(sem, 1), Err(WaitError::InvalidHandle));
    let next = w.semaphore(1, 1).unwrap();
    assert_ne!(sem, next);
    assert_eq!(w.signal(next), Err(WaitError::WrongKind));
}

#[test]
fn semaphore_large_signals_do_only_waiter_bounded_work() {
    for count in [1, 8, 32] {
        let mut w = Waits::new(Limits::DEFAULT);
        let sem = w.semaphore(0, i32::MAX as u32).unwrap();
        for i in 0..count {
            let t = w.thread().unwrap();
            assert_eq!(
                w.wait(t, Wait::Semaphore(sem), None, Duration::ZERO, 0, || Ok(i)),
                Ok(None)
            );
        }
        assert_eq!(w.semaphore_signal(sem, i32::MAX as u32), Ok(count as usize));
        assert_eq!(
            finish(&mut w),
            (0..count)
                .map(|i| (i, Outcome::Acquired))
                .collect::<Vec<_>>()
        );
        assert_eq!(w.semaphore_signal(sem, count + 1), Err(WaitError::Count));
        assert_eq!(w.semaphore_signal(sem, count), Ok(0));
        assert!(
            matches!(w.objects.get(&sem), Some(Object::Semaphore { count, .. }) if *count == i32::MAX as u32)
        );
    }
}

#[test]
fn semaphore_caps_failed_parking_and_shutdown_leave_no_queued_tokens() {
    let mut w = Waits::new(Limits {
        objects: 4,
        waiters: 1,
    });
    assert_eq!(w.semaphore(0, 0), Err(WaitError::Count));
    assert_eq!(w.semaphore(2, 1), Err(WaitError::Count));
    assert_eq!(w.semaphore(0, u32::MAX), Err(WaitError::Count));
    let sem = w.semaphore(0, 1).unwrap();
    let a = w.thread().unwrap();
    let b = w.thread().unwrap();
    let event = w.event(Reset::Auto, false).unwrap();
    assert_eq!(w.semaphore(0, 1), Err(WaitError::Limit));
    assert_eq!(w.semaphore_signal(event, 1), Err(WaitError::WrongKind));
    assert_eq!(
        w.wait(a, Wait::Semaphore(sem), None, Duration::ZERO, 0, || Err(
            Error::Closed
        )),
        Err(WaitError::Block(Error::Closed))
    );
    assert_eq!(w.waiting(), 0);
    assert_eq!(
        w.wait(a, Wait::Semaphore(sem), None, Duration::ZERO, 0, || Ok(7)),
        Ok(None)
    );
    assert_eq!(
        w.wait(b, Wait::Semaphore(sem), None, Duration::ZERO, 0, || panic!(
            "cap must precede parking"
        )),
        Err(WaitError::Limit)
    );
    assert_eq!(w.drain(), [7]);
    assert_eq!(w.waiting(), 0);
    assert_eq!(w.semaphore_signal(sem, 1), Ok(0));
    assert_eq!(
        w.wait(b, Wait::Semaphore(sem), None, Duration::ZERO, 0, || panic!(
            "ready"
        )),
        Ok(Some(Outcome::Acquired))
    );
}
