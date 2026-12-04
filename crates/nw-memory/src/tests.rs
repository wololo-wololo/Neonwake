use super::*;
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
fn range() -> ByteRange {
    ByteRange::new(GuestVa(0), 8).unwrap()
}

#[test]
fn publication_near_address_limit_uses_relative_offset_without_overflow() {
    let m = Memory::with_backend(32, Backend::Model);
    let id = m.allocate(32).unwrap();
    let r = ByteRange::new(GuestVa(u64::MAX - 8), 8).unwrap();
    let map = m.map(r, id, 16, Protection::ReadWrite).unwrap();
    let mut done = m.begin_publication(map, r, 0).unwrap().submit().unwrap();
    done.publish(&[3; 8]).unwrap();
    let mut out = [0; 8];
    m.read_exact(r.start(), &mut out).unwrap();
    assert_eq!(out, [3; 8]);
}

#[test]
fn ranged_publication_preserves_holes_and_excludes_all_aliases() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(32, backend);
        let b = m.allocate(32).unwrap();
        let r = |start, len| ByteRange::new(GuestVa(start), len).unwrap();
        let a = m.map(r(0, 32), b, 0, Protection::ReadWrite).unwrap();
        let alias = m.map(r(128, 16), b, 8, Protection::ReadWrite).unwrap();
        m.write_exact(GuestVa(0), &[0x55; 32]).unwrap();
        let lease = m.try_lease_read(a).unwrap();
        assert_eq!(lease.backing_offset(), 0);
        let (_, version) = lease.backing_version().unwrap();
        assert!(matches!(
            m.begin_publication(a, r(0, 4), version),
            Err(Error::Busy)
        ));
        drop(lease);
        assert!(matches!(
            m.begin_publication_ranges(&[(a, r(4, 8)), (alias, r(128, 4))], version),
            Err(Error::Overlap)
        ));
        assert_eq!(m.pending_operations(), Ok(0));
        let mut token = m
            .begin_publication_ranges(&[(a, r(0, 4)), (alias, r(132, 4))], version)
            .unwrap()
            .submit()
            .unwrap();
        assert_eq!(m.unmap(alias), Err(Error::Busy));
        assert!(matches!(m.try_lease_read(a), Err(Error::Busy)));
        assert_eq!(
            token.publish_ranges(&[&[1; 4], &[2; 3]]),
            Err(Error::OutOfBounds)
        );
        assert_eq!(m.pending_operations(), Ok(1));
        token.publish_ranges(&[&[1; 4], &[2; 4]]).unwrap();
        assert_eq!(
            token.publish_ranges(&[&[1; 4], &[2; 4]]),
            Err(Error::InvalidOperation)
        );
        let lease = m.try_lease_read(a).unwrap();
        assert_eq!(lease.backing_version().unwrap().1, version + 1);
        let mut bytes = [0; 32];
        lease.read(GuestVa(0), &mut bytes).unwrap();
        let mut expected = [0x55; 32];
        expected[..4].fill(1);
        expected[12..16].fill(2);
        assert_eq!(bytes, expected);
    }
}

#[test]
fn ranged_publication_rejects_stale_permission_capacity_and_version() {
    let m = Memory::new(16);
    let b = m.allocate(16).unwrap();
    let a = m.map(range(), b, 0, Protection::ReadWrite).unwrap();
    assert!(matches!(
        m.begin_publication_ranges(&[], 0),
        Err(Error::Capacity)
    ));
    assert!(matches!(
        m.begin_publication_ranges(&[(a, range()); 65], 0),
        Err(Error::Capacity)
    ));
    m.lease(a).unwrap().write(GuestVa(0), &[7]).unwrap();
    assert!(matches!(
        m.begin_publication(a, range(), 0),
        Err(Error::Conflict)
    ));
    m.protect(a, Protection::Read).unwrap();
    assert!(matches!(
        m.begin_publication(a, range(), 1),
        Err(Error::Permission)
    ));
    m.unmap(a).unwrap();
    assert!(matches!(
        m.begin_publication(a, range(), 1),
        Err(Error::StaleMapping)
    ));
    assert_eq!(m.pending_operations(), Ok(0));
}

#[test]
fn host_failures_restore_capacity_mapping_reservations_and_permissions() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(8, backend);
        storage::FAIL.set("allocate");
        assert_eq!(m.allocate(8), Err(Error::Host(-123)));
        assert_eq!(m.allocated_bytes(), Ok(0));
        storage::FAIL.set("");
        let b = m.allocate(8).unwrap();
        storage::FAIL.set("map");
        assert_eq!(
            m.map(range(), b, 0, Protection::ReadWrite),
            Err(Error::Host(-123))
        );
        assert_eq!(m.resolve(range()), Err(Error::OutOfBounds));
        storage::FAIL.set("");
        let view = m.map(range(), b, 0, Protection::ReadWrite).unwrap();
        storage::FAIL.set("protect");
        assert_eq!(m.protect(view, Protection::None), Err(Error::Host(-123)));
        m.lease(view).unwrap().write(GuestVa(0), &[1]).unwrap();
        storage::FAIL.set("");
        m.unmap(view).unwrap();
        m.free(b).unwrap();
        m.shutdown().unwrap();
        assert_eq!(m.allocated_bytes(), Ok(0));
    }
}

/// Returns the locked state once `count` threads are waiting for a lease.
fn wait_for_waiters(backing: &Backing, count: usize) -> std::sync::MutexGuard<'_, Access> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut a = backing.access.lock().unwrap();
    while a.waiting_readers + a.waiting_writers != count {
        let left = deadline.checked_duration_since(Instant::now());
        let left = left.expect("waiter missing");
        a = backing.registered.wait_timeout(a, left).unwrap().0;
    }
    a
}

