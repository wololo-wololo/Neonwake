use super::*;
fn status(e: Errno) -> i64 {
    e.status().unwrap() as i64
}

#[test]
fn pthread_rwlock_lifecycle_checks_slots_and_preserves_errno() {
    for backend in [Backend::Model, Backend::Host] {
        let mut d = Driver::on(false, ReadLimits::DEFAULT, Limits::DEFAULT, 0, backend);
        d.solo(|g| {
            g.fill(ERRNO, 4, 0x5a);
            g.fill(DATA, 24, 0xa5);
            assert_eq!(
                g.call(Service::KernelRwlockInit, &[DATA + 8, 0, 0])
                    .unwrap(),
                0
            );
            let first = g.word(DATA + 8);
            assert!(first > 1);
            assert_eq!(g.read(DATA, 8), [0xa5; 8]);
            assert_eq!(g.read(DATA + 16, 8), [0xa5; 8]);
            assert_eq!(
                g.call(Service::KernelRwlockDestroy, &[DATA + 8]).unwrap(),
                0
            );
            assert_eq!(g.word(DATA + 8), 1);
            assert_eq!(
                g.call(Service::KernelRwlockDestroy, &[DATA + 8]).unwrap(),
                status(Errno::EINVAL)
            );
            g.participant
                .write(GuestVa(DATA + 8), &first.to_le_bytes())
                .unwrap();
            assert_eq!(
                g.call(Service::KernelRwlockDestroy, &[DATA + 8]).unwrap(),
                status(Errno::EINVAL)
            );
            assert_eq!(g.word(DATA + 8), first);
            assert_eq!(
                g.call(Service::KernelRwlockInit, &[DATA + 8, 0, 0])
                    .unwrap(),
                0
            );
            assert!(g.word(DATA + 8) > first);
            for (slot, error) in [
                (0, Errno::EINVAL),
                (HOLE, Errno::EFAULT),
                (ROM, Errno::EFAULT),
                (DATA + 0xffc, Errno::EFAULT),
            ] {
                assert_eq!(
                    g.call(Service::KernelRwlockInit, &[slot, 0, 0]).unwrap(),
                    status(error)
                );
            }
            assert_eq!(
                g.call(Service::KernelRwlockDestroy, &[0]).unwrap(),
                status(Errno::EINVAL)
            );
            assert_eq!(
                g.call(Service::KernelRwlockDestroy, &[HOLE]).unwrap(),
                status(Errno::EFAULT)
            );
            g.fill(DATA, 8, 0);
            assert_eq!(g.call(Service::KernelRwlockDestroy, &[DATA]).unwrap(), 0);
            assert_eq!(g.word(DATA), 0);
            assert_eq!(g.read(ERRNO, 4), [0x5a; 4]);
        });
    }
}
#[test]
fn pthread_rwlock_lifecycle_capacity_growth_and_reuse() {
    for (init, destroy) in [
        (Service::KernelRwlockInit, Service::KernelRwlockDestroy),
        (
            Service::KernelThreadAttrInit,
            Service::KernelThreadAttrDestroy,
        ),
    ] {
        for size in [1, 64, 1024] {
            let mut d = Driver::new(false);
            d.solo(move |g| {
                let mut ids = Vec::new();
                for _ in 0..size {
                    assert_eq!(g.call(init, &[DATA, 0, 0]).unwrap(), 0);
                    ids.push(g.word(DATA));
                }
                if size == 1024 {
                    g.fill(DATA, 8, 0xa5);
                    assert_eq!(g.call(init, &[DATA, 0, 0]).unwrap(), status(Errno::ENOMEM));
                    assert_eq!(g.read(DATA, 8), [0xa5; 8]);
                }
                for id in ids {
                    g.participant
                        .write(GuestVa(DATA), &id.to_le_bytes())
                        .unwrap();
                    assert_eq!(g.call(destroy, &[DATA]).unwrap(), 0);
                }
                assert_eq!(g.call(init, &[DATA, 0, 0]).unwrap(), 0);
                assert_eq!(g.call(destroy, &[DATA]).unwrap(), 0);
            });
        }
    }
}
#[test]
fn pthread_rwlock_nondefault_attributes_stop_without_output() {
    let mut d = Driver::new(false);
    let guest = d.guests(1).pop().unwrap();
    let worker = d.spawn(guest, |g| {
        g.fill(DATA, 8, 0xa5);
        g.call(Service::KernelRwlockInit, &[DATA, HOLE, 0])
    });
    assert_eq!(d.run(1), Err(Error::UnsupportedProfile));
    assert_eq!(worker.join().unwrap(), Err(Error::Closed));
    assert_eq!(d.coordinator.failure(), Some(Error::UnsupportedProfile));
    let mut bytes = [0; 8];
    d.memory.read_exact(GuestVa(DATA), &mut bytes).unwrap();
    assert_eq!(bytes, [0xa5; 8]);
}

