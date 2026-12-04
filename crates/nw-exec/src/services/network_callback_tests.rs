//! State-callback delivery of the offline network family (#138): owed
//! events run as guest callbacks on the checking thread, over the real
//! model-port coordinator with real participant threads. Entries are
//! synthetic guest addresses; [`Guest`] runs the handler a test placed at
//! one, else returns 0.
use super::super::{NP_CALLBACKS, net, np};
use super::{Driver, FILL, Guest, HOLE, LONG, OUT, code, ok};
use crate::Error;
use crate::coordinator::Wakeup;
use crate::services::Service;
use crate::services::input::{Local, Profile};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The local profile's initial user (synthetic).
const USER: u32 = 0x51;
/// A second local user.
const OTHER: u32 = 0x52;
const F1: u64 = 0x4000;
const F2: u64 = 0x4100;
const F3: u64 = 0x4200;

fn with_users(d: &mut Driver, users: &[(u32, u8)]) {
    d.dispatcher
        .set_local(Local::new(Profile::new(users).unwrap(), None));
}
/// The console values the sources give, literal on purpose so a changed
/// constant fails here: connection event 1 is *disconnected*, account
/// state 1 is *signed out*.
fn disconnected(argument: u64) -> [u64; 6] {
    [1, argument, 0, 0, 0, 0]
}
fn signed_out(user: u32, argument: u64) -> [u64; 6] {
    [u64::from(user), 1, argument, 0, 0, 0]
}

#[test]
fn the_delivered_values_are_the_console_values() {
    assert_eq!(net::EVENT_DISCONNECTED, 1);
    assert_eq!(np::STATE_SIGNED_OUT, 1);
}

#[test]
fn a_connection_check_delivers_each_owed_event_once_on_the_calling_thread() {
    let mut d = Driver::new();
    let before = d.epochs;
    let (results, delivered) = d.solo(|g| {
        let r = vec![
            g.call(Service::NetCallbackRegister, &[F1, 0xa1, OUT]),
            g.call(Service::NetCallbackRegister, &[F2, 0xa2, OUT + 8]),
            g.call(Service::NetCallbackCheck, &[]),
            g.call(Service::NetCallbackCheck, &[]),
        ];
        (r, g.1.clone())
    });
    assert_eq!(ok(results), [0, 0, 0, 0]);
    assert_eq!(
        delivered,
        [(F1, disconnected(0xa1)), (F2, disconnected(0xa2))]
    );
    // Two registrations, a check that ran two callbacks (one epoch for the
    // check, one per returned callback), and a check that delivered nothing.
    assert_eq!(d.epochs - before, 2 + 3 + 1);
    assert_eq!(d.dispatcher.network_callbacks(), (0, 0, 0));
    assert_eq!(d.dispatcher.network_live(), (2, 0, 0));
}

#[test]
fn unregistering_drops_an_owed_event_and_a_new_registration_owes_its_own() {
    let mut d = Driver::new();
    let delivered = d.solo(|g| {
        g.call(Service::NetCallbackRegister, &[F1, 1, OUT]).unwrap();
        g.call(Service::NetCallbackRegister, &[F2, 2, OUT + 8])
            .unwrap();
        // Slot 0 is dropped before any check.
        g.call(Service::NetCallbackUnregister, &[0]).unwrap();
        assert_eq!(g.call(Service::NetCallbackCheck, &[]), Ok(0));
        // The same function and slot again: a new registration.
        g.call(Service::NetCallbackRegister, &[F1, 3, OUT]).unwrap();
        assert_eq!(g.word32(OUT), 0);
        assert_eq!(g.call(Service::NetCallbackCheck, &[]), Ok(0));
        g.1.clone()
    });
    assert_eq!(delivered, [(F2, disconnected(2)), (F1, disconnected(3))]);
}