#[test]
fn shutdown_cannot_lose_wakeup_between_predicate_and_wait() {
    let m = Memory::new(8);
    let b = m.allocate(8).unwrap();
    let view = m.map(range(), b, 0, Protection::ReadWrite).unwrap();
    let held = m.lease(view).unwrap();
    let entry = Memory::entry(&m.0.space.lock().unwrap(), view).unwrap();
    let other = m.clone();
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        tx.send(other.lease(view).err()).unwrap();
    });
    drop(wait_for_waiters(&entry.backing, 1));
    assert_eq!(m.shutdown(), Err(Error::Busy));
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Some(Error::Shutdown)
    );
    drop(held);
    worker.join().unwrap();
    m.shutdown().unwrap();
}

#[test]
fn poisoned_metadata_and_version_overflow_are_explicit() {
    let m = Memory::new(8);
    let b = m.allocate(8).unwrap();
    let view = m.map(range(), b, 0, Protection::ReadWrite).unwrap();
    let entry = Memory::entry(&m.0.space.lock().unwrap(), view).unwrap();
    entry.backing.access.lock().unwrap().version = u64::MAX;
    assert_eq!(
        m.lease(view).unwrap().write(GuestVa(0), &[9]),
        Err(Error::Overflow)
    );
    assert_eq!(m.write_exact(GuestVa(0), &[9]), Err(Error::Overflow));
    let mut bytes = [9; 8];
    m.read_exact(GuestVa(0), &mut bytes).unwrap();
    assert_eq!(bytes, [0; 8]);
    let other = m.clone();
    let _ = std::thread::spawn(move || {
        let _guard = other.0.space.lock().unwrap();
        panic!("injected poison");
    })
    .join();
    assert_eq!(m.allocate(1), Err(Error::Poisoned));
}

#[test]
fn publication_rechecks_protection_after_a_concurrent_change() {
    // The change is on the first part, or on another alias of the same backing.
    for (backend, changed) in [
        (Backend::Model, 0),
        (Backend::Host, 0),
        (Backend::Model, 1),
        (Backend::Host, 1),
    ] {
        let m = Memory::with_backend(8, backend);
        let b = m.allocate(8).unwrap();
        let view = m.map(range(), b, 0, Protection::ReadWrite).unwrap();
        let alias_range = ByteRange::new(GuestVa(64), 8).unwrap();
        let alias = m.map(alias_range, b, 0, Protection::ReadWrite).unwrap();
        let parts = [
            (view, ByteRange::new(GuestVa(0), 4).unwrap()),
            (alias, ByteRange::new(GuestVa(68), 4).unwrap()),
        ];
        let entry = Memory::entry(&m.0.space.lock().unwrap(), parts[changed].0).unwrap();
        // Stop the publication at the backing lock, then finish a protection
        // change before it continues.
        let access = entry.backing.access.lock().unwrap();
        let other = m.clone();
        let (started, running) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            other.begin_publication_ranges(&parts, 0).err()
        });
        running.recv_timeout(Duration::from_secs(5)).unwrap();
        // The worker keeps the address-space lock while it waits.
        let deadline = Instant::now() + Duration::from_secs(5);
        while m.0.space.try_lock().is_ok() {
            assert!(Instant::now() < deadline, "publication did not start");
            std::thread::yield_now();
        }
        // Let incorrect code read the old protection. Correct code can't fail
        // here, whatever the timing.
        std::thread::sleep(Duration::from_millis(50));
        entry
            .view
            .write()
            .unwrap()
            .protect(Protection::Read)
            .unwrap();
        entry
            .protection
            .store(Protection::Read as u8, Ordering::Release);
        drop(access);

        assert_eq!(worker.join().unwrap(), Some(Error::Permission));
        assert_eq!(m.pending_operations(), Ok(0));
        m.protect(parts[changed].0, Protection::ReadWrite).unwrap();
        drop(m.begin_publication_ranges(&parts, 0).unwrap());
    }
}

#[test]
fn exact_reads_share_backings_but_exclude_writes() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(8, backend);
        let b = m.allocate(8).unwrap();
        let view = m.map(range(), b, 0, Protection::ReadWrite).unwrap();
        let entry = Memory::entry(&m.0.space.lock().unwrap(), view).unwrap();
        let mut bytes = [1; 8];

        let reading = m.lease_read(view).unwrap();
        m.read_exact(GuestVa(0), &mut bytes).unwrap();
        assert_eq!(bytes, [0; 8]);
        assert_eq!(m.write_exact(GuestVa(0), &[9]), Err(Error::Busy));
        // The exact read released only its own reservation.
        assert_eq!(entry.backing.access.lock().unwrap().readers, 1);
        drop(reading);

        let writing = m.lease(view).unwrap();
        assert_eq!(m.read_exact(GuestVa(0), &mut bytes), Err(Error::Busy));
        drop(writing);
        m.write_exact(GuestVa(0), &[9]).unwrap();

        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..100 {
                        m.read_exact(GuestVa(0), &mut [0; 8]).unwrap();
                    }
                });
            }
        });
        assert!(!entry.backing.access.lock().unwrap().busy());
    }
}

#[test]
fn small_aliases_use_small_views_and_keep_backing_offsets() {
    let size = 16 << 20;
    let offset = (size - 9) as u64;
    let target = ByteRange::new(GuestVa(0x1000), 8).unwrap();
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(size, backend);
        let b = m.allocate(size).unwrap();
        m.map(target, b, offset, Protection::ReadWrite).unwrap();
        // Windows maps 64 KiB steps; every host uses far less than the backing.
        assert!(m.stats().unwrap().mapped_view_bytes <= 256 << 10);

        m.write_exact(GuestVa(0x1002), &[1, 2, 3]).unwrap();
        let start = offset as usize + 2;
        let whole = ByteRange::new(GuestVa(0x1000_0000), size as u64).unwrap();
        m.map(whole, b, 0, Protection::Read).unwrap();
        let mut bytes = [0; 3];
        m.read_exact(GuestVa(0x1000_0000 + start as u64), &mut bytes)
            .unwrap();
        assert_eq!(bytes, [1, 2, 3]);
    }
}

