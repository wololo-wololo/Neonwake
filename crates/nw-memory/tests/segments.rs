use nw_memory::{Backend, ByteRange, Error, GuestVa, Memory, Protection};
fn range(start: u64, size: u64) -> ByteRange {
    ByteRange::new(GuestVa(start), size).unwrap()
}

#[test]
fn segmented_copies_validate_every_mapping_before_modification() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(16, backend);
        let a = m.allocate(8).unwrap();
        let b = m.allocate(8).unwrap();
        let first = m.map(range(10, 4), a, 1, Protection::ReadWrite).unwrap();
        let second = m.map(range(14, 4), b, 2, Protection::Read).unwrap();
        assert_eq!(m.resolve(range(12, 4)), Err(Error::OutOfBounds));
        assert_eq!(
            m.write_exact(GuestVa(10), b"abcdefgh"),
            Err(Error::Permission)
        );
        let mut bytes = [9; 8];
        m.read_exact(GuestVa(10), &mut bytes).unwrap();
        assert_eq!(bytes, [0; 8]);
        m.protect(second, Protection::ReadWrite).unwrap();
        m.write_exact(GuestVa(10), b"abcdefgh").unwrap();
        m.read_exact(GuestVa(10), &mut bytes).unwrap();
        assert_eq!(&bytes, b"abcdefgh");
        let lease = m.lease(second).unwrap();
        assert_eq!(m.write_exact(GuestVa(10), &[0; 8]), Err(Error::Busy));
        drop(lease);
        assert_eq!(m.write_exact(GuestVa(10), &[0; 9]), Err(Error::OutOfBounds));
        assert_eq!(m.read_exact(GuestVa(10), &mut []), Err(Error::EmptyRange));
        let mut invalid = [99; 9];
        assert_eq!(
            m.read_exact(GuestVa(10), &mut invalid),
            Err(Error::OutOfBounds)
        );
        assert_eq!(invalid, [99; 9]);
        m.read_exact(GuestVa(10), &mut bytes).unwrap();
        assert_eq!(&bytes, b"abcdefgh");
        assert_eq!(m.lease(first).unwrap().backing_version().unwrap().1, 1);
        m.unmap(first).unwrap();
        let replacement = m.map(range(10, 4), a, 0, Protection::Read).unwrap();
        assert_eq!(
            m.validate_fault(GuestVa(10), first.generation().diagnostic_value()),
            Err(Error::StaleMapping)
        );
        assert_eq!(
            m.validate_fault(GuestVa(10), replacement.generation().diagnostic_value()),
            Ok(replacement)
        );
        m.shutdown().unwrap();
    }
}

#[test]
fn same_backing_adjacent_aliases_do_not_deadlock_and_commit_once() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(8, backend);
        let b = m.allocate(8).unwrap();
        let first = m.map(range(0, 4), b, 0, Protection::ReadWrite).unwrap();
        m.map(range(4, 4), b, 2, Protection::ReadWrite).unwrap();
        m.write_exact(GuestVa(0), b"abcdefgh").unwrap();
        let mut bytes = [0; 8];
        m.read_exact(GuestVa(0), &mut bytes).unwrap();
        // Guest-address order defines overlapping destination alias writes.
        assert_eq!(&bytes, b"abefefgh");
        assert_eq!(m.lease(first).unwrap().backing_version().unwrap().1, 1);
        assert_eq!(m.dirty_ranges(b).unwrap(), vec![(0, 6)]);
    }
}
