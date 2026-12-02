use super::*;
use std::sync::mpsc;

const LIMIT: Duration = Duration::from_secs(5);

thread_local! {
    pub static FAIL_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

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
    while state.waits.blocked.len() < count {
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
    s.0.state.lock().unwrap().waits.wake_everyone();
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
    // This crate doesn't provide memory, so it must not claim to.
    assert_eq!(lookup_import("nw.memory"), Err(Error::UnsupportedService));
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

#[test]
fn wakeups_reach_only_their_target() {
    let k = Kernel::new(true);
    let s = k.services();
    let quiet = s.event(Reset::Manual, false).unwrap();
    let quiet_key = WaitKey::Event(quiet);
    for _ in 0..4 {
        k.spawn(move |c| {
            assert_eq!(
                c.services().wait_event(quiet, None, None),
                Err(Error::Shutdown)
            );
            Ok(0)
        })
        .unwrap();
    }
    waiting(&s, 4);
    // An event, a cancellation, a manual deadline and worker exits.
    let event = s.event(Reset::Auto, false).unwrap();
    let token = s.cancel_token().unwrap();
    let deadline = Duration::from_secs(1);
    let workers = [
        k.spawn(move |c| c.services().wait_event(event, None, None).map(|()| 1)),
        k.spawn(move |c| {
            let result = c.services().sleep_until(Duration::MAX, Some(token));
            assert_eq!(result, Err(Error::Cancelled));
            Ok(2)
        }),
        k.spawn(move |c| c.services().sleep_until(deadline, None).map(|()| 3)),
    ];
    waiting(&s, 7);
    s.signal(event).unwrap();
    s.cancel(token).unwrap();
    s.advance(deadline).unwrap();
    for (worker, value) in workers.into_iter().zip(1..) {
        assert_eq!(s.join(worker.unwrap(), None), Ok(value));
    }

    {
        // Threads can also wake by themselves, and then wait again with a new
        // ID. So check every signal that was sent, not which threads woke.
        let state = s.0.state.lock().unwrap();
        let signalled = |key| {
            let mut ids = state.waits.notified.iter();
            ids.any(|id| state.waits.history[id].contains(&Some(key)))
        };
        assert!(!signalled(quiet_key));
        assert!(signalled(WaitKey::Event(event)));
        assert!(signalled(WaitKey::Cancel(token)));
    }
    k.shutdown(LIMIT).unwrap();
    let state = s.0.state.lock().unwrap();
    assert!(state.waits.blocked.is_empty() && state.waits.keys.is_empty());
}

#[test]
fn abandoned_wakeups_pass_to_the_next_waiter() {
    let k = Kernel::new(true);
    let s = k.services();
    let event = s.event(Reset::Auto, false).unwrap();
    let mutex = s.mutex().unwrap();
    let token = s.cancel_token().unwrap();
    let wait = move |c: &ThreadContext, on_mutex: bool, cancel| {
        if on_mutex {
            c.mutex_lock(mutex, None, cancel)?;
            c.mutex_unlock(mutex)
        } else {
            c.services().wait_event(event, None, cancel)
        }
    };
    for (on_mutex, key) in [
        (false, WaitKey::Event(event)),
        (true, WaitKey::Mutex(mutex)),
    ] {
        // Keep the mutex locked until both threads are waiting.
        recover(&s.0.state).cancelled.insert(token, false);
        recover(&s.0.state).mutexes.get_mut(&mutex).unwrap().owner = Some(ThreadHandle(0));
        let first = k
            .spawn(move |c| {
                assert_eq!(wait(&c, on_mutex, Some(token)), Err(Error::Cancelled));
                Ok(1)
            })
            .unwrap();
        waiting(&s, 1);
        let second = k
            .spawn(move |c| wait(&c, on_mutex, None).map(|()| 2))
            .unwrap();
        waiting(&s, 2);
        {
            // Wake the first thread, but cancel it before it can run.
            let mut state = s.0.state.lock().unwrap();
            state.events.get_mut(&event).unwrap().signaled = true;
            state.mutexes.get_mut(&mutex).unwrap().owner = None;
            assert!(state.waits.wake_one(key));
            state.cancelled.insert(token, true);
        }
        assert_eq!(s.join(first, None), Ok(1));
        // Without the hand-over, nothing would wake the second thread. Limit the
        // wait in real time, as the service clock is manual.
        let limit = Instant::now() + LIMIT;
        while s.thread_state(second) != Ok(ThreadState::Exited) {
            assert!(Instant::now() < limit, "wake-up was lost");
            thread::yield_now();
        }
        assert_eq!(s.join(second, None), Ok(2));
    }
    k.shutdown(LIMIT).unwrap();
}

#[test]
fn workers_can_spawn_until_shutdown_starts() {
    let k = Kernel::new(true);
    let s = k.services();
    let key = s.tls_key().unwrap();
    let parent = k
        .spawn(move |c| {
            c.tls_set(key, 1)?;
            let child = c.spawn(move |c| {
                assert_eq!(c.tls_get(key)?, None);
                Ok(5)
            })?;
            Ok(c.services().join(child, None)? + c.tls_get(key)?.unwrap_or(0))
        })
        .unwrap();
    assert_eq!(s.join(parent, None), Ok(6));

    let (ready, received) = mpsc::channel();
    let (send, results) = mpsc::channel();
    let gate = s.event(Reset::Manual, false).unwrap();
    k.spawn(move |c| {
        ready.send(()).unwrap();
        assert_eq!(
            c.services().wait_event(gate, None, None),
            Err(Error::Shutdown)
        );
        send.send(c.spawn(|_| Ok(0)).err()).unwrap();
        Ok(0)
    })
    .unwrap();
    received.recv_timeout(LIMIT).unwrap();
    k.shutdown(LIMIT).unwrap();
    assert_eq!(results.recv_timeout(LIMIT), Ok(Some(Error::Shutdown)));
}

#[test]
fn exited_workers_stay_joinable_while_the_kernel_drops() {
    let k = Kernel::new(true);
    let s = k.services();
    let gate = s.event(Reset::Manual, false).unwrap();
    let finished = k.spawn(|_| Ok(7)).unwrap();
    let limit = Instant::now() + LIMIT;
    while s.thread_state(finished) != Ok(ThreadState::Exited) {
        assert!(Instant::now() < limit);
        thread::yield_now();
    }
    let (send, results) = mpsc::channel();
    k.spawn(move |c| {
        let _ = c.services().wait_event(gate, None, None);
        send.send(c.services().join(finished, None)).unwrap();
        Ok(0)
    })
    .unwrap();
    waiting(&s, 1);
    drop(k);
    assert_eq!(results.recv_timeout(LIMIT), Ok(Ok(7)));
}

#[test]
fn panicking_payload_drop_still_records_the_exit() {
    struct Bomb;
    impl Drop for Bomb {
        fn drop(&mut self) {
            panic!("payload drop");
        }
    }
    let k = Kernel::default();
    let s = k.services();
    let mutex = s.mutex().unwrap();
    let worker = k
        .spawn(move |c| {
            c.mutex_lock(mutex, None, None)?;
            std::panic::panic_any(Bomb)
        })
        .unwrap();
    let deadline = s.deadline_after(LIMIT).unwrap();
    assert_eq!(s.join(worker, Some(deadline)), Err(Error::ThreadPanicked));
    let next = k
        .spawn(move |c| c.mutex_lock(mutex, None, None).map(|()| 0))
        .unwrap();
    assert_eq!(s.join(next, Some(deadline)), Err(Error::OwnerDied));
    k.shutdown(LIMIT).unwrap();
}

#[test]
fn a_task_that_cannot_start_is_dropped_outside_the_lock() {
    struct Closer(Services, EventHandle, mpsc::Sender<Result<(), Error>>);
    impl Drop for Closer {
        fn drop(&mut self) {
            // This needs the kernel lock, so it must not be held here. Report
            // that as an error instead of deadlocking the test.
            let free = self.0.0.state.try_lock().is_ok();
            let result = if free {
                self.0.close_event(self.1)
            } else {
                Err(Error::Busy)
            };
            self.2.send(result).unwrap();
        }
    }
    let k = Kernel::new(true);
    let s = k.services();
    let event = s.event(Reset::Manual, false).unwrap();
    let (send, dropped) = mpsc::channel();
    let closer = Closer(s.clone(), event, send);
    FAIL_SPAWN.set(true);
    let result = k.spawn(move |_| {
        let _closer = &closer;
        Ok(0)
    });
    FAIL_SPAWN.set(false);
    assert!(matches!(result, Err(Error::Host(_))));
    assert_eq!(dropped.recv_timeout(LIMIT), Ok(Ok(())));
    assert_eq!(s.signal(event), Err(Error::InvalidHandle));

    // Nothing is left behind, so new workers and shutdown still work.
    assert_eq!(s.0.state.lock().unwrap().running, 0);
    let worker = k.spawn(|_| Ok(3)).unwrap();
    assert_eq!(s.join(worker, None), Ok(3));
    k.shutdown(LIMIT).unwrap();
}

#[test]
fn joins_after_shutdown_removed_the_worker_return_shutdown() {
    let k = Kernel::new(true);
    let s = k.services();
    let worker = k.spawn(|_| Ok(7)).unwrap();
    // A handle that was never valid is different until shutdown starts.
    assert_eq!(s.join(ThreadHandle(0), None), Err(Error::InvalidHandle));
    k.shutdown(LIMIT).unwrap();
    assert_eq!(s.join(worker, None), Err(Error::Shutdown));
}

#[test]
fn tls_values_are_indexed_by_key_until_exit_or_key_destruction() {
    let k = Kernel::new(true);
    let s = k.services();
    let keys = [(); 3].map(|()| s.tls_key().unwrap());
    let [both, one, unused] = keys;
    let (ready, set) = mpsc::channel();
    let mut workers = Vec::new();
    for index in 0..4 {
        let ready = ready.clone();
        let (resume, wait) = mpsc::channel::<()>();
        let worker = k
            .spawn(move |c| {
                if index < 2 {
                    c.tls_set(both, index)?;
                    c.tls_set(both, index + 10)?;
                }
                if index == 1 {
                    c.tls_set(one, 7)?;
                }
                ready.send(()).unwrap();
                wait.recv().unwrap();
                assert_eq!(c.tls_get(both), Err(Error::InvalidHandle));
                c.tls_get(one).map(|value| value.unwrap_or(0))
            })
            .unwrap();
        workers.push((worker, resume));
    }
    for _ in 0..4 {
        set.recv_timeout(LIMIT).unwrap();
    }
    // Freeing a key visits exactly the threads in its map.
    let sizes = || {
        let state = s.0.state.lock().unwrap();
        let values = keys.map(|key| state.keys.get(&key).map(|values| values.len()));
        let held: usize = state.workers.values().map(|w| w.tls.len()).sum();
        (values, held)
    };
    assert_eq!(sizes(), ([Some(2), Some(1), Some(0)], 3));
    s.free_tls_key(both).unwrap();
    assert_eq!(sizes(), ([None, Some(1), Some(0)], 1));
    s.free_tls_key(unused).unwrap();
    for (index, (worker, resume)) in workers.into_iter().enumerate() {
        resume.send(()).unwrap();
        let expected = if index == 1 { 7 } else { 0 };
        assert_eq!(s.join(worker, None), Ok(expected));
    }
    assert_eq!(sizes(), ([None, Some(0), None], 0));
}