#[test]
fn a_failed_protection_change_is_never_treated_as_accessible() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(8, backend);
        let b = m.allocate(8).unwrap();
        let view = m.map(range(), b, 0, Protection::ReadWrite).unwrap();
        storage::FAIL.set("protect_call");
        assert_eq!(m.protect(view, Protection::Read), Err(Error::Host(-124)));
        storage::FAIL.set("");

        // Every path must reject it, including a publication that could never
        // be published.
        assert_eq!(m.read_exact(GuestVa(0), &mut [0]), Err(Error::Permission));
        assert_eq!(m.write_exact(GuestVa(0), &[1]), Err(Error::Permission));
        let lease = m.lease(view).unwrap();
        assert_eq!(lease.read(GuestVa(0), &mut [0]), Err(Error::Permission));
        drop(lease);
        let publication = m.begin_publication(view, range(), 0);
        assert_eq!(publication.err(), Some(Error::Permission));

        // A later successful change restores access.
        m.protect(view, Protection::ReadWrite).unwrap();
        m.write_exact(GuestVa(0), &[1]).unwrap();
        m.unmap(view).unwrap();
        m.shutdown().unwrap();
    }
}

#[test]
fn a_queue_of_writers_gets_one_wake_up_per_release() {
    let m = Memory::with_backend(8, Backend::Model);
    let b = m.allocate(8).unwrap();
    let view = m.map(range(), b, 0, Protection::ReadWrite).unwrap();
    let entry = Memory::entry(&m.0.space.lock().unwrap(), view).unwrap();
    let held = m.lease(view).unwrap();
    let count = 32;
    let (done, result) = mpsc::channel();
    for _ in 0..count {
        let (m, done) = (m.clone(), done.clone());
        std::thread::spawn(move || {
            let lease = m.lease(view).unwrap();
            std::thread::sleep(Duration::from_millis(1));
            drop(lease);
            done.send(()).unwrap();
        });
    }
    assert_eq!(wait_for_waiters(&entry.backing, count).notified, 0);
    drop(held);
    for _ in 0..count {
        result.recv_timeout(Duration::from_secs(10)).unwrap();
    }
    // Each of the count + 1 releases can wake one thread. Usually the last one
    // has nobody left to wake, but a thread that wakes by itself can take a
    // lease first, so that one release more has a waiter.
    let a = entry.backing.access.lock().unwrap();
    assert!((1..=count + 1).contains(&a.notified), "{}", a.notified);
    // Nothing here needs to wake every thread. Counting how often threads
    // woke would be unreliable: on Windows, they can wake by themselves
    // thousands of times in one run.
    assert_eq!(entry.backing.broadcasts.load(Ordering::Relaxed), 0);
}

#[test]
fn waiting_readers_join_each_other_and_then_writers_run() {
    let m = Memory::with_backend(8, Backend::Model);
    let b = m.allocate(8).unwrap();
    let view = m.map(range(), b, 0, Protection::ReadWrite).unwrap();
    let entry = Memory::entry(&m.0.space.lock().unwrap(), view).unwrap();
    let held = m.lease(view).unwrap();
    let (acquired, result) = mpsc::channel();
    let barrier = Arc::new(std::sync::Barrier::new(5));
    for _ in 0..4 {
        let (m, acquired, barrier) = (m.clone(), acquired.clone(), barrier.clone());
        std::thread::spawn(move || {
            let lease = m.lease_read(view).unwrap();
            acquired.send("reader").unwrap();
            barrier.wait();
            drop(lease);
        });
    }
    for _ in 0..2 {
        let (m, acquired) = (m.clone(), acquired.clone());
        std::thread::spawn(move || {
            let lease = m.lease(view).unwrap();
            acquired.send("writer").unwrap();
            drop(lease);
        });
    }
    drop(wait_for_waiters(&entry.backing, 6));
    drop(held);
    let mut readers = 0;
    let mut writers = 0;
    while readers < 4 {
        match result.recv_timeout(Duration::from_secs(10)).unwrap() {
            "reader" => readers += 1,
            // A writer can also wake by itself and get in first.
            _ => writers += 1,
        }
    }
    barrier.wait();
    for _ in writers..2 {
        let next = result.recv_timeout(Duration::from_secs(10));
        assert_eq!(next, Ok("writer"));
    }
}

#[test]
fn a_woken_thread_that_gives_up_passes_its_wake_up_on() {
    // With `stale`, some threads' mapping goes away. Otherwise, external work
    // starts before any woken thread can run.
    for stale in [true, false] {
        for read in [true, false] {
            let m = Memory::with_backend(8, Backend::Model);
            let b = m.allocate(8).unwrap();
            let view = m.map(range(), b, 0, Protection::ReadWrite).unwrap();
            let other = ByteRange::new(GuestVa(0x1000), 8).unwrap();
            let other = m.map(other, b, 0, Protection::ReadWrite).unwrap();
            let entry = Memory::entry(&m.0.space.lock().unwrap(), view).unwrap();
            std::mem::forget(m.lease(other).unwrap());
            let (done, result) = mpsc::channel();
            for mapping in [view, view, view, other] {
                let (m, done) = (m.clone(), done.clone());
                std::thread::spawn(move || {
                    let error = m.acquire(mapping, read, true).err();
                    done.send((mapping, error)).unwrap();
                });
            }
            let mut a = wait_for_waiters(&entry.backing, 4);
            a.writer = false;
            if stale {
                entry.active.store(false, Ordering::Release);
            } else {
                a.external = Some(1);
            }
            entry.backing.wake_next(&mut a);
            drop(a);
            for _ in 0..4 {
                let (mapping, error) = result.recv_timeout(Duration::from_secs(10)).unwrap();
                let expected = match (stale, mapping == view) {
                    (true, true) => Some(Error::StaleMapping),
                    (true, false) => None,
                    (false, _) => Some(Error::Busy),
                };
                assert_eq!(error, expected, "read: {read}");
            }
        }
    }
}

