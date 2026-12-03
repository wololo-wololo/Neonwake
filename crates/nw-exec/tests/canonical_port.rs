use nw_exec::Error;
use nw_exec::coordinator::{AddressMode, CheckedCanonicalPort, Coordinator, MemoryPort, PortKind};
use nw_memory::{Backend, ByteRange, Error as MemoryError, GuestVa, Memory, Protection};
use std::time::Duration;

fn map(
    memory: &Memory,
    backing: nw_memory::BackingId,
    at: u64,
    offset: u64,
    len: u64,
    p: Protection,
) -> nw_memory::Mapping {
    memory
        .map(
            ByteRange::new(GuestVa(at), len).unwrap(),
            backing,
            offset,
            p,
        )
        .unwrap()
}
fn seal(c: &Coordinator<CheckedCanonicalPort>) -> nw_exec::coordinator::Sealed {
    c.seal(c.quiesce(Duration::from_secs(5)).unwrap())
        .map_err(|e| e.1)
        .unwrap()
}

#[test]
fn alias_windows_seal_once_and_services_use_current_canonical_bytes() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(8192, backend);
        let b = m.allocate(8192).unwrap();
        let first = map(&m, b, 0x1000, 0, 4096, Protection::ReadWrite);
        map(&m, b, 0x2000, 4096, 4096, Protection::ReadWrite);
        map(&m, b, 0x4000, 2048, 4096, Protection::Read);
        let version = m
            .try_lease_read(first)
            .unwrap()
            .backing_version()
            .unwrap()
            .1;
        let c = Coordinator::start(
            CheckedCanonicalPort::new(m.clone()),
            AddressMode::CheckedTranslated,
        )
        .unwrap();
        assert_eq!(c.port_kind(), PortKind::CheckedCanonical);
        let mut p = c.enter().unwrap();
        p.write(GuestVa(0x2000), &[1, 2, 3, 4]).unwrap();
        p.write(GuestVa(0x2004), &[5, 6, 7, 8]).unwrap();
        let mut out = [0; 8];
        p.read(GuestVa(0x4800), &mut out).unwrap();
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(
            p.write(GuestVa(0x4800), &[0]),
            Err(Error::Memory(MemoryError::Permission))
        );
        assert_eq!(
            p.write(GuestVa(0x1ffc), &[9; 8]),
            Err(Error::Memory(MemoryError::OutOfBounds))
        );
        assert_eq!(
            m.read_exact(GuestVa(0x1000), &mut [0]),
            Err(MemoryError::Busy)
        );
        p.exit();
        let mut s = seal(&c);
        assert_eq!(s.versions(), &[(b, version + 1)]);
        c.service(&mut s, |a| {
            a.check(GuestVa(0x1ffc), 8, true)?;
            a.write(GuestVa(0x1ffc), &[10, 11, 12, 13, 14, 15, 16, 17])
        })
        .unwrap();
        // Historical CPU seal report is deliberately unchanged by services.
        assert_eq!(s.versions(), &[(b, version + 1)]);
        assert_eq!(
            m.try_lease_read(first).unwrap().backing_version().unwrap(),
            (b, version + 2)
        );
        c.resume(s).map_err(|e| e.1).unwrap();
        let mut p = c.enter().unwrap();
        p.read(GuestVa(0x47fc), &mut out).unwrap();
        assert_eq!(out, [10, 11, 12, 13, 14, 15, 16, 17]);
        p.exit();
        let s = seal(&c);
        assert_eq!(s.versions(), &[(b, version + 3)]);
        c.close(s).map_err(|e| e.1).unwrap();
        m.unmap(first).unwrap();
    }
}

#[test]
fn pins_and_external_publication_block_admission_without_partial_reservations() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(8192, backend);
        let a = m.allocate(4096).unwrap();
        let b = m.allocate(4096).unwrap();
        let first = map(&m, a, 0x1000, 0, 4096, Protection::ReadWrite);
        let last = map(&m, b, 0x3000, 0, 4096, Protection::ReadWrite);
        let pin = m.try_lease_read(last).unwrap();
        let mut port = CheckedCanonicalPort::new(m.clone());
        assert_eq!(
            port.prepare_address_space(AddressMode::ExactNative),
            Err(Error::UnsupportedProfile)
        );
        let space = port
            .prepare_address_space(AddressMode::CheckedTranslated)
            .unwrap();
        assert_eq!(port.begin_cpu_epoch(space + 1), Err(Error::StaleCapability));
        assert_eq!(
            port.begin_cpu_epoch(space),
            Err(Error::Memory(MemoryError::Busy))
        );
        m.write_exact(GuestVa(0x1000), &[7]).unwrap();
        drop(pin);
        let epoch = port.begin_cpu_epoch(space).unwrap();
        assert_eq!(
            port.read(epoch + 1, GuestVa(0x1000), &mut [0]),
            Err(Error::StaleCapability)
        );
        assert_eq!(m.unmap(first), Err(MemoryError::Busy));
        // Unsealed drop is terminal, even when a write did not happen.
        drop(port);
        assert_eq!(
            m.read_exact(GuestVa(0x1000), &mut [0]),
            Err(MemoryError::Shutdown)
        );
    }
}

