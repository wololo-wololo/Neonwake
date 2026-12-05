//! Pure wait-table tests with plain tokens. The coordinator tests with real
//! threads are in tests/waits.rs.
use super::*;
use nw_kernel::Kernel;

type Table = Waits<u32>;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
fn table() -> Table {
    Waits::new(Limits::DEFAULT)
}
/// Starts a wait whose `block` hands over `token`.
fn wait(
    w: &mut Table,
    caller: Handle,
    on: Wait,
    deadline: Option<Duration>,
    token: u32,
) -> Result<Option<Outcome>, WaitError> {
    w.wait(caller, on, deadline, ms(10), u64::from(token), || Ok(token))
}
/// A wait that must answer without parking: `block` is never called.
fn now_or_never(
    w: &mut Table,
    caller: Handle,
    on: Wait,
    deadline: Option<Duration>,
) -> Result<Option<Outcome>, WaitError> {
    w.wait(caller, on, deadline, ms(10), 0, || panic!("blocked"))
}
/// Completes everything resolved, in order.
fn done(w: &mut Table) -> Vec<(u32, Outcome)> {
    let mut out = Vec::new();
    let completed = w
        .complete_with(
            |_| false,
            |token, c| {
                assert_eq!(c.cookie, u64::from(token));
                out.push((token, c.outcome));
                Ok::<(), (u32, ())>(())
            },
        )
        .unwrap();
    assert_eq!(completed, out.len());
    out
}
fn threads(w: &mut Table, n: usize) -> Vec<Handle> {
    (0..n).map(|_| w.thread().unwrap()).collect()
}

#[test]
fn auto_events_wake_one_in_fifo_order_and_coalesce_manual_events_wake_all() {
    let mut w = table();
    let t = threads(&mut w, 3);
    let auto = w.event(Reset::Auto, false).unwrap();
    for (i, &thread) in t.iter().enumerate() {
        assert_eq!(
            wait(&mut w, thread, Wait::Event(auto), None, i as u32),
            Ok(None)
        );
    }
    assert_eq!(w.signal(auto), Ok(1));
    assert_eq!(done(&mut w), [(0, Outcome::Signaled)]);
    // Two signals for one waiter: one wakes it, the second is stored once.
    assert_eq!(w.signal(auto), Ok(1));
    assert_eq!(w.signal(auto), Ok(1));
    assert_eq!(w.signal(auto), Ok(0));
    assert_eq!(w.signal(auto), Ok(0));
    assert_eq!(
        done(&mut w),
        [(1, Outcome::Signaled), (2, Outcome::Signaled)]
    );
    assert_eq!(
        now_or_never(&mut w, t[0], Wait::Event(auto), None),
        Ok(Some(Outcome::Signaled))
    );
    assert_eq!(wait(&mut w, t[0], Wait::Event(auto), None, 9), Ok(None));
    assert_eq!(w.close(auto), Ok(1));
    assert_eq!(done(&mut w), [(9, Outcome::Deleted)]);

    let manual = w.event(Reset::Manual, false).unwrap();
    for (i, &thread) in t.iter().enumerate() {
        assert_eq!(
            wait(&mut w, thread, Wait::Event(manual), None, i as u32),
            Ok(None)
        );
    }
    assert_eq!(w.signal(manual), Ok(3));
    assert_eq!(
        done(&mut w),
        [
            (0, Outcome::Signaled),
            (1, Outcome::Signaled),
            (2, Outcome::Signaled)
        ]
    );
    for &thread in &t {
        assert_eq!(
            now_or_never(&mut w, thread, Wait::Event(manual), None),
            Ok(Some(Outcome::Signaled))
        );
    }
    w.reset(manual).unwrap();
    assert_eq!(wait(&mut w, t[0], Wait::Event(manual), None, 5), Ok(None));
    assert_eq!(w.signal(manual), Ok(1));
    assert_eq!(done(&mut w), [(5, Outcome::Signaled)]);
}