/// Inside a callback: unregistering a slot the same check still owes skips
/// it, and a registration made during the check waits for the next one.
#[test]
fn changes_inside_a_callback_apply_to_the_rest_of_the_check() {
    fn first(g: &mut Guest, _: [u64; 6]) -> Result<u64, Error> {
        // Slot 1 (F2) is owed in this check: unregister it.
        assert_eq!(g.call(Service::NetCallbackUnregister, &[1])?, 0);
        // Slot 1 is free again: F3 takes it and owes its own event.
        assert_eq!(g.call(Service::NetCallbackRegister, &[F3, 3, OUT + 16])?, 0);
        // Read-only queries are ordinary calls inside a callback.
        assert_eq!(g.call(Service::NetStateGet, &[OUT + 24])?, 0);
        Ok(0x1234)
    }
    let mut d = Driver::new();
    let (results, delivered, slot) = d.solo(|g| {
        g.2.insert(F1, first);
        let r = vec![
            g.call(Service::NetCallbackRegister, &[F1, 1, OUT]),
            g.call(Service::NetCallbackRegister, &[F2, 2, OUT + 8]),
            g.call(Service::NetCallbackCheck, &[]),
        ];
        let between = g.1.len();
        let mut r2 = r;
        r2.push(g.call(Service::NetCallbackCheck, &[]));
        r2.push(Ok(between as i64));
        (r2, g.1.clone(), g.word32(OUT + 16))
    });
    // The first check delivered F1 only; the callback's own RAX is ignored.
    assert_eq!(ok(results), [0, 0, 0, 0, 1]);
    assert_eq!(slot, 1);
    assert_eq!(delivered, [(F1, disconnected(1)), (F3, disconnected(3))]);
    assert_eq!(d.dispatcher.network_callbacks(), (0, 0, 0));
}

#[test]
fn a_nested_check_inside_a_callback_ends_the_session() {
    fn nested(g: &mut Guest, _: [u64; 6]) -> Result<u64, Error> {
        g.call(Service::NetCallbackCheck, &[]).map(|r| r as u64)
    }
    fn nested_np(g: &mut Guest, _: [u64; 6]) -> Result<u64, Error> {
        g.call(Service::NpCallbackCheck, &[]).map(|r| r as u64)
    }
    for handler in [nested as super::Handler, nested_np] {
        let mut d = Driver::new();
        with_users(&mut d, &[(USER, 0)]);
        let (error, result) = d.aborts(move |g| {
            g.2.insert(F1, handler);
            g.call(Service::NetCallbackRegister, &[F1, 1, OUT]).unwrap();
            // An account callback is owed too, so a nested account check
            // would have something to deliver.
            g.call(Service::NpStateCallbackRegister, &[F2, 2]).unwrap();
            g.call(Service::NetCallbackCheck, &[])
        });
        assert_eq!(error, Error::UnsupportedProfile);
        assert!(result.is_err());
        // The outer delivery was consumed before the guest ran.
        assert_eq!(d.dispatcher.network_callbacks(), (1, 1, 1));
    }
}

#[test]
fn thread_or_process_exit_inside_a_network_callback_ends_the_session() {
    fn exit(g: &mut Guest, _: [u64; 6]) -> Result<u64, Error> {
        g.call(Service::ThreadExit, &[7]).map(|r| r as u64)
    }
    fn finalize(g: &mut Guest, _: [u64; 6]) -> Result<u64, Error> {
        g.call(Service::CxaExitFinalize, &[0]).map(|r| r as u64)
    }
    for handler in [exit as super::Handler, finalize] {
        let mut d = Driver::with_exit_services();
        let (error, result) = d.aborts(move |g| {
            g.2.insert(F1, handler);
            g.call(Service::NetCallbackRegister, &[F1, 1, OUT]).unwrap();
            g.call(Service::NetCallbackCheck, &[])
        });
        assert!(result.is_err());
        assert_eq!(error, Error::UnsupportedProfile);
        assert_eq!(d.dispatcher.network_callbacks(), (0, 0, 1));
    }
}

