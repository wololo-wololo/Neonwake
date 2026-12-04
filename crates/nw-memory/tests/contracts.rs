macro_rules! corpus {
    ($name:ident, $api:path, $factory:expr) => {
        mod $name {
            use $api as api;
            fn memory(limit: usize) -> api::Memory {
                ($factory)(limit)
            }
            use api::{ByteRange, Error, GuestVa, Protection};

            fn range(start: u64, size: u64) -> ByteRange {
                ByteRange::new(GuestVa(start), size).unwrap()
            }

            #[test]
            fn handles_from_another_memory_service_are_rejected() {
                let a = memory(8);
                let b = memory(8);
                let ba = a.allocate(8).unwrap();
                let bb = b.allocate(8).unwrap();
                let ma = a.map(range(0, 8), ba, 0, Protection::ReadWrite).unwrap();
                let mb = b.map(range(0, 8), bb, 0, Protection::ReadWrite).unwrap();
                assert!(matches!(b.lease(ma), Err(Error::StaleMapping)));
                assert_eq!(b.unmap(ma), Err(Error::StaleMapping));
                assert_eq!(b.free(ba), Err(Error::UnknownBacking));
                assert!(b.lease(mb).is_ok());
            }

            #[test]
            fn overlapping_aliases_share_bytes_and_versions() {
                let memory = memory(16);
                let backing = memory.allocate(16).unwrap();
                let a = memory
                    .map(range(0x1000, 16), backing, 0, Protection::ReadWrite)
                    .unwrap();
                let b = memory
                    .map(range(0x2000, 8), backing, 4, Protection::ReadWrite)
                    .unwrap();
                let mut lease = memory.lease(a).unwrap();
                lease.write(GuestVa(0x1000), &[1; 16]).unwrap();
                drop(lease);
                let mut alias = memory.lease(b).unwrap();
                alias.write(GuestVa(0x2002), &[7, 8]).unwrap();
                assert_eq!(alias.backing_version().unwrap(), (backing, 2));
                drop(alias);
                let mut bytes = [0; 16];
                memory
                    .lease(a)
                    .unwrap()
                    .read(GuestVa(0x1000), &mut bytes)
                    .unwrap();
                assert_eq!(bytes, [1, 1, 1, 1, 1, 1, 7, 8, 1, 1, 1, 1, 1, 1, 1, 1]);
            }

            #[test]
            fn remap_rejects_stale_handles_and_free_rejects_live_aliases() {
                let memory = memory(8);
                let backing = memory.allocate(8).unwrap();
                let old = memory
                    .map(range(100, 8), backing, 0, Protection::ReadWrite)
                    .unwrap();
                assert_eq!(memory.free(backing), Err(Error::BackingInUse));
                memory.unmap(old).unwrap();
                let new = memory
                    .map(range(100, 8), backing, 0, Protection::Read)
                    .unwrap();
                assert_ne!(old.generation(), new.generation());
                assert!(matches!(memory.lease(old), Err(Error::StaleMapping)));
                assert_eq!(memory.unmap(old), Err(Error::StaleMapping));
                assert_eq!(
                    memory.protect(old, Protection::ReadWrite),
                    Err(Error::StaleMapping)
                );
                assert_eq!(memory.protection(old), Err(Error::StaleMapping));
                assert_eq!(memory.protection(new), Ok(Protection::Read));
                memory.unmap(new).unwrap();
                memory.free(backing).unwrap();
                let replacement = memory.allocate(8).unwrap();
                assert_ne!(backing, replacement);
                assert_eq!(
                    memory.map(range(100, 8), backing, 0, Protection::Read),
                    Err(Error::UnknownBacking)
                );
            }

            #[test]
            fn permissions_and_failed_writes_preserve_data() {
                let memory = memory(8);
                let backing = memory.allocate(8).unwrap();
                let m = memory
                    .map(range(20, 8), backing, 0, Protection::Read)
                    .unwrap();
                assert_eq!(memory.protection(m), Ok(Protection::Read));
                assert_eq!(
                    memory.lease(m).unwrap().write(GuestVa(20), &[9]),
                    Err(Error::Permission)
                );
                memory.protect(m, Protection::ReadWrite).unwrap();
                assert_eq!(memory.protection(m), Ok(Protection::ReadWrite));
                let mut lease = memory.lease(m).unwrap();
                assert_eq!(lease.write(GuestVa(27), &[1, 2]), Err(Error::OutOfBounds));
                assert_eq!(lease.backing_version().unwrap().1, 0);
                let mut bytes = [9; 8];
                lease.read(GuestVa(20), &mut bytes).unwrap();
                assert_eq!(bytes, [0; 8]);
                drop(lease);
                memory.protect(m, Protection::None).unwrap();
                assert_eq!(memory.protection(m), Ok(Protection::None));
                assert_eq!(
                    memory.lease(m).unwrap().read(GuestVa(20), &mut [0]),
                    Err(Error::Permission)
                );
            }

            #[test]
            fn checked_ranges_capacity_and_overlap_are_transactional() {
                assert_eq!(ByteRange::new(GuestVa(u64::MAX), 1), Err(Error::Overflow));
                assert_eq!(ByteRange::new(GuestVa(0), 0), Err(Error::EmptyRange));
                let memory = memory(8);
                assert_eq!(memory.allocate(9), Err(Error::Capacity));
                let backing = memory.allocate(8).unwrap();
                assert_eq!(
                    memory.map(range(10, 4), backing, u64::MAX, Protection::Read),
                    Err(Error::Overflow)
                );
                assert_eq!(
                    memory.map(range(10, 4), backing, 5, Protection::Read),
                    Err(Error::OutOfBounds)
                );
                let m = memory
                    .map(range(10, 4), backing, 0, Protection::Read)
                    .unwrap();
                assert_eq!(
                    memory.map(range(12, 4), backing, 0, Protection::Read),
                    Err(Error::Overlap)
                );
                let adjacent = memory
                    .map(range(14, 4), backing, 4, Protection::Read)
                    .unwrap();
                assert_eq!(
                    memory.lease(m).unwrap().read(GuestVa(13), &mut [0; 2]),
                    Err(Error::OutOfBounds)
                );
                memory.unmap(m).unwrap();
                memory.unmap(adjacent).unwrap();
                memory.free(backing).unwrap();
                assert!(memory.allocate(8).is_ok());
            }

            #[test]
            fn concurrent_alias_transactions_do_not_lose_updates() {
                let memory = memory(8);
                let backing = memory.allocate(8).unwrap();
                let a = memory
                    .map(range(0, 8), backing, 0, Protection::ReadWrite)
                    .unwrap();
                let b = memory
                    .map(range(100, 8), backing, 0, Protection::ReadWrite)
                    .unwrap();
                std::thread::scope(|scope| {
                    for mapping in [a, b] {
                        let mem = &memory;
                        scope.spawn(move || {
                            for _ in 0..1000 {
                                let mut lease = mem.lease(mapping).unwrap();
                                let mut bytes = [0; 8];
                                lease.read(mapping.range().start(), &mut bytes).unwrap();
                                let value = u64::from_le_bytes(bytes) + 1;
                                lease
                                    .write(mapping.range().start(), &value.to_le_bytes())
                                    .unwrap();
                            }
                        });
                    }
                });
                let mut bytes = [0; 8];
                let lease = memory.lease(a).unwrap();
                lease.read(GuestVa(0), &mut bytes).unwrap();
                assert_eq!(u64::from_le_bytes(bytes), 2000);
                assert_eq!(lease.backing_version().unwrap().1, 2000);
            }
        }
    };
}
corpus!(host, nw_memory, nw_memory::Memory::new);
corpus!(model, nw_memory, |limit| nw_memory::Memory::with_backend(
    limit,
    nw_memory::Backend::Model
));