#[test]
fn readiness_wins_over_an_expired_deadline_and_expiry_is_inclusive() {
    let mut w = table();
    let [a, b] = threads(&mut w, 2)[..] else {
        unreachable!()
    };
    let event = w.event(Reset::Auto, true).unwrap();
    // Signalled with an expired deadline: readiness wins and consumes it.
    assert_eq!(
        now_or_never(&mut w, a, Wait::Event(event), Some(ms(0))),
        Ok(Some(Outcome::Signaled))
    );
    // Zero timeout (deadline == now) and a passed deadline answer at once.
    assert_eq!(
        now_or_never(&mut w, a, Wait::Event(event), Some(ms(10))),
        Ok(Some(Outcome::Timeout))
    );
    assert_eq!(
        now_or_never(&mut w, a, Wait::Event(event), Some(ms(3))),
        Ok(Some(Outcome::Timeout))
    );
    assert_eq!(
        now_or_never(&mut w, a, Wait::Sleep, Some(ms(10))),
        Ok(Some(Outcome::Slept))
    );
    // One past now parks; expiry is at or after the deadline, never before.
    assert_eq!(
        wait(&mut w, a, Wait::Event(event), Some(ms(11)), 1),
        Ok(None)
    );
    assert_eq!(wait(&mut w, b, Wait::Sleep, Some(ms(12)), 2), Ok(None));
    assert_eq!(w.next_deadline(), Some(ms(11)));
    assert_eq!(w.expire(ms(10)), 0);
    assert_eq!(w.expire(ms(11)), 1);
    assert_eq!(w.next_deadline(), Some(ms(12)));
    assert_eq!(w.expire(ms(12)), 1);
    assert_eq!(w.next_deadline(), None);
    assert_eq!(done(&mut w), [(1, Outcome::Timeout), (2, Outcome::Slept)]);
    // A timed-out waiter is gone from the queue: the signal is stored.
    assert_eq!(w.signal(event), Ok(0));
    assert_eq!(
        now_or_never(&mut w, a, Wait::Event(event), None),
        Ok(Some(Outcome::Signaled))
    );
}

#[test]
fn caps_are_checked_before_anything_blocks() {
    let mut w: Table = Waits::new(Limits {
        objects: 5,
        waiters: 2,
    });
    let t = threads(&mut w, 3);
    let e = w.event(Reset::Auto, false).unwrap();
    let f = w.event(Reset::Auto, false).unwrap();
    assert_eq!(w.mutex(), Err(WaitError::Limit));
    assert_eq!(wait(&mut w, t[0], Wait::Event(e), None, 0), Ok(None));
    assert_eq!(wait(&mut w, t[1], Wait::Event(e), None, 1), Ok(None));
    for on in [Wait::Event(f), Wait::Sleep] {
        assert_eq!(
            now_or_never(&mut w, t[2], on, Some(ms(99))),
            Err(WaitError::Limit)
        );
    }
    assert_eq!((w.waiting(), w.next_deadline()), (2, None));
    // Freed capacity is reusable.
    assert_eq!(w.signal(e), Ok(1));
    assert_eq!(done(&mut w), [(0, Outcome::Signaled)]);
    assert_eq!(wait(&mut w, t[2], Wait::Event(f), None, 2), Ok(None));
}

#[test]
fn mutex_hands_off_to_exactly_one_owner_in_fifo_order() {
    let mut w = table();
    let [a, b, c] = threads(&mut w, 3)[..] else {
        unreachable!()
    };
    let m = w.mutex().unwrap();
    assert_eq!(w.unlock(m, a), Err(WaitError::NotOwner));
    assert_eq!(
        now_or_never(&mut w, a, Wait::Lock(m), None),
        Ok(Some(Outcome::Acquired))
    );
    assert_eq!(
        now_or_never(&mut w, a, Wait::Lock(m), Some(ms(0))),
        Err(WaitError::Deadlock)
    );
    assert_eq!(wait(&mut w, b, Wait::Lock(m), None, 1), Ok(None));
    assert_eq!(wait(&mut w, c, Wait::Lock(m), None, 2), Ok(None));
    assert_eq!(w.unlock(m, c), Err(WaitError::NotOwner));
    assert_eq!(w.close(m), Err(WaitError::Busy));
    // Handed to b before b is even completed: a cannot take it back.
    assert_eq!(w.unlock(m, a), Ok(true));
    assert_eq!(w.unlock(m, a), Err(WaitError::NotOwner));
    assert_eq!(
        now_or_never(&mut w, a, Wait::Lock(m), Some(ms(0))),
        Ok(Some(Outcome::Timeout))
    );
    assert_eq!(done(&mut w), [(1, Outcome::Acquired)]);
    assert_eq!(w.unlock(m, b), Ok(true));
    assert_eq!(done(&mut w), [(2, Outcome::Acquired)]);
    assert_eq!(w.unlock(m, c), Ok(false));
    assert_eq!(w.unlock(m, c), Err(WaitError::NotOwner));
    // A timed-out contender never becomes owner.
    assert_eq!(
        now_or_never(&mut w, a, Wait::Lock(m), None),
        Ok(Some(Outcome::Acquired))
    );
    assert_eq!(wait(&mut w, b, Wait::Lock(m), Some(ms(20)), 3), Ok(None));
    assert_eq!(w.expire(ms(20)), 1);
    assert_eq!(w.unlock(m, a), Ok(false));
    assert_eq!(done(&mut w), [(3, Outcome::Timeout)]);
    assert_eq!(w.close(m), Ok(0));
    assert_eq!(w.unlock(m, a), Err(WaitError::InvalidHandle));
}