#[test]
fn mixed_access_never_loses_a_wake_up() {
    let m = Memory::with_backend(8, Backend::Model);
    let b = m.allocate(8).unwrap();
    let view = m.map(range(), b, 0, Protection::ReadWrite).unwrap();
    let entry = Memory::entry(&m.0.space.lock().unwrap(), view).unwrap();
    let (done, result) = mpsc::channel();
    for thread in 0..12 {
        let (m, done) = (m.clone(), done.clone());
        std::thread::spawn(move || {
            for round in 0..1500 {
                // Anything here can fail with `Busy`, but must not hang.
                match (thread + round) % 12 {
                    0 => drop(m.protect(view, Protection::ReadWrite)),
                    1 => drop(m.begin_publication(view, range(), 0)),
                    2 => drop(m.try_lease(view)),
                    3 => drop(m.read_exact(GuestVa(0), &mut [0; 8])),
                    4..=7 => drop(m.lease_read(view)),
                    _ => drop(m.lease(view)),
                }
            }
            done.send(()).unwrap();
        });
    }
    for _ in 0..12 {
        let finished = result.recv_timeout(Duration::from_secs(60));
        assert!(finished.is_ok(), "a thread is stuck");
    }
    let a = entry.backing.access.lock().unwrap();
    assert!(!a.busy());
    assert_eq!((a.waiting_readers, a.waiting_writers), (0, 0));
}

#[test]
fn a_read_does_not_wait_for_another_copy_through_the_same_view() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(8, backend);
        let b = m.allocate(8).unwrap();
        let view = m.map(range(), b, 0, Protection::ReadWrite).unwrap();
        let entry = Memory::entry(&m.0.space.lock().unwrap(), view).unwrap();
        let copying = entry.view.read().unwrap();
        let (done, result) = mpsc::channel();
        let other = m.clone();
        std::thread::spawn(move || {
            let lease = other.lease_read(view).unwrap();
            let lease_read = lease.read(GuestVa(0), &mut [0; 8]);
            let exact = other.read_exact(GuestVa(0), &mut [0; 8]);
            done.send((lease_read, exact)).unwrap();
        });
        let finished = result.recv_timeout(Duration::from_secs(10));
        assert_eq!(finished, Ok((Ok(()), Ok(()))));
        drop(copying);
    }
}

#[test]
fn exact_copies_keep_the_order_of_their_errors() {
    let m = Memory::with_backend(64, Backend::Model);
    let b = m.allocate(64).unwrap();
    let at = |start, size| ByteRange::new(GuestVa(start), size).unwrap();
    let read = |start, size: usize| m.read_exact(GuestVa(start), &mut vec![0; size]);
    let pending = |range| {
        let generation = MappingGeneration(fresh().unwrap());
        let slot = Slot::Pending(Mapping { range, generation });
        m.0.space.lock().unwrap().views.insert(range.start, slot);
    };
    m.map(at(0x100, 8), b, 0, Protection::ReadWrite).unwrap();
    m.map(at(0x108, 8), b, 8, Protection::Read).unwrap();
    m.map(at(0x118, 8), b, 16, Protection::ReadWrite).unwrap();
    pending(at(0x120, 8));
    pending(at(0x130, 8));

    assert_eq!(read(0x104, 12), Ok(()));
    assert_eq!(read(0xf8, 16), Err(Error::OutOfBounds));
    assert_eq!(read(0x110, 1), Err(Error::OutOfBounds));
    // A gap comes before the mapping after it, whatever its state.
    assert_eq!(read(0x108, 32), Err(Error::OutOfBounds));
    assert_eq!(read(0x118, 16), Err(Error::Busy));
    // The last mapping before these ranges is pending, though it ends first.
    assert_eq!(read(0x12c, 1), Err(Error::Busy));
    assert_eq!(read(0x140, 1), Err(Error::Busy));
    assert_eq!(
        m.write_exact(GuestVa(0x100), &[1; 16]),
        Err(Error::Permission)
    );
}

/// Two adjacent mappings of separate backings: [0x100, 0x110) and [0x110, 0x120).
fn two_mappings(backend: Backend, second: Protection) -> (Memory, Arc<Entry>, Arc<Entry>) {
    let m = Memory::with_backend(32, backend);
    let at = |start| ByteRange::new(GuestVa(start), 16).unwrap();
    let (a, b) = (m.allocate(16).unwrap(), m.allocate(16).unwrap());
    let first = m.map(at(0x100), a, 0, Protection::ReadWrite).unwrap();
    let second = m.map(at(0x110), b, 0, second).unwrap();
    let s = m.0.space.lock().unwrap();
    let entries = (
        Memory::entry(&s, first).unwrap(),
        Memory::entry(&s, second).unwrap(),
    );
    drop(s);
    (m, entries.0, entries.1)
}
fn version(e: &Entry) -> u64 {
    let a = e.backing.access.lock().unwrap();
    assert!(!a.busy(), "a copy kept its reservation");
    a.version
}

