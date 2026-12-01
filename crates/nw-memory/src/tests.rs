use super::*;
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
fn range() -> ByteRange {
    ByteRange::new(GuestVa(0), 8).unwrap()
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
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut a = entry.backing.access.lock().unwrap();
    while a.waiters == 0 {
        a = entry
            .backing
            .registered
            .wait_timeout(
                a,
                deadline
                    .checked_duration_since(Instant::now())
                    .expect("waiter missing"),
            )
            .unwrap()
            .0;
    }
    drop(a);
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
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(8, backend);
        let b = m.allocate(8).unwrap();
        let view = m.map(range(), b, 0, Protection::ReadWrite).unwrap();
        let entry = Memory::entry(&m.0.space.lock().unwrap(), view).unwrap();
        // Stop the publication at the backing lock, then finish a protection
        // change before it continues.
        let access = entry.backing.access.lock().unwrap();
        let other = m.clone();
        let (started, running) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            other.begin_publication(view, range(), 0).err()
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
            .lock()
            .unwrap()
            .protect(Protection::Read)
            .unwrap();
        entry
            .protection
            .store(Protection::Read as u8, Ordering::Release);
        drop(access);

        assert_eq!(worker.join().unwrap(), Some(Error::Permission));
        assert_eq!(m.pending_operations(), Ok(0));
        m.protect(view, Protection::ReadWrite).unwrap();
        drop(m.begin_publication(view, range(), 0).unwrap());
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
        assert_eq!(m.dirty_ranges(b), Ok(vec![(start, start + 3)]));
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