#[test]
fn exit_abandons_owned_mutexes_and_hands_the_value_to_the_joiner() {
    let mut w = table();
    let [a, b, c, d] = threads(&mut w, 4)[..] else {
        unreachable!()
    };
    let (m1, m2) = (w.mutex().unwrap(), w.mutex().unwrap());
    let free = w.mutex().unwrap();
    assert_eq!(
        now_or_never(&mut w, a, Wait::Lock(m1), None),
        Ok(Some(Outcome::Acquired))
    );
    assert_eq!(
        now_or_never(&mut w, a, Wait::Lock(m2), None),
        Ok(Some(Outcome::Acquired))
    );
    assert_eq!(
        now_or_never(&mut w, b, Wait::Lock(free), None),
        Ok(Some(Outcome::Acquired))
    );
    assert_eq!(
        now_or_never(&mut w, a, Wait::Join(a), None),
        Err(WaitError::Deadlock)
    );
    assert_eq!(w.close(a), Err(WaitError::Busy), "detach is unsupported");
    assert_eq!(wait(&mut w, b, Wait::Lock(m1), None, 1), Ok(None));
    assert_eq!(wait(&mut w, c, Wait::Join(a), None, 2), Ok(None));
    assert_eq!(
        now_or_never(&mut w, d, Wait::Join(a), None),
        Err(WaitError::Busy)
    );
    // A thread with a pending wait cannot exit, nor wait twice.
    assert_eq!(w.exit(b, 0), Err(WaitError::Busy));
    assert_eq!(
        now_or_never(&mut w, b, Wait::Sleep, None),
        Err(WaitError::Busy)
    );
    assert_eq!(w.exit(a, 7), Ok(2));
    assert_eq!(
        done(&mut w),
        [(1, Outcome::Abandoned), (2, Outcome::Joined(7))]
    );
    // The joined handle is released; the abandoned mutexes stay abandoned.
    assert_eq!(
        now_or_never(&mut w, d, Wait::Join(a), None),
        Err(WaitError::InvalidHandle)
    );
    assert_eq!(
        now_or_never(&mut w, d, Wait::Lock(m2), None),
        Ok(Some(Outcome::Abandoned))
    );
    assert_eq!(w.unlock(m1, a), Err(WaitError::NotOwner));
    assert_eq!(w.close(m1), Ok(0));
    // b's own mutex is untouched by a's exit.
    assert_eq!(
        now_or_never(&mut w, c, Wait::Lock(free), Some(ms(0))),
        Ok(Some(Outcome::Timeout))
    );
    // Joining an exited thread answers at once; an unjoined one is reaped.
    assert_eq!(w.exit(c, 3), Ok(0));
    assert_eq!(w.exit(c, 3), Err(WaitError::InvalidHandle));
    assert_eq!(
        now_or_never(&mut w, d, Wait::Join(c), None),
        Ok(Some(Outcome::Joined(3)))
    );
    assert_eq!(
        now_or_never(&mut w, d, Wait::Join(c), None),
        Err(WaitError::InvalidHandle)
    );
    assert_eq!(w.exit(d, 4), Ok(0));
    assert_eq!(
        now_or_never(&mut w, d, Wait::Sleep, None),
        Err(WaitError::InvalidHandle)
    );
    assert_eq!(w.close(d), Ok(0));
    // A join that timed out frees the join slot.
    assert_eq!(
        wait(&mut w, b, Wait::Join(free), None, 0),
        Err(WaitError::WrongKind)
    );
    let e = w.thread().unwrap();
    assert_eq!(wait(&mut w, b, Wait::Join(e), Some(ms(11)), 5), Ok(None));
    assert_eq!(w.expire(ms(11)), 1);
    assert_eq!(done(&mut w), [(5, Outcome::Timeout)]);
    assert_eq!(wait(&mut w, b, Wait::Join(e), None, 6), Ok(None));
    assert_eq!(w.exit(e, 9), Ok(1));
    assert_eq!(done(&mut w), [(6, Outcome::Joined(9))]);
}