/// A callback whose guest access faults ends the session like any native
/// fault; the event it was given is not delivered again.
#[test]
fn a_faulting_callback_ends_the_session_and_its_event_stays_consumed() {
    fn faults(g: &mut Guest, _: [u64; 6]) -> Result<u64, Error> {
        g.call(Service::NetStateGet, &[HOLE]).map(|r| r as u64)
    }
    let mut d = Driver::new();
    let (error, result) = d.aborts(|g| {
        g.2.insert(F1, faults);
        g.call(Service::NetCallbackRegister, &[F1, 1, OUT]).unwrap();
        g.call(Service::NetCallbackRegister, &[F2, 2, OUT + 8])
            .unwrap();
        g.call(Service::NetCallbackCheck, &[])
    });
    assert!(matches!(error, Error::Memory(_)), "{error:?}");
    assert!(result.is_err());
    // F1 was consumed, F2 is still owed; the check never finished.
    assert_eq!(d.dispatcher.network_callbacks(), (0, 1, 1));
}

#[test]
fn account_state_callbacks_are_bounded_and_owe_one_signed_out_delivery() {
    let mut d = Driver::new();
    with_users(&mut d, &[(USER, 0), (OTHER, 1)]);
    let (results, delivered) = d.solo(|g| {
        let mut r = vec![
            g.call(Service::NpStateCallbackRegister, &[0, 1]),
            // Nothing is owed yet, so a check delivers nothing.
            g.call(Service::NpCallbackCheck, &[]),
        ];
        for i in 0..NP_CALLBACKS as u64 {
            r.push(g.call(Service::NpStateCallbackRegister, &[F1 + 16 * i, i]));
        }
        r.extend([
            // A function already registered, checked before fullness.
            g.call(Service::NpStateCallbackRegister, &[F1, 9]),
            g.call(Service::NpStateCallbackRegister, &[0x9000, 9]),
            // Ids are 1 to 8.
            g.call(Service::NpStateCallbackUnregister, &[0]),
            g.call(Service::NpStateCallbackUnregister, &[9]),
            g.call(Service::NpStateCallbackUnregister, &[(-1i64) as u64]),
            g.call(Service::NpStateCallbackUnregister, &[4]),
            g.call(Service::NpStateCallbackUnregister, &[4]),
            g.call(Service::NpStateCallbackRegister, &[0x9000, 10]),
            g.call(Service::NpCallbackCheck, &[]),
            g.call(Service::NpCallbackCheck, &[]),
        ]);
        (r, g.1.clone())
    });
    let mut expected = vec![code(np::INVALID_ARGUMENT), 0];
    expected.extend(1..=NP_CALLBACKS as i64);
    expected.extend([
        code(np::CALLBACK_ALREADY_REGISTERED),
        code(np::CALLBACK_MAX),
        code(np::INVALID_ID),
        code(np::INVALID_ID),
        code(np::INVALID_ID),
        0,
        code(np::CALLBACK_NOT_REGISTERED),
        4,
        0,
        0,
    ]);
    assert_eq!(ok(results), expected);
    // Each registration once, as (initial user, signed out, user data),
    // lowest slot first; slot 3 holds the replacement.
    let expected: Vec<_> = (0..NP_CALLBACKS as u64)
        .map(|i| match i {
            3 => (0x9000, signed_out(USER, 10)),
            i => (F1 + 16 * i, signed_out(USER, i)),
        })
        .collect();
    assert_eq!(delivered, expected);
    assert_eq!(d.dispatcher.network_callbacks(), (NP_CALLBACKS, 0, 0));
}

