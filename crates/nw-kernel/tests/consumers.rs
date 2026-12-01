//! Logical fixture IDs are rebuilt into opaque handles on every replay.
use nw_kernel::{Kernel, Reset, Service, lookup_import};
use nw_memory::{Backend, ByteRange, Error, GuestVa, Memory, Protection};
use std::{sync::mpsc, time::Duration};

fn range(start: u64, size: u64) -> ByteRange {
    ByteRange::new(GuestVa(start), size).unwrap()
}

fn replay(backend: Backend) -> Vec<u8> {
    let m = Memory::with_backend(32, backend);
    let k = Kernel::new(true);
    let s = k.services();
    let backing = m.allocate(32).unwrap();
    let producer_view = m
        .map(range(0x1000, 32), backing, 0, Protection::ReadWrite)
        .unwrap();
    let consumer_view = m
        .map(range(0x2000, 16), backing, 8, Protection::Read)
        .unwrap();
    m.write_exact(GuestVa(0x1000), &[0x11; 32]).unwrap();
    let version = m
        .lease_read(producer_view)
        .unwrap()
        .backing_version()
        .unwrap()
        .1;
    let publication = m
        .begin_publication(producer_view, range(0x100a, 4), version)
        .unwrap();
    let mut completion = publication.submit().unwrap();
    let event = s.event(Reset::Manual, false).unwrap();
    let (observed, observation) = mpsc::channel();
    let producer = k
        .spawn(move |c| {
            c.services().wait_event(event, None, None)?;
            completion.publish(&[3, 5, 7, 9]).unwrap();
            observed.send(()).unwrap();
            Ok(4)
        })
        .unwrap();
    assert_eq!(m.unmap(consumer_view), Err(Error::Busy));
    assert!(matches!(m.try_lease(consumer_view), Err(Error::Busy)));
    s.signal(event).unwrap();
    observation.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(s.join(producer, None), Ok(4));
    let mut result = vec![0; 16];
    m.read_exact(GuestVa(0x2000), &mut result).unwrap();
    assert_eq!(m.pending_operations(), Ok(0));
    k.shutdown(Duration::from_secs(5)).unwrap();
    m.shutdown().unwrap();
    assert_eq!(m.allocated_bytes(), Ok(0));
    result
}

#[test]
fn replay_producer_publishes_to_the_same_canonical_service() {
    let expected = vec![
        0x11, 0x11, 3, 5, 7, 9, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11,
    ];
    assert_eq!(replay(Backend::Model), expected);
    assert_eq!(replay(Backend::Host), expected);
}

#[test]
fn loader_consumer_copies_relocates_and_protects_without_kernel_callbacks() {
    for backend in [Backend::Model, Backend::Host] {
        assert_eq!(lookup_import("nw.memory"), Ok(Service::Memory));
        let m = Memory::with_backend(32, backend);
        let image = m.allocate(32).unwrap();
        let header = m
            .map(range(0x4000, 16), image, 0, Protection::ReadWrite)
            .unwrap();
        let data = m
            .map(range(0x4010, 16), image, 16, Protection::ReadWrite)
            .unwrap();
        m.write_exact(GuestVa(0x4000), &[0x42; 32]).unwrap();
        // A relocation crossing two logical segments uses the transactional API.
        m.write_exact(GuestVa(0x400c), &0x4018u64.to_le_bytes())
            .unwrap();
        m.protect(header, Protection::Read).unwrap();
        let mut relocated = [0; 8];
        m.read_exact(GuestVa(0x400c), &mut relocated).unwrap();
        assert_eq!(u64::from_le_bytes(relocated), 0x4018);
        assert_eq!(
            m.write_exact(GuestVa(0x400c), &[0; 8]),
            Err(Error::Permission)
        );
        let mut preserved = [0; 8];
        m.read_exact(GuestVa(0x400c), &mut preserved).unwrap();
        assert_eq!(preserved, relocated);
        m.unmap(header).unwrap();
        m.unmap(data).unwrap();
        m.free(image).unwrap();
    }
}
