//! Pure tests of event queues in the wait table, flip registrations and
//! queue-wait cookies, with plain tokens. The services are tested end to end
//! in dispatch_tests.rs and dispatch_gpu_tests.rs.
use super::*;
use crate::services::waits::{Kind, Limits, Outcome, Wait, WaitError};
use nw_kernel::Reset;
use std::time::Duration;

type Table = Waits<u32>;

fn table() -> Table {
    Waits::new(Limits::DEFAULT)
}
/// Starts a wait at time 10 ms whose `block` hands over `token`.
fn wait(w: &mut Table, caller: Handle, on: Wait, token: u32) -> Option<Outcome> {
    let now = Duration::from_millis(10);
    w.wait(caller, on, None, now, u64::from(token), || Ok(token))
        .unwrap()
}
/// Completes everything resolved, in order.
fn done(w: &mut Table) -> Vec<(u32, Outcome)> {
    let mut out = Vec::new();
    w.complete_with(
        |_| false,
        |token, c| {
            out.push((token, c.outcome));
            Ok::<(), (u32, ())>(())
        },
    )
    .unwrap();
    out
}

#[test]
fn a_queue_holds_one_pending_event_that_one_wait_consumes_in_fifo_order() {
    let mut w = table();
    let t: Vec<_> = (0..3).map(|_| w.thread().unwrap()).collect();
    let q = w.queue().unwrap();
    assert_eq!(w.kind(q), Some(Kind::Queue));
    // Nothing pending: every waiter parks; one trigger wakes the first.
    for (i, &thread) in t.iter().enumerate() {
        assert_eq!(wait(&mut w, thread, Wait::Event(q), i as u32), None);
    }
    assert_eq!(w.signal(q), Ok(1));
    assert_eq!(done(&mut w), [(0, Outcome::Signaled)]);
    assert_eq!(w.signal(q), Ok(1));
    assert_eq!(done(&mut w), [(1, Outcome::Signaled)]);
    // Deleting the queue wakes the last waiter with `Deleted`.
    assert_eq!(w.close(q), Ok(1));
    assert_eq!(done(&mut w), [(2, Outcome::Deleted)]);
    assert_eq!(w.kind(q), None);

    // Triggers with no waiter coalesce into one pending event.
    let q = w.queue().unwrap();
    assert_eq!((w.signal(q), w.signal(q)), (Ok(0), Ok(0)));
    assert_eq!(
        wait(&mut w, t[0], Wait::Event(q), 7),
        Some(Outcome::Signaled)
    );
    assert_eq!(wait(&mut w, t[0], Wait::Event(q), 8), None);
    assert_eq!(w.close(q), Ok(1));
    assert_eq!(done(&mut w), [(8, Outcome::Deleted)]);

    // A reset drops a pending event.
    let q = w.queue().unwrap();
    assert_eq!(w.signal(q), Ok(0));
    w.reset(q).unwrap();
    let poll = w.wait(
        t[1],
        Wait::Event(q),
        Some(Duration::ZERO),
        Duration::ZERO,
        0,
        || panic!("blocked"),
    );
    assert_eq!(poll, Ok(Some(Outcome::Timeout)));
    // A queue is no mutex.
    let lock = w.wait(t[1], Wait::Lock(q), None, Duration::ZERO, 0, || Ok(0));
    assert_eq!(lock, Err(WaitError::WrongKind));
    // An event is not a queue, though both are waited on alike.
    let event = w.event(Reset::Auto, false).unwrap();
    assert_eq!(w.kind(event), Some(Kind::Event));
}

