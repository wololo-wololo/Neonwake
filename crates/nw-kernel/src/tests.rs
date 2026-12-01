use super::*;
use std::sync::mpsc;

const LIMIT: Duration = Duration::from_secs(5);

#[test]
fn shutdown_interrupts_worker_joins_and_drop_releases_service_objects() {
    let k = Kernel::new(true);
    let s = k.services();
    let event = s.event(Reset::Manual, false).unwrap();
    let first = k
        .spawn(move |c| {
            assert_eq!(
                c.services().wait_event(event, None, None),
                Err(Error::Shutdown)
            );
            Ok(0)
        })
        .unwrap();
    waiting(&s, 1);
    k.spawn(move |c| {
        assert!(matches!(
            c.services().join(first, None),
            Ok(0) | Err(Error::Shutdown)
        ));
        Ok(0)
    })
    .unwrap();
    waiting(&s, 2);
    k.shutdown(LIMIT).unwrap();
    drop(k);
    let state = s.0.state.lock().unwrap();
    assert!(state.events.is_empty() && state.workers.is_empty() && state.files.is_empty());
}
fn waiting(s: &Services, count: usize) {
    let deadline = Instant::now() + LIMIT;
    let mut state = s.0.state.lock().unwrap();
    while state.waiters < count {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("waiter did not register");
        state = s.0.changed.wait_timeout(state, remaining).unwrap().0;
    }
}

#[test]
fn event_reset_signal_and_close_semantics() {
    let k = Kernel::new(true);
    let s = k.services();
    let auto = s.event(Reset::Auto, true).unwrap();
    s.wait_event(auto, Some(Duration::ZERO), None).unwrap();
    assert_eq!(
        s.wait_event(auto, Some(Duration::ZERO), None),
        Err(Error::Timeout)
    );
    let manual = s.event(Reset::Manual, false).unwrap();
    let (tx, rx) = mpsc::channel();
    let workers: Vec<_> = (0..3)
        .map(|_| {
            let tx = tx.clone();
            k.spawn(move |c| {
                let result = c.services().wait_event(manual, None, None);
                tx.send(result).unwrap();
                Ok(0)
            })
            .unwrap()
        })
        .collect();
    waiting(&s, 3);
    s.signal(manual).unwrap();
    for _ in 0..3 {
        assert_eq!(rx.recv_timeout(LIMIT).unwrap(), Ok(()));
    }
    for w in workers {
        s.join(w, None).unwrap();
    }
    s.wait_event(manual, Some(Duration::ZERO), None).unwrap();
    s.reset(manual).unwrap();
    let w = k
        .spawn(move |c| {
            assert_eq!(
                c.services().wait_event(manual, None, None),
                Err(Error::Closed)
            );
            Ok(0)
        })
        .unwrap();
    waiting(&s, 1);
    s.close_event(manual).unwrap();
    s.join(w, None).unwrap();
    assert_eq!(s.signal(manual), Err(Error::InvalidHandle));
    assert_ne!(s.event(Reset::Manual, false).unwrap(), manual);
    k.shutdown(LIMIT).unwrap();
    k.shutdown(LIMIT).unwrap();
}

#[test]
fn auto_reset_releases_only_one_waiter_per_signal() {
    let k = Kernel::new(true);
    let s = k.services();
    let event = s.event(Reset::Auto, false).unwrap();
    let (tx, rx) = mpsc::channel();
    for _ in 0..2 {
        let tx = tx.clone();
        k.spawn(move |c| {
            c.services().wait_event(event, None, None)?;
            tx.send(()).unwrap();
            Ok(0)
        })
        .unwrap();
    }
    waiting(&s, 2);
    s.signal(event).unwrap();
    rx.recv_timeout(LIMIT).unwrap();
    waiting(&s, 1);
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    s.signal(event).unwrap();
    rx.recv_timeout(LIMIT).unwrap();
    k.shutdown(LIMIT).unwrap();
}

#[test]
fn absolute_deadlines_cancellation_and_terminal_priority() {
    let k = Kernel::new(true);
    let s = k.services();
    let event = s.event(Reset::Manual, false).unwrap();
    let token = s.cancel_token().unwrap();
    let deadline = Duration::from_secs(10);
    let w = k
        .spawn(move |c| {
            assert_eq!(
                c.services().wait_event(event, Some(deadline), None),
                Err(Error::Timeout)
            );
            Ok(0)
        })
        .unwrap();
    waiting(&s, 1);
    // Spurious notification does not consume/restart the absolute deadline.
    s.0.wake.notify_all();
    s.advance(deadline).unwrap();
    s.join(w, None).unwrap();
    let w = k
        .spawn(move |c| {
            assert_eq!(
                c.services().sleep_until(Duration::MAX, Some(token)),
                Err(Error::Cancelled)
            );
            Ok(0)
        })
        .unwrap();
    waiting(&s, 1);
    s.cancel(token).unwrap();
    s.join(w, None).unwrap();
    s.signal(event).unwrap();
    assert_eq!(
        s.wait_event(event, Some(Duration::ZERO), Some(token)),
        Err(Error::Cancelled)
    );
    assert_eq!(s.deadline_after(Duration::MAX), Err(Error::Overflow));
    let closed = s.cancel_token().unwrap();
    s.close_cancel(closed).unwrap();
    assert_eq!(
        s.sleep_until(Duration::ZERO, Some(closed)),
        Err(Error::InvalidHandle)
    );
    k.shutdown(LIMIT).unwrap();
    assert_eq!(
        s.sleep_until(Duration::ZERO, Some(token)),
        Err(Error::Shutdown)
    );
}