#[test]
fn canonical_claims_cover_alias_offsets_and_memory_identity() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(4096, backend);
        let b = m.allocate(4096).unwrap();
        map(&m, b, 0x1000, 0, 64, Protection::ReadWrite);
        map(&m, b, 0x2000, 8, 64, Protection::ReadWrite);
        let mut port = CheckedCanonicalPort::new(m.clone());
        assert_eq!(port.check_memory(&m), Ok(()));
        assert_eq!(
            port.check_memory(&Memory::with_backend(4096, backend)),
            Err(Error::StaleCapability)
        );
        let space = port
            .prepare_address_space(AddressMode::CheckedTranslated)
            .unwrap();
        let epoch = port.begin_cpu_epoch(space).unwrap();
        let frame = port.claim_stack_frame(epoch, GuestVa(0x1010)).unwrap();
        assert!(matches!(
            port.claim_stack_frame(epoch, GuestVa(0x2010)),
            Err(Error::Stack)
        ));
        drop(frame);
        port.claim_stack_frame(epoch, GuestVa(0x2010)).unwrap();
    }
}

#[test]
fn high_guest_address_frame_claim_uses_relative_offset_before_addition() {
    let m = Memory::with_backend(8192, Backend::Model);
    let b = m.allocate(8192).unwrap();
    map(&m, b, u64::MAX - 4096, 4096, 4096, Protection::ReadWrite);
    map(&m, b, 0x1000, 0, 8192, Protection::ReadWrite);
    let mut port = CheckedCanonicalPort::new(m);
    let space = port
        .prepare_address_space(AddressMode::CheckedTranslated)
        .unwrap();
    let epoch = port.begin_cpu_epoch(space).unwrap();
    let frame = port
        .claim_stack_frame(epoch, GuestVa(u64::MAX - 16))
        .unwrap();
    assert!(matches!(
        port.claim_stack_frame(epoch, GuestVa(0x1000 + 8192 - 16)),
        Err(Error::Stack)
    ));
    drop(frame);
    port.claim_stack_frame(epoch, GuestVa(0x1000 + 8192 - 16))
        .unwrap();
}

#[test]
fn late_writer_is_sealed_and_busy_resume_keeps_authority() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(4096, backend);
        let b = m.allocate(4096).unwrap();
        let mapping = map(&m, b, 0x1000, 0, 4096, Protection::ReadWrite);
        let c = Coordinator::start(
            CheckedCanonicalPort::new(m.clone()),
            AddressMode::CheckedTranslated,
        )
        .unwrap();
        let mut p = c.enter().unwrap();
        let (ready, wait) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                p.write(GuestVa(0x1000), &[91]).unwrap();
                ready.send(()).unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                loop {
                    p.safepoint().unwrap();
                    let mut out = [0];
                    p.read(GuestVa(0x1000), &mut out).unwrap();
                    if out == [92] {
                        break;
                    }
                    assert_eq!(out, [91]);
                    assert!(std::time::Instant::now() < deadline);
                }
                p.exit();
            });
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            let mut s = seal(&c);
            c.service(&mut s, |a| {
                let mut out = [0];
                a.read(GuestVa(0x1000), &mut out)?;
                assert_eq!(out, [91]);
                a.write(GuestVa(0x1000), &[92])
            })
            .unwrap();
            let pin = m.try_lease_read(mapping).unwrap();
            let (s, error) = c.resume(s).unwrap_err();
            assert_eq!(error, Error::Memory(MemoryError::Busy));
            drop(pin);
            c.resume(s).map_err(|e| e.1).unwrap();
            worker.join().unwrap();
        });
        c.close(seal(&c)).map_err(|e| e.1).unwrap();
    }
}

#[test]
fn increasing_alias_sets_publish_one_version_per_backing() {
    for count in [1, 8, 64] {
        for bytes in [64, 4096, 65536] {
            let m = Memory::with_backend(bytes, Backend::Host);
            let b = m.allocate(bytes).unwrap();
            for index in 0..count {
                map(
                    &m,
                    b,
                    0x100000 + index * 0x10000,
                    0,
                    bytes as u64,
                    Protection::ReadWrite,
                );
            }
            let c =
                Coordinator::start(CheckedCanonicalPort::new(m), AddressMode::CheckedTranslated)
                    .unwrap();
            let mut p = c.enter().unwrap();
            p.write(GuestVa(0x100000), &[44]).unwrap();
            for index in 0..count {
                let mut out = [0];
                p.read(GuestVa(0x100000 + index * 0x10000), &mut out)
                    .unwrap();
                assert_eq!(out, [44]);
            }
            p.exit();
            let s = seal(&c);
            assert_eq!(s.versions(), &[(b, 1)]);
            c.close(s).map_err(|e| e.1).unwrap();
        }
    }
}