/// Without a local user no truthful user id exists for the delivery: an owed
/// delivery ends the session before any callback runs. A check with nothing
/// owed needs no user.
#[test]
fn an_account_delivery_without_a_local_user_ends_the_session() {
    let mut d = Driver::new();
    assert_eq!(d.solo(|g| g.call(Service::NpCallbackCheck, &[])), Ok(0));
    let (error, (result, delivered)) = d.aborts(|g| {
        g.call(Service::NpStateCallbackRegister, &[F1, 1]).unwrap();
        (g.call(Service::NpCallbackCheck, &[]), g.1.len())
    });
    assert_eq!(error, Error::UnsupportedProfile);
    assert!(result.is_err());
    assert_eq!(delivered, 0);
    assert_eq!(d.dispatcher.network_callbacks(), (1, 1, 0));
}

#[test]
fn account_country_is_signed_out_for_local_users_and_unknown_otherwise() {
    let mut d = Driver::new();
    with_users(&mut d, &[(USER, 0), (OTHER, 1)]);
    let (results, untouched) = d.solo(|g| {
        g.fill(OUT, 4);
        let r = vec![
            g.call(Service::NpAccountCountryGet, &[u64::from(USER), 0]),
            g.call(Service::NpAccountCountryGet, &[(-1i64) as u64, OUT]),
            g.call(Service::NpAccountCountryGet, &[u64::from(USER), OUT]),
            g.call(Service::NpAccountCountryGet, &[u64::from(OTHER), OUT]),
            g.call(Service::NpAccountCountryGet, &[0x53, OUT]),
            g.call(Service::NpAccountCountryGet, &[0, OUT]),
            g.call(Service::NpAccountCountryGet, &[(-2i64) as u64, OUT]),
            // A faulting output is never touched, so it never faults.
            g.call(Service::NpAccountCountryGet, &[u64::from(USER), HOLE]),
        ];
        (r, g.bytes(OUT, 4))
    });
    assert_eq!(
        ok(results),
        [
            code(np::INVALID_ARGUMENT),
            code(np::INVALID_ARGUMENT),
            code(np::SIGNED_OUT),
            code(np::SIGNED_OUT),
            code(np::USER_NOT_FOUND),
            code(np::USER_NOT_FOUND),
            code(np::USER_NOT_FOUND),
            code(np::SIGNED_OUT),
        ]
    );
    assert_eq!(untouched, [FILL; 4]);
}

/// Checks on several threads at once deliver every owed event exactly once
/// in total, each on the thread whose check ran it.
#[test]
fn concurrent_checks_deliver_each_registration_once_in_total() {
    let mut d = Driver::new();
    with_users(&mut d, &[(USER, 0)]);
    d.solo(|g| {
        for i in 0..8u64 {
            g.call(Service::NetCallbackRegister, &[F1 + 16 * i, i, OUT + 8 * i])
                .unwrap();
            g.call(Service::NpStateCallbackRegister, &[F2 + 16 * i, i])
                .unwrap();
        }
    });
    let threads = 6;
    let workers: Vec<_> = d
        .guests(threads)
        .into_iter()
        .map(|guest| {
            d.spawn(guest, |g| {
                let net = g.call(Service::NetCallbackCheck, &[]);
                let np = g.call(Service::NpCallbackCheck, &[]);
                (net, np, g.1.clone())
            })
        })
        .collect();
    d.run(threads + 1).unwrap();
    let mut delivered = Vec::new();
    for w in workers {
        let (net, np, mine) = w.join().unwrap();
        assert_eq!((net, np), (Ok(0), Ok(0)));
        delivered.extend(mine);
    }
    delivered.sort_unstable();
    let mut expected: Vec<_> = (0..8u64)
        .flat_map(|i| {
            [
                (F1 + 16 * i, disconnected(i)),
                (F2 + 16 * i, signed_out(USER, i)),
            ]
        })
        .collect();
    expected.sort_unstable();
    assert_eq!(delivered, expected);
    assert_eq!(d.dispatcher.network_callbacks(), (8, 0, 0));
}