#[test]
fn closing_an_event_wakes_its_waiters_and_closed_handles_stay_invalid() {
    let mut w = table();
    let t = threads(&mut w, 2);
    let event = w.event(Reset::Auto, false).unwrap();
    let mutex = w.mutex().unwrap();
    assert_eq!(
        wait(&mut w, t[0], Wait::Event(event), Some(ms(50)), 0),
        Ok(None)
    );
    assert_eq!(wait(&mut w, t[1], Wait::Event(event), None, 1), Ok(None));
    assert_eq!(w.close(event), Ok(2));
    assert_eq!(w.next_deadline(), None);
    assert_eq!(done(&mut w), [(0, Outcome::Deleted), (1, Outcome::Deleted)]);
    assert_eq!(w.signal(event), Err(WaitError::InvalidHandle));
    assert_eq!(w.close(event), Err(WaitError::InvalidHandle));
    assert_eq!(
        now_or_never(&mut w, t[0], Wait::Event(event), None),
        Err(WaitError::InvalidHandle)
    );
    assert_eq!(w.signal(mutex), Err(WaitError::WrongKind));
    assert_eq!(w.reset(t[0]), Err(WaitError::WrongKind));
    assert_eq!(
        now_or_never(&mut w, t[0], Wait::Event(mutex), None),
        Err(WaitError::WrongKind)
    );
    assert_eq!(
        now_or_never(&mut w, event, Wait::Sleep, None),
        Err(WaitError::InvalidHandle)
    );
    assert_eq!(
        now_or_never(&mut w, mutex, Wait::Sleep, None),
        Err(WaitError::WrongKind)
    );
    // Handles are never reused, so the closed one cannot reach a new event.
    let next = w.event(Reset::Auto, true).unwrap();
    assert!(next.raw() > mutex.raw());
    assert_eq!(Handle::from_raw(0), None);
    assert_eq!(Handle::from_raw(next.raw()), Some(next));
}

#[test]
fn a_resolved_wait_is_handed_over_exactly_once() {
    let mut w = table();
    let t = threads(&mut w, 3);
    let event = w.event(Reset::Manual, false).unwrap();
    for (i, &thread) in t.iter().enumerate() {
        assert_eq!(
            wait(&mut w, thread, Wait::Event(event), Some(ms(20)), i as u32),
            Ok(None)
        );
    }
    // Signal, then expiry and a second signal: no second resolution.
    assert_eq!(w.signal(event), Ok(3));
    assert_eq!(w.expire(ms(20)), 0);
    assert_eq!(w.signal(event), Ok(0));
    assert_eq!(w.close(event), Ok(0));
    assert!(w.has_ready());
    // Skipped (blocked this epoch) keep their place; a refusal hands the
    // token back and stops, keeping it first.
    let mut seen = Vec::new();
    let refused = w.complete_with(
        |&token| token == 0,
        |token, _| {
            seen.push(token);
            if token == 1 {
                Err((token, "refused"))
            } else {
                Ok(())
            }
        },
    );
    assert_eq!((refused, &seen[..]), (Err((0, "refused")), &[1][..]));
    assert_eq!(
        done(&mut w),
        [
            (0, Outcome::Signaled),
            (1, Outcome::Signaled),
            (2, Outcome::Signaled)
        ]
    );
    assert!(!w.has_ready());
    assert_eq!(w.waiting(), 0);
    assert_eq!(done(&mut w), []);
    // Completion frees the caller for its next wait.
    assert_eq!(wait(&mut w, t[0], Wait::Sleep, None, 7), Ok(None));
}