#[test]
fn exact_copies_switch_paths_exactly_at_mapping_ends() {
    for backend in [Backend::Model, Backend::Host] {
        let (m, a, b) = two_mappings(backend, Protection::Read);
        let mut bytes = [0; 8];
        // Ends exactly at the first mapping's end: one mapping.
        m.write_exact(GuestVa(0x108), &[1; 8]).unwrap();
        assert_eq!((version(&a), version(&b)), (1, 0));
        // Crossing by one byte reaches the read-only mapping and changes nothing.
        assert_eq!(
            m.write_exact(GuestVa(0x109), &[2; 8]),
            Err(Error::Permission)
        );
        assert_eq!((version(&a), version(&b)), (1, 0));
        m.read_exact(GuestVa(0x109), &mut bytes).unwrap();
        assert_eq!(bytes, [1, 1, 1, 1, 1, 1, 1, 0]);
        // Starts exactly at the second mapping, which allows reads only.
        m.read_exact(GuestVa(0x110), &mut bytes).unwrap();
        assert_eq!(m.write_exact(GuestVa(0x110), &[3]), Err(Error::Permission));
        assert_eq!(m.write_exact(GuestVa(0x10f), &[3]), Ok(()));
        // The last byte of the space, then one past it.
        m.read_exact(GuestVa(0x11f), &mut [0]).unwrap();
        let mut outside = [9; 2];
        assert_eq!(
            m.read_exact(GuestVa(0x11f), &mut outside),
            Err(Error::OutOfBounds)
        );
        assert_eq!(outside, [9; 2]);
        assert_eq!(
            m.read_exact(GuestVa(0xff), &mut [0]),
            Err(Error::OutOfBounds)
        );
        assert_eq!(
            m.read_exact(GuestVa(0x120), &mut [0]),
            Err(Error::OutOfBounds)
        );

        // A mapping without access fails on both paths; its neighbour still works.
        m.protect(a.mapping, Protection::None).unwrap();
        assert_eq!(
            m.read_exact(GuestVa(0x10f), &mut [0]),
            Err(Error::Permission)
        );
        assert_eq!(
            m.read_exact(GuestVa(0x10f), &mut [0; 2]),
            Err(Error::Permission)
        );
        m.read_exact(GuestVa(0x110), &mut [0; 16]).unwrap();
        m.protect(a.mapping, Protection::ReadWrite).unwrap();
        m.protect(b.mapping, Protection::ReadWrite).unwrap();
        // A crossing write advances each backing once; so does a single one.
        m.write_exact(GuestVa(0x10f), &[4, 5]).unwrap();
        assert_eq!((version(&a), version(&b)), (3, 1));
        m.write_exact(GuestVa(0x100), &[6; 16]).unwrap();
        assert_eq!((version(&a), version(&b)), (4, 1));
        let mut whole = [0; 32];
        m.read_exact(GuestVa(0x100), &mut whole).unwrap();
        assert_eq!(whole[15..18], [6, 5, 0]);
        assert_eq!((version(&a), version(&b)), (4, 1));
    }
}

#[test]
fn aliases_of_one_backing_reserve_and_version_it_once() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(16, backend);
        let b = m.allocate(16).unwrap();
        let at = |start| ByteRange::new(GuestVa(start), 8).unwrap();
        let first = m.map(at(0), b, 0, Protection::ReadWrite).unwrap();
        m.map(at(8), b, 8, Protection::ReadWrite).unwrap();
        let e = Memory::entry(&m.0.space.lock().unwrap(), first).unwrap();
        m.write_exact(GuestVa(4), &[7; 8]).unwrap();
        assert_eq!(version(&e), 1);
        let mut bytes = [0; 16];
        m.read_exact(GuestVa(0), &mut bytes).unwrap();
        assert_eq!(bytes[3..13], [0, 7, 7, 7, 7, 7, 7, 7, 7, 0]);
        assert_eq!(version(&e), 1);
    }
}

#[test]
fn exact_copies_are_busy_under_a_lease_held_by_another_thread() {
    for backend in [Backend::Model, Backend::Host] {
        for read_lease in [true, false] {
            let (m, a, b) = two_mappings(backend, Protection::ReadWrite);
            let (held, taken) = mpsc::channel();
            let (release, released) = mpsc::channel::<()>();
            let other = m.clone();
            let mapping = b.mapping;
            let owner = std::thread::spawn(move || {
                let lease = if read_lease {
                    other.lease_read(mapping)
                } else {
                    other.lease(mapping)
                };
                held.send(lease.is_ok()).unwrap();
                released.recv_timeout(Duration::from_secs(10)).unwrap();
            });
            assert_eq!(taken.recv_timeout(Duration::from_secs(10)), Ok(true));
            let mut bytes = [9; 2];
            // Within the leased mapping, then across into it.
            assert_eq!(m.write_exact(GuestVa(0x110), &[1]), Err(Error::Busy));
            assert_eq!(m.write_exact(GuestVa(0x10f), &[1; 2]), Err(Error::Busy));
            let reads = if read_lease { Ok(()) } else { Err(Error::Busy) };
            assert_eq!(m.read_exact(GuestVa(0x110), &mut bytes[..1]), reads);
            assert_eq!(m.read_exact(GuestVa(0x10f), &mut bytes), reads);
            if !read_lease {
                assert_eq!(bytes, [9; 2]);
            }
            // The other backing kept no reservation and was not written.
            assert_eq!(version(&a), 0);
            m.write_exact(GuestVa(0x10f), &[1]).unwrap();
            release.send(()).unwrap();
            owner.join().unwrap();
            assert_eq!((version(&a), version(&b)), (1, 0));
            m.write_exact(GuestVa(0x10f), &[1; 2]).unwrap();
            assert_eq!((version(&a), version(&b)), (2, 1));
        }
    }
}

#[test]
fn an_injected_copy_failure_releases_without_changing_versions() {
    for backend in [Backend::Model, Backend::Host] {
        let (m, a, b) = two_mappings(backend, Protection::ReadWrite);
        storage::FAIL.set("copy");
        let mut bytes = [9; 2];
        // One mapping, then two.
        for (address, size) in [(0x100, 1), (0x10f, 2)] {
            assert_eq!(
                m.write_exact(GuestVa(address), &[1; 2][..size]),
                Err(Error::Host(-123))
            );
            assert_eq!(
                m.read_exact(GuestVa(address), &mut bytes[..size]),
                Err(Error::Host(-123))
            );
            assert_eq!((version(&a), version(&b)), (0, 0));
        }
        storage::FAIL.set("");
        assert_eq!(bytes, [9; 2]);
        m.read_exact(GuestVa(0x10f), &mut bytes).unwrap();
        assert_eq!(bytes, [0; 2]);
        m.write_exact(GuestVa(0x100), &[1]).unwrap();
        m.write_exact(GuestVa(0x10f), &[1; 2]).unwrap();
        assert_eq!((version(&a), version(&b)), (2, 1));
    }
}