/// Timeout coverage: a check never waits. Each epoch answers every call or
/// callback return (the driver asserts no waits and no ready work after
/// each), and a check costs one epoch plus one per delivered callback.
#[test]
fn a_check_never_waits_and_costs_one_epoch_per_callback() {
    let mut d = Driver::new();
    with_users(&mut d, &[(USER, 0)]);
    d.solo(|g| {
        g.call(Service::NetCallbackRegister, &[F1, 1, OUT]).unwrap();
        g.call(Service::NpStateCallbackRegister, &[F2, 2]).unwrap();
    });
    let before = d.epochs;
    let delivered = d.solo(|g| {
        assert_eq!(g.call(Service::NetCallbackCheck, &[]), Ok(0));
        assert_eq!(g.call(Service::NpCallbackCheck, &[]), Ok(0));
        g.1.clone()
    });
    assert_eq!(d.epochs - before, 4);
    assert_eq!(delivered.len(), 2);
    // An hour of guest time changes nothing: nothing more is owed.
    d.kernel
        .services()
        .advance(Duration::from_secs(3600))
        .unwrap();
    let before = d.epochs;
    let later = d.solo(|g| {
        assert_eq!(g.call(Service::NetCallbackCheck, &[]), Ok(0));
        assert_eq!(g.call(Service::NpCallbackCheck, &[]), Ok(0));
        g.1.len()
    });
    assert_eq!((later, d.epochs - before), (0, 2));
}

/// Cancellation coverage: cancelling while a thread runs a delivered
/// callback ends that thread's check as cancelled, holds no wait token and
/// never hangs; the remaining owed event stays owed and bounded.
#[test]
fn cancelling_during_a_delivery_never_hangs_and_holds_no_tokens() {
    static INSIDE: AtomicBool = AtomicBool::new(false);
    static RELEASE: AtomicBool = AtomicBool::new(false);
    INSIDE.store(false, Ordering::SeqCst);
    RELEASE.store(false, Ordering::SeqCst);
    fn waits(_: &mut Guest, _: [u64; 6]) -> Result<u64, Error> {
        INSIDE.store(true, Ordering::SeqCst);
        let limit = Instant::now() + LONG;
        while !RELEASE.load(Ordering::SeqCst) {
            assert!(Instant::now() < limit);
            std::thread::yield_now();
        }
        Ok(0)
    }
    let mut d = Driver::new();
    let guest = d.guests(1).pop().unwrap();
    let finished = Arc::new(AtomicUsize::new(0));
    let done = finished.clone();
    let worker = d.spawn(guest, move |g| {
        g.2.insert(F1, waits);
        g.call(Service::NetCallbackRegister, &[F1, 1, OUT]).unwrap();
        g.call(Service::NetCallbackRegister, &[F2, 2, OUT + 8])
            .unwrap();
        let r = g.call(Service::NetCallbackCheck, &[]);
        done.fetch_add(1, Ordering::SeqCst);
        r
    });
    let limit = Instant::now() + LONG;
    while !INSIDE.load(Ordering::SeqCst) {
        assert!(Instant::now() < limit);
        if let Ok(Wakeup::Request) = d.coordinator.wait_for_request(Duration::from_millis(2)) {
            d.epoch().unwrap();
        }
    }
    d.coordinator.cancel();
    assert_eq!(d.dispatcher.drain().unwrap().len(), 0);
    RELEASE.store(true, Ordering::SeqCst);
    assert_eq!(worker.join().unwrap(), Err(Error::Cancelled));
    assert_eq!(finished.load(Ordering::SeqCst), 1);
    // F1 was consumed, F2 stays owed; the cancelled check is not finished.
    assert_eq!(d.dispatcher.network_callbacks(), (0, 1, 1));
    assert_eq!(d.dispatcher.network_live(), (2, 0, 0));
}