#[test]
fn refreeze_replaces_topology_and_failed_edit_closes_admission() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(4096, backend);
        let b = m.allocate(4096).unwrap();
        let old = map(&m, b, 0x1000, 0, 4096, Protection::ReadWrite);
        let c = Coordinator::start(
            CheckedCanonicalPort::new(m.clone()),
            AddressMode::CheckedTranslated,
        )
        .unwrap();
        let mut s = seal(&c);
        let new = c
            .refreeze(&mut s, |memory| {
                assert!(matches!(c.enter(), Err(Error::Busy)));
                memory.unmap(old)?;
                Ok(memory.map(
                    ByteRange::new(GuestVa(0x2000), 4096)?,
                    b,
                    0,
                    Protection::ReadWrite,
                )?)
            })
            .unwrap();
        assert_ne!(new.generation(), old.generation());
        c.resume(s).map_err(|e| e.1).unwrap();
        let mut p = c.enter().unwrap();
        assert_eq!(
            p.write(GuestVa(0x1000), &[1]),
            Err(Error::Memory(MemoryError::OutOfBounds))
        );
        p.write(GuestVa(0x2000), &[44]).unwrap();
        p.exit();
        let mut s = seal(&c);
        assert_eq!(
            c.refreeze(&mut s, |memory| {
                memory.unmap(new)?;
                Err::<(), _>(Error::Range)
            }),
            Err(Error::Range)
        );
        assert_eq!(c.failure(), Some(Error::Range));
        assert_eq!(m.allocate(1), Err(MemoryError::Shutdown));
        assert!(matches!(c.resume(s), Err((_, Error::Closed))));
    }
}

#[test]
fn refreeze_preserves_external_pins_and_panic_is_terminal() {
    let m = Memory::with_backend(4096, Backend::Model);
    let b = m.allocate(4096).unwrap();
    let old = map(&m, b, 0x1000, 0, 4096, Protection::ReadWrite);
    let c = Coordinator::start(
        CheckedCanonicalPort::new(m.clone()),
        AddressMode::CheckedTranslated,
    )
    .unwrap();
    let mut s = seal(&c);
    let pin = m.snapshot_mappings(4).unwrap();
    c.refreeze(&mut s, |memory| {
        assert_eq!(memory.unmap(old), Err(MemoryError::Busy));
        Ok(())
    })
    .unwrap();
    drop(pin);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = c.refreeze::<()>(&mut s, |_| panic!("authored topology edit failure"));
    }));
    assert!(result.is_err());
    assert_eq!(c.failure(), Some(Error::ImportPanic));
    assert_eq!(
        m.write_exact(GuestVa(0x1000), &[0]),
        Err(MemoryError::Shutdown)
    );
}

#[test]
fn parked_stack_and_blocked_participants_prevent_refreeze() {
    use nw_exec::coordinator::{ImportId, Request};
    let m = Memory::with_backend(4096, Backend::Model);
    let b = m.allocate(4096).unwrap();
    map(&m, b, 0x1000, 0, 4096, Protection::ReadWrite);
    let c =
        Coordinator::start(CheckedCanonicalPort::new(m), AddressMode::CheckedTranslated).unwrap();
    let mut p = c.enter().unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            assert_eq!(
                p.call(Request {
                    import: ImportId(1),
                    args: [0; 6],
                    rsp: GuestVa(0x1000)
                }),
                Err(Error::Closed)
            );
            p.exit();
        });
        assert!(
            c.wait_for_request(Duration::from_secs(5))
                .unwrap()
                .is_request()
        );
        let mut s = seal(&c);
        assert_eq!(
            c.refreeze(&mut s, |_| panic!("must not edit live frames")),
            Err::<(), _>(Error::Busy)
        );
        let id = s.requests().next().unwrap().0;
        let wait = c.block(&mut s, id).unwrap();
        c.resume(s).map_err(|e| e.1).unwrap();
        let mut s = seal(&c);
        assert_eq!(
            c.refreeze(&mut s, |_| panic!("must not edit blocked frames")),
            Err::<(), _>(Error::Busy)
        );
        c.close(s).map_err(|e| e.1).unwrap();
        drop(wait);
        worker.join().unwrap();
    });
}

#[test]
fn reserved_participant_prevents_refreeze_until_released() {
    let m = Memory::with_backend(64, Backend::Model);
    let b = m.allocate(64).unwrap();
    map(&m, b, 0x1000, 0, 64, Protection::ReadWrite);
    let c =
        Coordinator::start(CheckedCanonicalPort::new(m), AddressMode::CheckedTranslated).unwrap();
    let mut sealed = seal(&c);
    let reserved = c.reserve(&sealed).unwrap();
    assert_eq!(
        c.refreeze(&mut sealed, |_| panic!(
            "reserved thread must retain its topology"
        )),
        Err::<(), _>(Error::Busy)
    );
    reserved.exit();
    c.refreeze(&mut sealed, |_| Ok(())).unwrap();
    c.close(sealed).map_err(|e| e.1).unwrap();
}