#[test]
fn concurrent_exact_copies_never_tear_and_count_every_write() {
    // Writers fill [0x100, 0x108) in the first mapping, or [0x108, 0x118)
    // across both, with one value. A copy that tore would mix values.
    const WITHIN: (u64, usize) = (0x100, 8);
    const ACROSS: (u64, usize) = (0x108, 16);
    for backend in [Backend::Model, Backend::Host] {
        let (m, a, b) = two_mappings(backend, Protection::ReadWrite);
        let (done, finished) = mpsc::channel();
        let (within, across) = std::thread::scope(|scope| {
            let writers: Vec<_> = (1..=4u8)
                .map(|value| {
                    let m = &m;
                    scope.spawn(move || {
                        let (start, len) = if value % 2 == 0 { WITHIN } else { ACROSS };
                        let mut written = 0;
                        for _ in 0..200 {
                            match m.write_exact(GuestVa(start), &vec![value; len]) {
                                Ok(()) => written += 1,
                                Err(e) => assert_eq!(e, Error::Busy),
                            }
                        }
                        (start, written)
                    })
                })
                .collect();
            for reader in 0..4 {
                let (m, done) = (&m, done.clone());
                scope.spawn(move || {
                    let (start, len) = [WITHIN, ACROSS, (0x100, 16)][reader % 3];
                    for _ in 0..200 {
                        let mut bytes = vec![0; len];
                        match m.read_exact(GuestVa(start), &mut bytes) {
                            // Only the whole first mapping holds two writes' bytes.
                            Ok(()) if start == 0x100 && len == 16 => {
                                for half in bytes.chunks(8) {
                                    assert!(half.iter().all(|&v| v == half[0]), "{bytes:?}");
                                }
                            }
                            Ok(()) => assert!(bytes.iter().all(|&v| v == bytes[0]), "{bytes:?}"),
                            Err(e) => assert_eq!(e, Error::Busy),
                        }
                    }
                    done.send(()).unwrap();
                });
            }
            for _ in 0..4 {
                finished.recv_timeout(Duration::from_secs(30)).unwrap();
            }
            writers.into_iter().map(|w| w.join().unwrap()).fold(
                (0, 0),
                |(within, across), (start, n)| {
                    if start == WITHIN.0 {
                        (within + n, across)
                    } else {
                        (within, across + n)
                    }
                },
            )
        });
        assert_eq!(version(&a), within + across);
        assert_eq!(version(&b), across);
    }
}

#[test]
fn exact_copies_check_permission_before_contention() {
    for backend in [Backend::Model, Backend::Host] {
        let (m, a, b) = two_mappings(backend, Protection::Read);
        m.protect(a.mapping, Protection::None).unwrap();
        // Leases don't check protection, so both backings can be busy here.
        let (_first, _second) = (m.lease(a.mapping).unwrap(), m.lease(b.mapping).unwrap());
        assert_eq!(m.write_exact(GuestVa(0x110), &[1]), Err(Error::Permission));
        assert_eq!(
            m.read_exact(GuestVa(0x100), &mut [0]),
            Err(Error::Permission)
        );
        assert_eq!(
            m.read_exact(GuestVa(0x10f), &mut [0; 2]),
            Err(Error::Permission)
        );
        assert_eq!(m.read_exact(GuestVa(0x110), &mut [0]), Err(Error::Busy));
    }
}