/// A user id with its top bit set is the same 32-bit id the user services
/// report: the account callback delivers it and the country query knows it.
#[test]
fn a_high_bit_user_id_is_one_user_for_delivery_and_country() {
    const HIGH: u32 = 0x8000_0001;
    let mut d = Driver::new();
    with_users(&mut d, &[(HIGH, 0)]);
    let (results, delivered) = d.solo(|g| {
        let r = vec![
            g.call(Service::NpStateCallbackRegister, &[F1, 7]),
            g.call(Service::NpCallbackCheck, &[]),
            g.call(Service::NpAccountCountryGet, &[u64::from(HIGH), OUT]),
            // The same id as a sign-extended 64-bit register.
            g.call(
                Service::NpAccountCountryGet,
                &[i64::from(HIGH as i32) as u64, OUT],
            ),
        ];
        (r, g.1.clone())
    });
    assert_eq!(
        ok(results),
        [1, 0, code(np::SIGNED_OUT), code(np::SIGNED_OUT)]
    );
    assert_eq!(delivered, [(F1, signed_out(HIGH, 7))]);
}

/// A registration made on another thread while a check is delivering waits
/// for the next check: the running check delivers only what was owed when it
/// began.
#[test]
fn a_registration_on_another_thread_during_a_check_waits_for_the_next() {
    static INSIDE: AtomicBool = AtomicBool::new(false);
    static RELEASE: AtomicBool = AtomicBool::new(false);
    INSIDE.store(false, Ordering::SeqCst);
    RELEASE.store(false, Ordering::SeqCst);
    // Guest code polls safepoints on its loops, so other threads' epochs
    // still quiesce while this callback runs.
    fn waits(g: &mut Guest, _: [u64; 6]) -> Result<u64, Error> {
        INSIDE.store(true, Ordering::SeqCst);
        let limit = Instant::now() + LONG;
        while !RELEASE.load(Ordering::SeqCst) {
            assert!(Instant::now() < limit);
            g.0.safepoint()?;
            std::thread::yield_now();
        }
        Ok(0)
    }
    let mut d = Driver::new();
    let checker = d.guests(1).pop().unwrap();
    let first = d.spawn(checker, |g| {
        g.2.insert(F1, waits);
        g.call(Service::NetCallbackRegister, &[F1, 1, OUT]).unwrap();
        let r = g.call(Service::NetCallbackCheck, &[]);
        (r, g.1.clone())
    });
    let limit = Instant::now() + LONG;
    while !INSIDE.load(Ordering::SeqCst) {
        assert!(Instant::now() < limit);
        if let Ok(Wakeup::Request) = d.coordinator.wait_for_request(Duration::from_millis(2)) {
            d.epoch().unwrap();
        }
    }
    // The checker is inside its callback; another thread registers twice
    // (slot 1 and 2) and its registrations owe their events. It is admitted
    // now, so it never holds up an earlier epoch.
    let other = d.guests(1).pop().unwrap();
    let second = d.spawn(other, |g| {
        (
            g.call(Service::NetCallbackRegister, &[F2, 2, OUT + 8]),
            g.call(Service::NetCallbackRegister, &[F3, 3, OUT + 16]),
        )
    });
    while d.finished.load(Ordering::SeqCst) < 1 {
        assert!(Instant::now() < limit);
        if let Ok(Wakeup::Request) = d.coordinator.wait_for_request(Duration::from_millis(2)) {
            d.epoch().unwrap();
        }
    }
    assert_eq!(second.join().unwrap(), (Ok(0), Ok(0)));
    assert_eq!(d.dispatcher.network_callbacks(), (0, 2, 1));
    RELEASE.store(true, Ordering::SeqCst);
    d.run(2).unwrap();
    let (result, delivered) = first.join().unwrap();
    assert_eq!(result, Ok(0));
    assert_eq!(delivered, [(F1, disconnected(1))]);
    // The next check delivers the other thread's registrations.
    let later = d.solo(|g| {
        assert_eq!(g.call(Service::NetCallbackCheck, &[]), Ok(0));
        g.1.clone()
    });
    assert_eq!(later, [(F2, disconnected(2)), (F3, disconnected(3))]);
    assert_eq!(d.dispatcher.network_callbacks(), (0, 0, 0));
}