#[test]
fn flips_trigger_only_the_queues_registered_for_their_display() {
    let mut w = table();
    let t = w.thread().unwrap();
    let [a, b, c] = [(); 3].map(|()| w.queue().unwrap());
    let mut flips = Flips::default();
    assert!(flips.add(a, 1));
    assert!(flips.add(b, 1));
    assert!(flips.add(c, 2));
    // Again for the same display: nothing changes; another display: refused.
    assert!(flips.add(a, 1));
    assert!(!flips.add(a, 2));
    flips.flipped(1, &mut w).unwrap();
    let poll = |w: &mut Table, q| {
        w.wait(
            t,
            Wait::Event(q),
            Some(Duration::ZERO),
            Duration::ZERO,
            0,
            || panic!("blocked"),
        )
        .unwrap()
    };
    // One event each for display 1's queues, none for display 2's, and a
    // refused registration left `a` hearing display 1 only.
    assert_eq!(poll(&mut w, a), Some(Outcome::Signaled));
    assert_eq!(poll(&mut w, a), Some(Outcome::Timeout));
    assert_eq!(poll(&mut w, b), Some(Outcome::Signaled));
    assert_eq!(poll(&mut w, c), Some(Outcome::Timeout));
    flips.flipped(2, &mut w).unwrap();
    assert_eq!(poll(&mut w, a), Some(Outcome::Timeout));
    assert_eq!(poll(&mut w, c), Some(Outcome::Signaled));

    // A deleted queue is forgotten: later flips do not reach a dead handle.
    w.close(b).unwrap();
    flips.remove_queue(b);
    flips.flipped(1, &mut w).unwrap();
    // A closed display's queues lose their pending event and stop hearing it.
    flips.remove_display(1, &mut w).unwrap();
    assert_eq!(poll(&mut w, a), Some(Outcome::Timeout));
    flips.flipped(1, &mut w).unwrap();
    assert_eq!(poll(&mut w, a), Some(Outcome::Timeout));
    // Unregistered, `a` may hear another display now.
    assert!(flips.add(a, 2));
    flips.flipped(2, &mut w).unwrap();
    assert_eq!(poll(&mut w, a), Some(Outcome::Signaled));
    assert_eq!(poll(&mut w, c), Some(Outcome::Signaled));
}

#[test]
fn batched_flips_wake_waiters_and_coalesce_without_looping_over_the_count() {
    for waiter_count in [1u32, 4, 16] {
        let mut w = table();
        let q = w.queue().unwrap();
        let mut flips = Flips::default();
        assert!(flips.add(q, 1));
        let threads: Vec<_> = (0..waiter_count).map(|_| w.thread().unwrap()).collect();
        for (i, &t) in threads.iter().enumerate() {
            assert_eq!(wait(&mut w, t, Wait::Event(q), i as u32), None);
        }
        flips.flipped_many(1, 0, &mut w).unwrap();
        assert!(done(&mut w).is_empty());
        // Only waiter_count + 1 signals are needed even for this count.
        flips.flipped_many(1, u64::MAX, &mut w).unwrap();
        assert_eq!(
            done(&mut w),
            (0..waiter_count)
                .map(|i| (i, Outcome::Signaled))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            wait(&mut w, threads[0], Wait::Event(q), 100),
            Some(Outcome::Signaled)
        );
        assert_eq!(wait(&mut w, threads[0], Wait::Event(q), 101), None);
    }
}

#[test]
fn queue_wait_cookies_carry_their_count_and_plain_cookies_are_unchanged() {
    // Every other wait's cookie is its service index, as before.
    for service in Service::ALL {
        assert_eq!(super::service(service as u64), Some(service));
    }
    assert_eq!(super::service(Service::ALL.len() as u64), None);
    for at in [0x10, 0x7fff_ffff_fffc, (1 << 56) - 4] {
        let cookie = cookie(Service::EventQueueWait, GuestVa(at)).unwrap();
        assert_eq!(super::service(cookie), Some(Service::EventQueueWait));
        assert_eq!(count(cookie), GuestVa(at));
    }
    assert_eq!(
        cookie(Service::EventQueueWait, GuestVa(1 << 56)),
        Err(Error::Host)
    );
}