#[test]
fn pthread_default_thread_attributes_lifecycle_and_type_isolation() {
    for backend in [Backend::Model, Backend::Host] {
        let mut d = Driver::on(false, ReadLimits::DEFAULT, Limits::DEFAULT, 0, backend);
        d.solo(|g| {
            g.fill(ERRNO, 4, 0x5a);
            g.fill(DATA, 24, 0xa5);
            assert_eq!(
                g.call(Service::KernelThreadAttrInit, &[DATA + 8]).unwrap(),
                0
            );
            let id = g.word(DATA + 8);
            assert!(id > 1);
            assert_eq!(g.read(DATA, 8), [0xa5; 8]);
            assert_eq!(g.read(DATA + 16, 8), [0xa5; 8]);
            assert_eq!(
                g.call(Service::KernelRwlockDestroy, &[DATA + 8]).unwrap(),
                status(Errno::EINVAL)
            );
            assert_eq!(g.word(DATA + 8), id);
            assert_eq!(
                g.call(Service::KernelThreadAttrDestroy, &[DATA + 8])
                    .unwrap(),
                0
            );
            assert_eq!(g.word(DATA + 8), 0);
            assert_eq!(
                g.call(Service::KernelThreadAttrDestroy, &[DATA + 8])
                    .unwrap(),
                status(Errno::EINVAL)
            );
            g.participant
                .write(GuestVa(DATA + 8), &id.to_le_bytes())
                .unwrap();
            assert_eq!(
                g.call(Service::KernelThreadAttrDestroy, &[DATA + 8])
                    .unwrap(),
                status(Errno::EINVAL)
            );
            assert_eq!(
                g.call(Service::KernelRwlockInit, &[DATA + 8, 0, 0])
                    .unwrap(),
                0
            );
            assert_eq!(
                g.call(Service::KernelThreadAttrDestroy, &[DATA + 8])
                    .unwrap(),
                status(Errno::EINVAL)
            );
            assert_eq!(
                g.call(Service::KernelRwlockDestroy, &[DATA + 8]).unwrap(),
                0
            );
            for (at, error) in [
                (0, Errno::EINVAL),
                (HOLE, Errno::EFAULT),
                (ROM, Errno::EFAULT),
                (DATA + 0xffc, Errno::EFAULT),
            ] {
                assert_eq!(
                    g.call(Service::KernelThreadAttrInit, &[at]).unwrap(),
                    status(error)
                );
            }
            assert_eq!(g.read(ERRNO, 4), [0x5a; 4]);
        });
    }
}

#[test]
fn affinity_rejects_bad_handles_and_outputs_without_changing_errno() {
    for backend in [Backend::Model, Backend::Host] {
        let mut d = Driver::on(false, ReadLimits::DEFAULT, Limits::DEFAULT, 0, backend);
        d.solo(|g| {
            g.fill(ERRNO, 4, 0x5a);
            g.fill(DATA, 64, 0xa5);
            for (slot, error) in [
                (0, Errno::EINVAL),
                (HOLE, Errno::EFAULT),
                (DATA, Errno::EINVAL),
                (DATA + 0xffc, Errno::EFAULT),
            ] {
                assert_eq!(
                    g.call(Service::KernelThreadAttrGetAffinity, &[slot, DATA + 32])
                        .unwrap(),
                    status(error)
                );
                assert_eq!(g.read(DATA + 32, 16), [0xa5; 16]);
            }
            assert_eq!(g.call(Service::KernelThreadAttrInit, &[DATA]).unwrap(), 0);
            for (out, error) in [
                (0, Errno::EINVAL),
                (HOLE, Errno::EFAULT),
                (ROM, Errno::EFAULT),
                (DATA + 0xff9, Errno::EFAULT),
            ] {
                assert_eq!(
                    g.call(Service::KernelThreadAttrGetAffinity, &[DATA, out])
                        .unwrap(),
                    status(error)
                );
            }
            let id = g.word(DATA);
            assert_eq!(
                g.call(Service::KernelThreadAttrDestroy, &[DATA]).unwrap(),
                0
            );
            assert_eq!(
                g.call(Service::KernelThreadAttrGetAffinity, &[DATA, DATA + 32])
                    .unwrap(),
                status(Errno::EINVAL)
            );
            g.participant
                .write(GuestVa(DATA), &id.to_le_bytes())
                .unwrap();
            assert_eq!(
                g.call(Service::KernelThreadAttrGetAffinity, &[DATA, DATA + 32])
                    .unwrap(),
                status(Errno::EINVAL)
            );
            assert_eq!(g.call(Service::KernelMutexAttrInit, &[DATA]).unwrap(), 0);
            assert_eq!(
                g.call(Service::KernelThreadAttrGetAffinity, &[DATA, DATA + 32])
                    .unwrap(),
                status(Errno::EINVAL)
            );
            assert_eq!(g.call(Service::KernelMutexAttrDestroy, &[DATA]).unwrap(), 0);
            assert_eq!(g.read(DATA + 32, 16), [0xa5; 16]);
            assert_eq!(g.read(ERRNO, 4), [0x5a; 4]);
        });
    }
}
