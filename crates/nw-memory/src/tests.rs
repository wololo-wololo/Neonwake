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