#[test]
fn shutdown_wakes_waiters_and_timeout_retains_workers() {
    let k = Kernel::new(true);
    let s = k.services();
    let event = s.event(Reset::Auto, false).unwrap();
    k.spawn(move |c| {
        assert_eq!(
            c.services().wait_event(event, None, None),
            Err(Error::Shutdown)
        );
        Ok(0)
    })
    .unwrap();
    waiting(&s, 1);
    k.shutdown(LIMIT).unwrap();
    assert!(s.0.state.lock().unwrap().workers.is_empty());

    let k = Kernel::new(true);
    let (ready, received) = mpsc::channel();
    let (release, released) = mpsc::channel();
    k.spawn(move |_| {
        ready.send(()).unwrap();
        released.recv().unwrap();
        Ok(1)
    })
    .unwrap();
    received.recv_timeout(LIMIT).unwrap();
    assert_eq!(k.shutdown(Duration::ZERO), Err(Error::Timeout));
    assert_eq!(k.services().0.state.lock().unwrap().workers.len(), 1);
    release.send(()).unwrap();
    k.shutdown(LIMIT).unwrap();
}

#[test]
fn mutex_ownership_contention_recursion_and_owner_death() {
    let k = Kernel::new(true);
    let s = k.services();
    let mutex = s.mutex().unwrap();
    let (ready, received) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let owner = k
        .spawn(move |c| {
            c.mutex_lock(mutex, None, None)?;
            assert_eq!(c.mutex_lock(mutex, None, None), Err(Error::RecursiveLock));
            ready.send(()).unwrap();
            released.recv().unwrap();
            c.mutex_unlock(mutex)?;
            Ok(1)
        })
        .unwrap();
    received.recv_timeout(LIMIT).unwrap();
    assert_eq!(s.close_mutex(mutex), Err(Error::Busy));
    let contender = k
        .spawn(move |c| {
            assert_eq!(c.mutex_unlock(mutex), Err(Error::NotOwner));
            assert_eq!(
                c.mutex_lock(mutex, Some(Duration::ZERO), None),
                Err(Error::Timeout)
            );
            c.mutex_lock(mutex, None, None)?;
            // Exiting without unlocking marks the object permanently owner-dead.
            Ok(2)
        })
        .unwrap();
    waiting(&s, 1);
    release.send(()).unwrap();
    assert_eq!(s.join(owner, None), Ok(1));
    assert_eq!(s.join(contender, None), Ok(2));
    let w = k
        .spawn(move |c| {
            assert_eq!(c.mutex_lock(mutex, None, None), Err(Error::OwnerDied));
            Ok(0)
        })
        .unwrap();
    s.join(w, None).unwrap();
    s.close_mutex(mutex).unwrap();
}

#[test]
fn tls_isolation_key_destruction_join_and_panic() {
    let k = Kernel::new(true);
    let s = k.services();
    let key = s.tls_key().unwrap();
    let event = s.event(Reset::Manual, false).unwrap();
    let (ready, received) = mpsc::channel();
    let mut workers = Vec::new();
    for value in [7, 9] {
        let ready = ready.clone();
        workers.push(
            k.spawn(move |c| {
                assert_eq!(c.tls_get(key)?, None);
                c.tls_set(key, value)?;
                assert_eq!(c.tls_get(key)?, Some(value));
                assert_eq!(c.services().join(c.id(), None), Err(Error::SelfJoin));
                ready.send(()).unwrap();
                c.services().wait_event(event, None, None)?;
                assert_eq!(c.tls_get(key), Err(Error::InvalidHandle));
                Ok(value)
            })
            .unwrap(),
        );
    }
    for _ in 0..2 {
        received.recv_timeout(LIMIT).unwrap();
    }
    s.free_tls_key(key).unwrap();
    assert_ne!(s.tls_key().unwrap(), key);
    s.signal(event).unwrap();
    for (w, value) in workers.into_iter().zip([7, 9]) {
        assert_eq!(s.join(w, None), Ok(value));
        assert_eq!(s.join(w, None), Err(Error::InvalidHandle));
    }
    let w = k.spawn(|_| panic!("synthetic failure")).unwrap();
    assert_eq!(s.join(w, None), Err(Error::ThreadPanicked));
    assert_eq!(lookup_import("unsupported"), Err(Error::UnsupportedService));
}

#[test]
fn real_clock_and_cross_instance_handles() {
    let k = Kernel::default();
    let s = k.services();
    let start = s.now().unwrap();
    let deadline = s.deadline_after(Duration::from_millis(1)).unwrap();
    s.sleep_until(deadline, None).unwrap();
    assert!(s.now().unwrap() >= deadline && deadline >= start);
    assert_eq!(s.advance(Duration::ZERO), Err(Error::UnsupportedService));
    let other = Kernel::default();
    let event = s.event(Reset::Auto, false).unwrap();
    assert_eq!(other.services().signal(event), Err(Error::InvalidHandle));
}

#[test]
fn poisoned_service_returns_error() {
    let k = Kernel::default();
    let s = k.services();
    let other = s.clone();
    let _ = thread::spawn(move || {
        let _guard = other.0.state.lock().unwrap();
        panic!("injected poison");
    })
    .join();
    assert_eq!(s.event(Reset::Auto, false), Err(Error::Poisoned));
}