#[test]
fn a_failed_block_records_nothing() {
    let mut w = table();
    let [a, b] = threads(&mut w, 2)[..] else {
        unreachable!()
    };
    let event = w.event(Reset::Auto, false).unwrap();
    let failed = w.wait(b, Wait::Join(a), Some(ms(30)), ms(10), 0, || {
        Err(Error::Closed)
    });
    assert_eq!(failed, Err(WaitError::Block(Error::Closed)));
    let failed = w.wait(b, Wait::Event(event), None, ms(10), 0, || {
        Err(Error::Cancelled)
    });
    assert_eq!(failed, Err(WaitError::Block(Error::Cancelled)));
    assert_eq!((w.waiting(), w.next_deadline()), (0, None));
    // Not marked as waiting or joining, and the signal is stored, not lost.
    assert_eq!(w.signal(event), Ok(0));
    assert_eq!(wait(&mut w, b, Wait::Join(a), None, 1), Ok(None));
    assert_eq!(w.exit(a, 2), Ok(1));
    assert_eq!(done(&mut w), [(1, Outcome::Joined(2))]);
}

#[test]
fn drain_returns_every_token_and_clears_waits() {
    let mut w = table();
    let t = threads(&mut w, 3);
    let m = w.mutex().unwrap();
    assert_eq!(
        now_or_never(&mut w, t[0], Wait::Lock(m), None),
        Ok(Some(Outcome::Acquired))
    );
    assert_eq!(wait(&mut w, t[1], Wait::Lock(m), Some(ms(40)), 1), Ok(None));
    assert_eq!(wait(&mut w, t[2], Wait::Join(t[0]), None, 2), Ok(None));
    assert_eq!(wait(&mut w, t[0], Wait::Sleep, None, 0), Ok(None));
    assert_eq!(w.expire(ms(40)), 1);
    let mut tokens = w.drain();
    tokens.sort_unstable();
    assert_eq!(tokens, [0, 1, 2]);
    assert_eq!(
        (w.waiting(), w.has_ready(), w.next_deadline()),
        (0, false, None)
    );
    // Objects stay; threads may wait and join again.
    assert_eq!(wait(&mut w, t[2], Wait::Join(t[0]), None, 3), Ok(None));
    assert_eq!(w.unlock(m, t[0]), Ok(false));
    assert_eq!(w.exit(t[0], 1), Ok(1));
}

#[test]
fn deadlines_convert_wall_time_once_and_reject_overflow() {
    let kernel = Kernel::new(true);
    let services = kernel.services();
    let mut clock = GuestClock::new(services.clone(), NonZeroU64::new(1_000_000).unwrap());
    services.advance(ms(5)).unwrap();
    assert_eq!(deadline(&clock, Timeout::Infinite), Ok((ms(5), None)));
    assert_eq!(
        deadline(&clock, Timeout::After(ms(3))),
        Ok((ms(5), Some(ms(8))))
    );
    assert_eq!(
        deadline(&clock, Timeout::After(Duration::MAX)),
        Err(nw_kernel::Error::Overflow)
    );
    assert_eq!(
        deadline(&clock, Timeout::AtWall(0)),
        Err(nw_kernel::Error::NotStarted)
    );
    clock.set_wall(1_000_000_000).unwrap();
    let (start, wall) = deadline(&clock, Timeout::AtWall(1_000_000_000 + 2_000_000)).unwrap();
    assert_eq!((start, wall), (ms(5), Some(ms(7))));
    // A passed wall time is the wait start itself: an expired deadline.
    assert_eq!(
        deadline(&clock, Timeout::AtWall(3)),
        Ok((ms(5), Some(ms(5))))
    );
    // Moving the wall clock later does not move the recorded deadline.
    let mut w = table();
    let t = w.thread().unwrap();
    assert_eq!(w.wait(t, Wait::Sleep, wall, start, 1, || Ok(1)), Ok(None));
    clock.set_wall(0).unwrap();
    services.advance(ms(1)).unwrap();
    assert_eq!(w.expire(now(&clock).unwrap()), 0);
    clock.set_wall(u64::MAX).unwrap();
    services.advance(ms(1)).unwrap();
    assert_eq!(w.expire(now(&clock).unwrap()), 1);
    assert_eq!(done(&mut w), [(1, Outcome::Slept)]);
}

