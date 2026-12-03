use super::*;
use std::{
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

fn r(start: u64, len: u64) -> ByteRange {
    ByteRange::new(GuestVa(start), len).unwrap()
}
fn backends() -> [Backend; 2] {
    [Backend::Model, Backend::Host]
}

#[test]
fn disjoint_alias_windows_are_one_owner_with_alias_permissions() {
    for backend in backends() {
        let m = Memory::with_backend(32, backend);
        let b = m.allocate(32).unwrap();
        let a = m.map(r(0x1000, 8), b, 0, Protection::ReadWrite).unwrap();
        let z = m.map(r(0x2000, 16), b, 8, Protection::ReadWrite).unwrap();
        m.map(r(0x3000, 16), b, 8, Protection::Read).unwrap();
        m.map(r(0x4000, 16), b, 8, Protection::None).unwrap();
        let table = Arc::new(m.snapshot_mappings(4).unwrap());
        let mut e = m.begin_cpu_epoch(&table).unwrap();
        assert_eq!(e.backing_count(), 1);
        assert_eq!(e.mapping_epoch(), table.version());
        e.write(GuestVa(0x1000), &[1; 8]).unwrap();
        e.write(GuestVa(0x2000), &[2; 16]).unwrap();
        e.write(GuestVa(0x2008), &[3; 8]).unwrap();
        let mut actual = [0; 16];
        e.read(GuestVa(0x3000), &mut actual).unwrap();
        assert_eq!(actual, [2, 2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3, 3]);
        assert_eq!(e.write(GuestVa(0x3000), &[9]), Err(Error::Permission));
        assert_eq!(e.read(GuestVa(0x4000), &mut [0]), Err(Error::Permission));
        assert!(matches!(m.try_lease_read(a), Err(Error::Busy)));
        assert!(matches!(
            m.begin_publication(z, r(0x2000, 8), 0),
            Err(Error::Busy)
        ));
        assert_eq!(e.seal().unwrap(), vec![(b, 1)]);
        m.read_exact(GuestVa(0x2000), &mut actual).unwrap();
        assert_eq!(actual, [2, 2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3, 3]);
        assert_eq!(m.unmap(a), Err(Error::Busy));
        let e = m.begin_cpu_epoch(&table).unwrap();
        assert_eq!(e.seal().unwrap(), vec![(b, 2)]); // conservative unchanged backing
        let mut p = m
            .begin_publication(z, r(0x2000, 8), 2)
            .unwrap()
            .submit()
            .unwrap();
        assert!(matches!(m.begin_cpu_epoch(&table), Err(Error::Busy)));
        p.publish(&[4; 8]).unwrap();
        let mut e = m.begin_cpu_epoch(&table).unwrap();
        e.read(GuestVa(0x3000), &mut actual).unwrap();
        assert_eq!(&actual[..8], &[4; 8]);
        assert_eq!(e.seal().unwrap(), vec![(b, 4)]);
    }
}

#[test]
fn late_conflict_or_overflow_leaves_no_partial_reservation() {
    for backend in backends() {
        let m = Memory::with_backend(16, backend);
        let a = m.allocate(8).unwrap();
        let b = m.allocate(8).unwrap();
        let ma = m.map(r(0, 8), a, 0, Protection::ReadWrite).unwrap();
        let mb = m.map(r(16, 8), b, 0, Protection::ReadWrite).unwrap();
        let table = Arc::new(m.snapshot_mappings(2).unwrap());
        let pin = m.try_lease_read(mb).unwrap();
        assert!(matches!(m.begin_cpu_epoch(&table), Err(Error::Busy)));
        drop(m.try_lease(ma).unwrap());
        drop(pin);
        {
            let s = m.0.space.lock().unwrap();
            s.backings[&b].access.lock().unwrap().version = u64::MAX;
        }
        assert!(matches!(m.begin_cpu_epoch(&table), Err(Error::Overflow)));
        drop(m.try_lease(ma).unwrap());
    }
}

#[test]
fn validation_errors_touch_no_bytes_and_do_not_abort() {
    for backend in backends() {
        let m = Memory::with_backend(16, backend);
        let b = m.allocate(16).unwrap();
        m.map(r(100, 8), b, 0, Protection::ReadWrite).unwrap();
        m.map(r(108, 8), b, 8, Protection::ReadWrite).unwrap();
        let table = Arc::new(m.snapshot_mappings(2).unwrap());
        let mut e = m.begin_cpu_epoch(&table).unwrap();
        e.write(GuestVa(100), &[7; 8]).unwrap();
        assert_eq!(e.write(GuestVa(107), &[1; 2]), Err(Error::OutOfBounds));
        assert_eq!(e.write(GuestVa(99), &[1]), Err(Error::OutOfBounds));
        assert_eq!(e.check(GuestVa(u64::MAX), 2, true), Err(Error::Overflow));
        assert_eq!(e.check(GuestVa(100), 0, false), Err(Error::EmptyRange));
        let mut out = [9; 2];
        assert_eq!(e.read(GuestVa(107), &mut out), Err(Error::OutOfBounds));
        assert_eq!(out, [9; 2]);
        let mut out = [0; 8];
        e.read(GuestVa(100), &mut out).unwrap();
        assert_eq!(out, [7; 8]);
        assert_eq!(e.seal().unwrap(), vec![(b, 1)]);
    }
}

#[test]
fn foreign_tables_reject_and_read_only_epochs_drain_clean_shutdown() {
    for backend in backends() {
        let m = Memory::with_backend(8, backend);
        let other = Memory::with_backend(8, backend);
        let b = m.allocate(8).unwrap();
        let map = m.map(r(0, 8), b, 0, Protection::Read).unwrap();
        let table = Arc::new(m.snapshot_mappings(1).unwrap());
        assert!(matches!(
            other.begin_cpu_epoch(&table),
            Err(Error::StaleMapping)
        ));
        let mut first = m.begin_cpu_epoch(&table).unwrap();
        let second = m.begin_cpu_epoch(&table).unwrap();
        assert_ne!(first.identity(), second.identity());
        let pin = m.try_lease_read(map).unwrap();
        assert_eq!(m.shutdown(), Err(Error::Busy));
        assert_eq!(first.read(GuestVa(0), &mut [0]), Err(Error::Shutdown));
        assert!(first.seal().unwrap().is_empty());
        assert!(second.seal().unwrap().is_empty());
        drop(pin);
        drop(table);
        m.shutdown().unwrap();
    }
}

#[test]
fn unsealed_drop_closes_before_releasing_and_wakes_a_waiting_lease() {
    for backend in backends() {
        let m = Memory::with_backend(8, backend);
        let b = m.allocate(8).unwrap();
        let map = m.map(r(0, 8), b, 0, Protection::ReadWrite).unwrap();
        let table = Arc::new(m.snapshot_mappings(1).unwrap());
        let mut e = m.begin_cpu_epoch(&table).unwrap();
        e.write(GuestVa(0), &[8]).unwrap();
        let (tx, rx) = mpsc::channel();
        let waiter = m.clone();
        let join = thread::spawn(move || {
            tx.send(waiter.lease_read(map).err()).unwrap();
        });
        let backing = m.0.space.lock().unwrap().backings[&b].clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        while backing.access.lock().unwrap().waiting_readers == 0 {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        drop(e);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Some(Error::Shutdown)
        );
        join.join().unwrap();
        assert_eq!(m.read_exact(GuestVa(0), &mut [0]), Err(Error::Shutdown));
        assert!(matches!(m.begin_cpu_epoch(&table), Err(Error::Shutdown)));
        drop(table);
        m.shutdown().unwrap();
    }
}

#[test]
fn storage_failure_invalidates_the_epoch_and_prevents_later_seal() {
    for backend in backends() {
        let m = Memory::with_backend(8, backend);
        let b = m.allocate(8).unwrap();
        m.map(r(0, 8), b, 0, Protection::ReadWrite).unwrap();
        let table = Arc::new(m.snapshot_mappings(1).unwrap());
        let mut e = m.begin_cpu_epoch(&table).unwrap();
        e.write(GuestVa(0), &[8]).unwrap();
        let entry = e.entries[0].clone();
        let _ = std::panic::catch_unwind(|| {
            let _guard = entry.view.write().unwrap();
            panic!("poison fixture");
        });
        assert_eq!(e.read(GuestVa(0), &mut [0]), Err(Error::Poisoned));
        assert_eq!(e.check(GuestVa(0), 1, false), Err(Error::Shutdown));
        assert_eq!(e.write(GuestVa(0), &[1]), Err(Error::Shutdown));
        assert_eq!(e.seal(), Err(Error::Shutdown));
        assert_eq!(m.read_exact(GuestVa(0), &mut [0]), Err(Error::Shutdown));
    }
}

#[test]
fn ownership_and_version_bookkeeping_scale_by_backing_not_alias() {
    for backend in backends() {
        for count in [1, 8, 64] {
            let m = Memory::with_backend(count * 8, backend);
            for i in 0..count {
                let b = m.allocate(8).unwrap();
                m.map(r((i * 32) as u64, 8), b, 0, Protection::ReadWrite)
                    .unwrap();
                m.map(r((i * 32 + 16) as u64, 8), b, 0, Protection::Read)
                    .unwrap();
            }
            let table = Arc::new(m.snapshot_mappings(count * 2).unwrap());
            let mut e = m.begin_cpu_epoch(&table).unwrap();
            assert_eq!(e.entries.len(), count * 2);
            assert_eq!(e.held.len(), count);
            for i in 0..count {
                e.write(GuestVa((i * 32) as u64), &[i as u8; 8]).unwrap();
                let mut out = [0; 8];
                e.read(GuestVa((i * 32 + 16) as u64), &mut out).unwrap();
                assert_eq!(out, [i as u8; 8]);
            }
            let versions = e.seal().unwrap();
            assert_eq!(versions.len(), count);
            assert!(versions.iter().all(|(_, v)| *v == 1));
        }
    }
}

#[test]
fn abort_wakes_later_waiters_even_after_an_earlier_backing_is_poisoned() {
    for shutdown in [false, true] {
        let m = Memory::with_backend(16, Backend::Host);
        let first = m.allocate(8).unwrap();
        let second = m.allocate(8).unwrap();
        m.map(r(0, 8), first, 0, Protection::ReadWrite).unwrap();
        let map = m.map(r(16, 8), second, 0, Protection::None).unwrap();
        let table = Arc::new(m.snapshot_mappings(2).unwrap());
        let e = m.begin_cpu_epoch(&table).unwrap();
        let unrelated_owner = m.try_lease(map).unwrap();
        assert_eq!(e.backing_count(), 1);
        let e = if shutdown {
            e.seal().unwrap();
            None
        } else {
            Some(e)
        };
        drop(table);
        let a = m.0.space.lock().unwrap().backings[&first].clone();
        let b = m.0.space.lock().unwrap().backings[&second].clone();
        let (tx, rx) = mpsc::channel();
        let waiter = m.clone();
        let join = thread::spawn(move || {
            tx.send(waiter.lease_read(map).err()).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while b.access.lock().unwrap().waiting_readers == 0 {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        let _ = std::panic::catch_unwind(|| {
            let _guard = a.access.lock().unwrap();
            panic!("poison fixture");
        });
        if shutdown {
            assert_eq!(m.shutdown(), Err(Error::Poisoned));
        } else {
            drop(e);
        }
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Some(Error::Shutdown)
        );
        join.join().unwrap();
        drop(unrelated_owner);
        assert_eq!(m.read_exact(GuestVa(16), &mut [0]), Err(Error::Shutdown));
    }
}

#[test]
fn mapping_cap_rejects_before_reserving_any_backing() {
    let m = Memory::with_backend(1, Backend::Model);
    let b = m.allocate(1).unwrap();
    let mut first = None;
    for i in 0..=MAX_CPU_EPOCH_MAPPINGS {
        let map = m
            .map(r((i * 2) as u64, 1), b, 0, Protection::ReadWrite)
            .unwrap();
        first.get_or_insert(map);
    }
    let table = Arc::new(m.snapshot_mappings(MAX_CPU_EPOCH_MAPPINGS + 1).unwrap());
    assert!(matches!(m.begin_cpu_epoch(&table), Err(Error::Capacity)));
    drop(m.try_lease(first.unwrap()).unwrap());
}

#[test]
fn late_seal_conflict_publishes_no_earlier_version_and_closes_session() {
    for backend in backends() {
        let m = Memory::with_backend(16, backend);
        let a = m.allocate(8).unwrap();
        let b = m.allocate(8).unwrap();
        m.map(r(0, 8), a, 0, Protection::ReadWrite).unwrap();
        m.map(r(16, 8), b, 0, Protection::ReadWrite).unwrap();
        let table = Arc::new(m.snapshot_mappings(2).unwrap());
        let mut e = m.begin_cpu_epoch(&table).unwrap();
        e.write(GuestVa(0), &[1; 8]).unwrap();
        e.write(GuestVa(16), &[2; 8]).unwrap();
        let first = e.held[0].backing.clone();
        let last = e.held[1].backing.clone();
        // Deliberately violate the reserved version to exercise the late gate.
        last.access.lock().unwrap().version = 1;
        assert_eq!(e.seal(), Err(Error::Conflict));
        assert_eq!(first.access.lock().unwrap().version, 0);
        assert_eq!(m.read_exact(GuestVa(0), &mut [0]), Err(Error::Shutdown));
    }
}

#[test]
fn read_only_first_alias_does_not_weaken_later_writable_alias() {
    for backend in backends() {
        let m = Memory::with_backend(16, backend);
        let b = m.allocate(16).unwrap();
        let read = m.map(r(0, 8), b, 8, Protection::Read).unwrap();
        m.map(r(16, 16), b, 0, Protection::ReadWrite).unwrap();
        let table = Arc::new(m.snapshot_mappings(2).unwrap());
        let mut e = m.begin_cpu_epoch(&table).unwrap();
        assert!(matches!(m.try_lease_read(read), Err(Error::Busy)));
        e.write(GuestVa(24), &[7; 8]).unwrap();
        let mut out = [0; 8];
        e.read(GuestVa(0), &mut out).unwrap();
        assert_eq!(out, [7; 8]);
        assert_eq!(e.write(GuestVa(0), &[0]), Err(Error::Permission));
        assert_eq!(e.seal().unwrap(), vec![(b, 1)]);
    }
}
