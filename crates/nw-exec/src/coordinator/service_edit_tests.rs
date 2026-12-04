//! Authored checks of [`Coordinator::edit_service`] (#131): a service edits
//! topology while its caller stays parked, the caller then sees the fresh
//! epoch, and every failure ends the session. Addresses are synthetic.
use super::*;
use nw_memory::{Backend, ByteRange, Error as MemoryError, GuestVa, Memory, Protection};
use std::time::Duration;

fn memory(backend: Backend) -> (Memory, nw_memory::BackingId) {
    // A native port places guest addresses at the same host addresses.
    let at = match backend {
        Backend::Host => 0x0000_0051_0000_0000,
        _ => 0x1000,
    };
    let memory = Memory::with_backend(1 << 16, backend);
    let backing = memory.allocate(8192).unwrap();
    memory
        .map(
            ByteRange::new(GuestVa(at), 4096).unwrap(),
            backing,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    (memory, backing)
}
fn seal<P: MemoryPort>(c: &Coordinator<P>) -> Sealed {
    c.seal(c.quiesce(Duration::from_secs(5)).unwrap())
        .map_err(|e| e.1)
        .unwrap()
}
fn request() -> Request {
    Request {
        import: ImportId(1),
        args: [0; 6],
        rsp: GuestVa(0x1000),
    }
}

#[test]
fn parked_caller_sees_the_alias_its_service_mapped() {
    let (m, b) = memory(Backend::Model);
    let c = Coordinator::start(
        CheckedCanonicalPort::new(m.clone()),
        AddressMode::CheckedTranslated,
    )
    .unwrap();
    let mut p = c.enter().unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            assert_eq!(p.call(request()), Ok(Reply::Return { rax: 7, rdx: 0 }));
            // The alias the service mapped shares the first page's bytes.
            let mut out = [0; 4];
            p.read(GuestVa(0x4000), &mut out).unwrap();
            p.write(GuestVa(0x4000), &[9]).unwrap();
            p.exit();
            out
        });
        assert!(
            c.wait_for_request(Duration::from_secs(5))
                .unwrap()
                .is_request()
        );
        let mut s = seal(&c);
        c.service(&mut s, |a| a.write(GuestVa(0x1000), &[1, 2, 3, 4]))
            .unwrap();
        let epoch = s.epoch;
        let (id, _) = s.requests().next().unwrap();
        let mapping = c
            .edit_service(&mut s, |memory| {
                assert!(matches!(c.enter(), Err(Error::Busy)));
                Ok(memory.map(
                    ByteRange::new(GuestVa(0x4000), 4096)?,
                    b,
                    0,
                    Protection::ReadWrite,
                )?)
            })
            .unwrap();
        assert_ne!(s.epoch, epoch);
        // Service access and the reply use the fresh epoch.
        let mut out = [0; 4];
        c.service(&mut s, |a| a.read(GuestVa(0x4000), &mut out))
            .unwrap();
        assert_eq!(out, [1, 2, 3, 4]);
        c.respond(&mut s, id, Reply::Return { rax: 7, rdx: 0 })
            .unwrap();
        c.resume(s).map_err(|e| e.1).unwrap();
        assert_eq!(worker.join().unwrap(), [1, 2, 3, 4]);
        let s = seal(&c);
        c.close(s).map_err(|e| e.1).unwrap();
        let mut byte = [0];
        m.read_exact(GuestVa(0x1000), &mut byte).unwrap();
        assert_eq!(byte, [9]);
        m.unmap(mapping).unwrap();
    });
}

#[test]
fn native_ports_refuse_before_editing_and_failures_are_terminal() {
    let (m, _) = memory(Backend::Host);
    let c = Coordinator::start(
        CheckedCanonicalPort::native(m.clone()),
        AddressMode::ExactNative,
    )
    .unwrap();
    let mut s = seal(&c);
    let epoch = s.epoch;
    assert_eq!(
        c.edit_service(&mut s, |_| -> Result<(), Error> {
            panic!("a native port must not edit")
        }),
        Err(Error::UnsupportedProfile)
    );
    assert_eq!((c.failure(), s.epoch), (None, epoch));
    c.close(s).map_err(|e| e.1).unwrap();

    for panics in [false, true] {
        let (m, _) = memory(Backend::Model);
        let c = Coordinator::start(
            CheckedCanonicalPort::new(m.clone()),
            AddressMode::CheckedTranslated,
        )
        .unwrap();
        let mut s = seal(&c);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            c.edit_service::<()>(&mut s, |_| {
                if panics {
                    panic!("authored service edit failure");
                }
                Err(Error::Range)
            })
        }));
        let expected = if panics {
            assert!(result.is_err());
            Error::ImportPanic
        } else {
            assert_eq!(result.unwrap(), Err(Error::Range));
            Error::Range
        };
        assert_eq!(c.failure(), Some(expected));
        assert_eq!(m.allocate(1), Err(MemoryError::Shutdown));
        assert!(matches!(c.resume(s), Err((_, Error::Closed))));
    }
}

#[test]
fn edits_need_a_sealed_epoch_of_this_coordinator() {
    let (m, _) = memory(Backend::Model);
    let c = Coordinator::start(
        CheckedCanonicalPort::new(m.clone()),
        AddressMode::CheckedTranslated,
    )
    .unwrap();
    let (other, _) = memory(Backend::Model);
    let d = Coordinator::start(
        CheckedCanonicalPort::new(other),
        AddressMode::CheckedTranslated,
    )
    .unwrap();
    let mut foreign = seal(&d);
    assert_eq!(
        c.edit_service(&mut foreign, |_| -> Result<(), Error> {
            panic!("foreign token")
        }),
        Err(Error::StaleCapability)
    );
    let mut s = seal(&c);
    let mut stale = Sealed {
        coordinator: s.coordinator,
        epoch: s.epoch,
        versions: Vec::new(),
        requests: Vec::new(),
    };
    c.edit_service(&mut s, |_| Ok(())).unwrap();
    // The old token names an epoch the edit replaced.
    assert_eq!(
        c.edit_service(&mut stale, |_| -> Result<(), Error> {
            panic!("stale token")
        }),
        Err(Error::StaleCapability)
    );
    assert_eq!(c.failure(), None);
    c.close(s).map_err(|e| e.1).unwrap();
    d.close(foreign).map_err(|e| e.1).unwrap();
}