#[test]
fn a_mutex_received_by_handoff_is_abandoned_when_its_new_owner_exits() {
    let mut w = table();
    let [a, b, c] = threads(&mut w, 3)[..] else {
        unreachable!()
    };
    let m = w.mutex().unwrap();
    assert_eq!(
        now_or_never(&mut w, a, Wait::Lock(m), None),
        Ok(Some(Outcome::Acquired))
    );
    assert_eq!(wait(&mut w, b, Wait::Lock(m), None, 1), Ok(None));
    assert_eq!(w.unlock(m, a), Ok(true));
    assert_eq!(done(&mut w), [(1, Outcome::Acquired)]);
    assert_eq!(wait(&mut w, c, Wait::Lock(m), None, 2), Ok(None));
    // b got the mutex by handoff, so its exit must abandon it.
    assert_eq!(w.exit(b, 0), Ok(1));
    assert_eq!(done(&mut w), [(2, Outcome::Abandoned)]);
    assert_eq!(
        now_or_never(&mut w, a, Wait::Lock(m), None),
        Ok(Some(Outcome::Abandoned))
    );
    assert_eq!(w.close(m), Ok(0));
}

#[test]
fn a_refused_completion_keeps_what_the_wait_consumed() {
    let mut w = table();
    let [a, b] = threads(&mut w, 2)[..] else {
        unreachable!()
    };
    let m = w.mutex().unwrap();
    assert_eq!(
        now_or_never(&mut w, a, Wait::Lock(m), None),
        Ok(Some(Outcome::Acquired))
    );
    assert_eq!(wait(&mut w, b, Wait::Lock(m), None, 1), Ok(None));
    assert_eq!(w.unlock(m, a), Ok(true));
    // The driver's completion fails (as after a host copy failure): the
    // handoff is not rolled back, and the wait stays resolved.
    let refused = w.complete_with(|_| false, |token, _| Err((token, ())));
    assert_eq!(refused, Err((0, ())));
    assert_eq!(w.unlock(m, a), Err(WaitError::NotOwner));
    assert_eq!(
        now_or_never(&mut w, a, Wait::Lock(m), Some(ms(0))),
        Ok(Some(Outcome::Timeout))
    );
    assert_eq!(done(&mut w), [(1, Outcome::Acquired)]);
    assert_eq!(w.unlock(m, b), Ok(false));
}

#[test]
fn pthread_recursive_unlock_hands_off_only_after_last_level() {
    let mut w = table();
    let t = threads(&mut w, 2);
    let mutex = w.mutex_with_kind(MutexKind::Recursive).unwrap();
    for _ in 0..2 {
        assert_eq!(
            now_or_never(&mut w, t[0], Wait::Lock(mutex), None),
            Ok(Some(Outcome::Acquired))
        );
    }
    assert_eq!(wait(&mut w, t[1], Wait::Lock(mutex), None, 7), Ok(None));
    assert_eq!(w.unlock(mutex, t[1]), Err(WaitError::NotOwner));
    assert_eq!(w.unlock(mutex, t[0]), Ok(false));
    assert!(done(&mut w).is_empty());
    assert_eq!(w.unlock(mutex, t[0]), Ok(true));
    assert_eq!(done(&mut w), [(7, Outcome::Acquired)]);
    assert_eq!(w.unlock(mutex, t[1]), Ok(false));
    assert_eq!(w.close(mutex), Ok(0));
}
#[test]
fn pthread_normal_self_lock_times_out_and_recursive_depth_is_bounded() {
    let mut w = table();
    let t = threads(&mut w, 1)[0];
    let mutex = w.mutex_with_kind(MutexKind::Normal).unwrap();
    assert_eq!(
        now_or_never(&mut w, t, Wait::Lock(mutex), None),
        Ok(Some(Outcome::Acquired))
    );
    assert_eq!(
        now_or_never(&mut w, t, Wait::Lock(mutex), Some(ms(10))),
        Ok(Some(Outcome::Timeout))
    );
    let recursive = w.mutex_with_kind(MutexKind::Recursive).unwrap();
    assert_eq!(
        now_or_never(&mut w, t, Wait::Lock(recursive), None),
        Ok(Some(Outcome::Acquired))
    );
    if let Object::Mutex { depth, .. } = w.entry(recursive).unwrap() {
        *depth = i32::MAX as u32;
    }
    assert_eq!(
        now_or_never(&mut w, t, Wait::Lock(recursive), None),
        Err(WaitError::Limit)
    );
    assert_eq!(w.exit(t, 0), Ok(0));
}