#[test]
fn a_copy_in_progress_excludes_conflicting_access() {
    for backend in [Backend::Model, Backend::Host] {
        for (write, address, size) in [
            (true, 0x100, 1),
            (false, 0x100, 1),
            (true, 0x10f, 2),
            (false, 0x10f, 2),
        ] {
            let (m, a, _) = two_mappings(backend, Protection::ReadWrite);
            // Holding the first view stops the copy after its reservation.
            let copying = a.view.write().unwrap();
            let (done, result) = mpsc::channel();
            let other = m.clone();
            let worker = std::thread::spawn(move || {
                let copied = if write {
                    other.write_exact(GuestVa(address), &[5; 2][..size])
                } else {
                    other.read_exact(GuestVa(address), &mut [0; 2][..size])
                };
                done.send(copied).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let access = a.backing.access.lock().unwrap();
                if access.writer || access.readers != 0 {
                    assert_eq!(
                        (access.writer, access.readers),
                        (write, usize::from(!write))
                    );
                    break;
                }
                drop(access);
                assert!(Instant::now() < deadline, "the copy never reserved");
                std::thread::yield_now();
            }
            assert_eq!(m.try_lease(a.mapping).err(), Some(Error::Busy));
            assert_eq!(m.try_lease_read(a.mapping).is_ok(), !write);
            assert_eq!(m.protect(a.mapping, Protection::Read), Err(Error::Busy));
            assert_eq!(m.unmap(a.mapping), Err(Error::Busy));
            drop(copying);
            assert_eq!(result.recv_timeout(Duration::from_secs(10)), Ok(Ok(())));
            worker.join().unwrap();
            assert_eq!(version(&a), u64::from(write));
        }
    }
}

#[test]
fn an_exact_read_passes_a_wake_up_on_to_waiting_readers() {
    for size in [1, 2] {
        let (m, a, _) = two_mappings(Backend::Model, Protection::ReadWrite);
        // A woken reader still counts as waiting until it locks the backing again.
        a.backing.access.lock().unwrap().waiting_readers = 1;
        m.read_exact(GuestVa(0x10f), &mut [0; 2][..size]).unwrap();
        let mut access = a.backing.access.lock().unwrap();
        // One when reserved, one more when released.
        assert_eq!(access.notified, 2);
        access.waiting_readers = 0;
    }
}

/// Runs `copy` on another thread, so that a deadlock fails instead of hanging.
fn bounded(m: &Memory, copy: fn(&Memory) -> Result<(), Error>) -> Result<(), Error> {
    let (done, result) = mpsc::channel();
    let m = m.clone();
    std::thread::spawn(move || done.send(copy(&m)).unwrap());
    result
        .recv_timeout(Duration::from_secs(10))
        .expect("an exact copy deadlocked")
}

#[test]
fn a_backing_aliased_around_another_is_reserved_once() {
    for backend in [Backend::Model, Backend::Host] {
        // [0, 8) and [16, 24) alias the first backing, around the second.
        let m = Memory::with_backend(48, backend);
        let (a, b) = (m.allocate(32).unwrap(), m.allocate(16).unwrap());
        let at = |start| ByteRange::new(GuestVa(start), 8).unwrap();
        let first = m.map(at(0), a, 0, Protection::ReadWrite).unwrap();
        let second = m.map(at(8), b, 0, Protection::ReadWrite).unwrap();
        m.map(at(16), a, 16, Protection::ReadWrite).unwrap();
        let s = m.0.space.lock().unwrap();
        let (a, b) = (
            Memory::entry(&s, first).unwrap(),
            Memory::entry(&s, second).unwrap(),
        );
        drop(s);
        assert_eq!(bounded(&m, |m| m.write_exact(GuestVa(0), &[3; 24])), Ok(()));
        assert_eq!((version(&a), version(&b)), (1, 1));
        assert_eq!(
            bounded(&m, |m| {
                let mut bytes = [0; 24];
                m.read_exact(GuestVa(0), &mut bytes)?;
                assert_eq!(bytes, [3; 24]);
                Ok(())
            }),
            Ok(())
        );
        assert_eq!((version(&a), version(&b)), (1, 1));
    }
}

#[test]
fn copies_reserve_backings_in_identity_order_not_address_order() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(64, backend);
        let ids: Vec<_> = (0..4).map(|_| m.allocate(16).unwrap()).collect();
        // Higher addresses get older, smaller backing identities.
        for (i, &id) in ids.iter().rev().enumerate() {
            let r = ByteRange::new(GuestVa(i as u64 * 16), 16).unwrap();
            m.map(r, id, 0, Protection::ReadWrite).unwrap();
        }
        let order = {
            let s = m.0.space.lock().unwrap();
            s.views
                .values()
                .map(|v| match v {
                    Slot::Ready(e) => e.backing.id,
                    Slot::Pending(_) => unreachable!(),
                })
                .collect::<Vec<_>>()
        };
        assert!(order.windows(2).all(|w| w[0] > w[1]));
        let (done, finished) = mpsc::channel();
        for thread in 0..4u8 {
            let (m, done) = (m.clone(), done.clone());
            std::thread::spawn(move || {
                let mut bytes = [0; 40];
                for i in 0..200u64 {
                    let start = GuestVa((i * 7 + u64::from(thread) * 5) % 24);
                    let copied = if (i + u64::from(thread)) % 2 == 0 {
                        m.write_exact(start, &[thread; 40])
                    } else {
                        m.read_exact(start, &mut bytes)
                    };
                    assert!(matches!(copied, Ok(()) | Err(Error::Busy)), "{copied:?}");
                }
                done.send(()).unwrap();
            });
        }
        for _ in 0..4 {
            finished
                .recv_timeout(Duration::from_secs(30))
                .expect("concurrent exact copies deadlocked");
        }
    }
}

const PAGE: u64 = 4096;
fn at(address: u64, len: u64) -> ByteRange {
    ByteRange::new(GuestVa(address), len).unwrap()
}

#[test]
fn host_imports_cover_only_aligned_windows_inside_the_leased_mapping() {
    let m = Memory::new(8 * PAGE as usize);
    let b = m.allocate(8 * PAGE as usize).unwrap();
    // Backing pages 1-3 at an aligned offset, then an alias at offset 100.
    let aligned = m
        .map(at(0x10000, 3 * PAGE), b, PAGE, Protection::ReadWrite)
        .unwrap();
    let unaligned = m
        .map(at(0x40000, 2 * PAGE), b, 100, Protection::Read)
        .unwrap();
    let lease = m.try_lease_read(aligned).unwrap();
    let (_, version) = lease.backing_version().unwrap();
    let import = |r, alignment, v| {
        lease
            .host_import(r, alignment, v)
            .map(|i| (i.len(), i.offset()))
    };
    // An unaligned range is widened to whole pages and keeps its offset.
    let i = lease
        .host_import(at(0x10000 + 100, 200), 4096, version)
        .unwrap();
    assert_eq!((i.len(), i.offset(), i.version()), (4096, 100, version));
    assert_eq!(i.address().as_ptr().addr() % 4096, 0);
    drop(i);
    assert_eq!(
        import(at(0x10000 + 4000, 200), 4096, version),
        Ok((8192, 4000))
    );
    assert_eq!(
        import(at(0x10000, 3 * PAGE), 4096, version),
        Ok((3 * 4096, 0))
    );
    // Outside the mapping, or a window that would leave it.
    assert_eq!(
        import(at(0x10000 + 3 * PAGE - 4, 8), 4096, version).err(),
        Some(Error::OutOfBounds)
    );
    assert_eq!(
        import(at(0x10000, 3 * PAGE), 8192, version).err(),
        Some(Error::OutOfBounds)
    );
    assert_eq!(
        import(at(0x10000, 8), 3, version).err(),
        Some(Error::InvalidOperation)
    );
    assert_eq!(
        import(at(0x10000, 8), 0, version).err(),
        Some(Error::InvalidOperation)
    );
    // A version this lease's admission did not see is never imported.
    assert_eq!(
        import(at(0x10000, 8), 4096, version + 1).err(),
        Some(Error::Conflict)
    );
    drop(lease);
    // The alias starts 100 bytes into a page, so no aligned window fits in it.
    let lease = m.try_lease_read(unaligned).unwrap();
    assert_eq!(
        lease.host_import(at(0x40000, 16), 4096, version).err(),
        Some(Error::OutOfBounds)
    );
    assert_eq!(
        lease
            .host_import(at(0x40000, 16), 4, version)
            .map(|i| i.len()),
        Ok(16)
    );
    drop(lease);
    // A write lease could change the bytes under the device.
    let lease = m.try_lease(aligned).unwrap();
    assert_eq!(
        lease.host_import(at(0x10000, 8), 4096, version).err(),
        Some(Error::InvalidOperation)
    );
    drop(lease);
    m.protect(aligned, Protection::None).unwrap();
    let lease = m.try_lease_read(aligned).unwrap();
    assert_eq!(
        lease.host_import(at(0x10000, 8), 4096, version).err(),
        Some(Error::Permission)
    );
}

#[test]
fn a_host_import_excludes_every_change_until_it_drops() {
    let m = Memory::new(2 * PAGE as usize);
    let b = m.allocate(2 * PAGE as usize).unwrap();
    let whole = at(0, 2 * PAGE);
    let mapping = m.map(whole, b, 0, Protection::ReadWrite).unwrap();
    m.write_exact(GuestVa(0), &[1; 16]).unwrap();
    let lease = m.try_lease_read(mapping).unwrap();
    let (_, version) = lease.backing_version().unwrap();
    let import = lease.host_import(at(0, 16), 4096, version).unwrap();
    // The import holds its own reservation, whatever happens to its lease.
    drop(lease);
    assert_eq!(m.write_exact(GuestVa(0), &[2]), Err(Error::Busy));
    assert_eq!(m.try_lease(mapping).err(), Some(Error::Busy));
    assert_eq!(m.protect(mapping, Protection::Read), Err(Error::Busy));
    assert_eq!(m.unmap(mapping), Err(Error::Busy));
    assert_eq!(m.free(b), Err(Error::BackingInUse));
    assert!(matches!(
        m.begin_publication(mapping, at(0, 4), version),
        Err(Error::Busy)
    ));
    // Reads share the backing.
    let mut bytes = [0; 16];
    m.read_exact(GuestVa(0), &mut bytes).unwrap();
    assert_eq!(bytes, [1; 16]);
    drop(import);
    m.write_exact(GuestVa(0), &[2]).unwrap();
    m.unmap(mapping).unwrap();
    m.free(b).unwrap();
    // Shutdown waits for an import like any other owner.
    let b = m.allocate(PAGE as usize).unwrap();
    let mapping = m.map(at(0, PAGE), b, 0, Protection::Read).unwrap();
    let lease = m.try_lease_read(mapping).unwrap();
    let import = lease.host_import(at(0, 16), 4096, 0).unwrap();
    drop(lease);
    assert_eq!(m.shutdown(), Err(Error::Busy));
    drop(import);
    m.shutdown().unwrap();
}

/// Failures before the OS mapping. The one after it, an address that is not a
/// multiple of the alignment, can't be caused deterministically: OS windows are
/// aligned to the allocation granularity plus the offset's remainder.
#[test]
fn failed_host_imports_release_their_reservation() {
    let model = Memory::with_backend(PAGE as usize, Backend::Model);
    let b = model.allocate(PAGE as usize).unwrap();
    let mapping = model.map(at(0, PAGE), b, 0, Protection::ReadWrite).unwrap();
    let lease = model.try_lease_read(mapping).unwrap();
    // Model storage has no OS window to import.
    assert_eq!(
        lease.host_import(at(0, 16), 4096, 0).err(),
        Some(Error::InvalidOperation)
    );
    drop(lease);
    model.write_exact(GuestVa(0), &[1]).unwrap();

    let m = Memory::new(PAGE as usize);
    let b = m.allocate(PAGE as usize).unwrap();
    let mapping = m.map(at(0, PAGE), b, 0, Protection::ReadWrite).unwrap();
    let lease = m.try_lease_read(mapping).unwrap();
    storage::FAIL.set("host_window");
    assert_eq!(
        lease.host_import(at(0, 16), 4096, 0).err(),
        Some(Error::Host(-123))
    );
    storage::FAIL.set("");
    drop(lease);
    m.write_exact(GuestVa(0), &[1]).unwrap();
    m.unmap(mapping).unwrap();
    m.shutdown().unwrap();
}

#[test]
fn dropping_a_host_import_wakes_a_waiting_writer() {
    let m = Memory::new(PAGE as usize);
    let b = m.allocate(PAGE as usize).unwrap();
    let mapping = m.map(at(0, PAGE), b, 0, Protection::ReadWrite).unwrap();
    let lease = m.try_lease_read(mapping).unwrap();
    let import = lease.host_import(at(0, 16), 4096, 0).unwrap();
    drop(lease);
    let entry = Memory::entry(&m.0.space.lock().unwrap(), mapping).unwrap();
    let other = m.clone();
    let writer = std::thread::spawn(move || {
        let mut lease = other.lease(mapping)?;
        lease.write(GuestVa(0), &[9])
    });
    drop(wait_for_waiters(&entry.backing, 1));
    drop(import);
    assert_eq!(writer.join().unwrap(), Ok(()));
    assert_eq!(version(&entry), 1);
}

#[test]
fn backing_size_reports_live_backings_only() {
    let m = Memory::with_backend(1 << 16, Backend::Model);
    let id = m.allocate(4096).unwrap();
    assert_eq!(m.backing_size(id), Ok(4096));
    m.free(id).unwrap();
    assert_eq!(m.backing_size(id), Err(Error::UnknownBacking));
    let live = m.allocate(8192).unwrap();
    m.shutdown().unwrap();
    assert_eq!(m.backing_size(live), Err(Error::Shutdown));
}
