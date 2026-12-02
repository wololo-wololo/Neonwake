use nw_memory::*;

#[test]
fn independent_completions_may_retire_out_of_order_and_accounting_returns_to_zero() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(6, backend);
        let a = m.allocate(3).unwrap();
        let b = m.allocate(3).unwrap();
        let ma = m.map(range(0, 3), a, 0, Protection::ReadWrite).unwrap();
        let mb = m.map(range(3, 3), b, 0, Protection::ReadWrite).unwrap();
        let mut first = m
            .begin_publication(ma, ma.range(), 0)
            .unwrap()
            .submit()
            .unwrap();
        let mut second = m
            .begin_publication(mb, mb.range(), 0)
            .unwrap()
            .submit()
            .unwrap();
        second.publish(b"two").unwrap();
        first.publish(b"one").unwrap();
        let mut bytes = [0; 6];
        m.read_exact(GuestVa(0), &mut bytes).unwrap();
        assert_eq!(&bytes, b"onetwo");
        let stats = m.stats().unwrap();
        assert_eq!(stats.logical_bytes, 6);
        assert_eq!(stats.backings, 2);
        assert_eq!(stats.mappings, 2);
        if backend == Backend::Host {
            assert_eq!(stats.rounded_backing_bytes, nw_host::page_size() * 2);
            assert_eq!(stats.mapped_view_bytes, nw_host::page_size() * 2);
        }
        m.shutdown().unwrap();
        assert_eq!(m.stats().unwrap(), MemoryStats::default());
    }
}

#[test]
fn outstanding_publications_have_a_fixed_queue_limit() {
    let m = Memory::with_backend(1025, Backend::Model);
    let mut pending = Vec::new();
    for i in 0..1025 {
        let b = m.allocate(1).unwrap();
        let view = m.map(range(i, 1), b, 0, Protection::ReadWrite).unwrap();
        if i < 1024 {
            pending.push(m.begin_publication(view, view.range(), 0).unwrap());
        } else {
            assert!(matches!(
                m.begin_publication(view, view.range(), 0),
                Err(Error::Capacity)
            ));
        }
    }
    assert_eq!(m.pending_operations(), Ok(1024));
    drop(pending);
    assert_eq!(m.pending_operations(), Ok(0));
    m.shutdown().unwrap();
}
fn range(a: u64, n: u64) -> ByteRange {
    ByteRange::new(GuestVa(a), n).unwrap()
}

#[test]
fn publication_retains_resources_and_changes_only_produced_bytes() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(32, backend);
        let b = m.allocate(16).unwrap();
        let a = m.map(range(100, 16), b, 0, Protection::ReadWrite).unwrap();
        let alias = m.map(range(200, 8), b, 4, Protection::ReadWrite).unwrap();
        let mut cpu = m.lease(a).unwrap();
        cpu.write(GuestVa(100), &[1; 16]).unwrap();
        drop(cpu);
        let p = m.begin_publication(alias, range(202, 2), 1).unwrap();
        assert!(matches!(m.try_lease(a), Err(Error::Busy)));
        assert_eq!(m.unmap(a), Err(Error::Busy));
        assert_eq!(m.protect(alias, Protection::Read), Err(Error::Busy));
        let mut completion = p.submit().unwrap();
        assert_eq!(completion.publish(&[9]), Err(Error::OutOfBounds));
        assert_eq!(m.pending_operations().unwrap(), 1);
        completion.publish(&[7, 8]).unwrap();
        assert_eq!(completion.publish(&[7, 8]), Err(Error::InvalidOperation));
        let mut bytes = [0; 16];
        m.lease_read(a)
            .unwrap()
            .read(GuestVa(100), &mut bytes)
            .unwrap();
        assert_eq!(bytes, [1, 1, 1, 1, 1, 1, 7, 8, 1, 1, 1, 1, 1, 1, 1, 1]);
        assert!(matches!(
            m.begin_publication(a, range(100, 1), 1),
            Err(Error::Conflict)
        ));
        assert_eq!(m.dirty_ranges(b).unwrap(), vec![(0, 16)]);
        m.shutdown().unwrap();
        assert_eq!(m.allocated_bytes().unwrap(), 0);
    }
}

#[test]
fn unsubmitted_cancel_and_shutdown_require_confirmed_retirement() {
    let m = Memory::new(16);
    let b = m.allocate(16).unwrap();
    let a = m.map(range(0, 16), b, 0, Protection::ReadWrite).unwrap();
    drop(m.begin_publication(a, range(0, 2), 0).unwrap());
    assert_eq!(m.pending_operations().unwrap(), 0);
    let mut c = m
        .begin_publication(a, range(0, 2), 0)
        .unwrap()
        .submit()
        .unwrap();
    assert_eq!(m.shutdown(), Err(Error::Busy));
    assert!(matches!(m.lease(a), Err(Error::Shutdown)));
    c.publish(&[3, 4]).unwrap();
    m.shutdown().unwrap();
    m.shutdown().unwrap();
}

#[test]
fn dropped_submitted_authority_is_not_completion() {
    let m = Memory::new(8);
    let b = m.allocate(8).unwrap();
    let a = m.map(range(0, 8), b, 0, Protection::ReadWrite).unwrap();
    drop(
        m.begin_publication(a, range(0, 8), 0)
            .unwrap()
            .submit()
            .unwrap(),
    );
    assert_eq!(m.pending_operations().unwrap(), 1);
    assert_eq!(m.shutdown(), Err(Error::Busy));
}

#[test]
fn independent_backings_progress_and_read_leases_coexist() {
    let m = Memory::new(16);
    let a = m.allocate(8).unwrap();
    let b = m.allocate(8).unwrap();
    let ma = m.map(range(0, 8), a, 0, Protection::ReadWrite).unwrap();
    let mb = m.map(range(10, 8), b, 0, Protection::ReadWrite).unwrap();
    let first = m.lease_read(ma).unwrap();
    let second = m.lease_read(ma).unwrap();
    assert!(matches!(m.try_lease(ma), Err(Error::Busy)));
    m.try_lease(mb).unwrap().write(GuestVa(10), &[7]).unwrap();
    drop(first);
    drop(second);
    m.try_lease(ma).unwrap();
}

#[test]
fn failed_host_allocation_rolls_back_reserved_budget() {
    let m = Memory::new(usize::MAX);
    assert!(m.allocate(usize::MAX).is_err());
    assert_eq!(m.allocated_bytes().unwrap(), 0);
    assert!(m.allocate(4).is_ok());
}

#[test]
fn deterministic_alias_sequence_matches_independent_byte_oracle() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(64, backend);
        let b = m.allocate(64).unwrap();
        let a = m.map(range(0, 64), b, 0, Protection::ReadWrite).unwrap();
        let alias = m.map(range(100, 32), b, 16, Protection::ReadWrite).unwrap();
        let mut expected = [0u8; 64];
        let mut seed = 0x1872_u64;
        for _ in 0..2000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let offset = (seed as usize) % 32;
            let value = (seed >> 32) as u8;
            m.lease(alias)
                .unwrap()
                .write(GuestVa(100 + offset as u64), &[value])
                .unwrap();
            expected[16 + offset] = value;
            let mut actual = [0; 64];
            m.lease_read(a)
                .unwrap()
                .read(GuestVa(0), &mut actual)
                .unwrap();
            assert_eq!(actual, expected);
        }
    }
}

#[test]
fn publication_revalidates_omitted_alias_permissions_generations_and_backings() {
    for backend in [Backend::Model, Backend::Host] {
        let m = Memory::with_backend(256, backend);
        let id = m.allocate(64).unwrap();
        let a = m.map(range(0, 64), id, 0, Protection::ReadWrite).unwrap();
        let alias = m.map(range(128, 64), id, 0, Protection::Read).unwrap();
        let outputs = [(a, a.range())];
        assert!(matches!(
            m.begin_publication_ranges_checked(&outputs, 0, &[(alias, Protection::ReadWrite)]),
            Err(Error::Permission)
        ));
        let p = m
            .begin_publication_ranges_checked(&outputs, 0, &[(alias, Protection::Read)])
            .unwrap();
        assert_eq!(m.unmap(alias), Err(Error::Busy));
        drop(p);
        m.protect(alias, Protection::ReadWrite).unwrap();
        let p = m
            .begin_publication_ranges_checked(&outputs, 0, &[(alias, Protection::ReadWrite)])
            .unwrap();
        drop(p);
        m.unmap(alias).unwrap();
        let replacement = m.map(alias.range(), id, 0, Protection::ReadWrite).unwrap();
        assert!(matches!(
            m.begin_publication_ranges_checked(&outputs, 0, &[(alias, Protection::ReadWrite)]),
            Err(Error::StaleMapping)
        ));
        m.protect(replacement, Protection::None).unwrap();
        assert!(matches!(
            m.begin_publication_ranges_checked(&outputs, 0, &[(replacement, Protection::Read)]),
            Err(Error::Permission)
        ));
        let other = m.allocate(64).unwrap();
        let foreign = m
            .map(range(256, 64), other, 0, Protection::ReadWrite)
            .unwrap();
        assert!(matches!(
            m.begin_publication_ranges_checked(&outputs, 0, &[(foreign, Protection::Read)]),
            Err(Error::Overlap)
        ));
        assert_eq!(m.pending_operations(), Ok(0));
        assert!(m.try_lease(a).is_ok());
        for n in [1, 8, 64] {
            let required = vec![(a, Protection::ReadWrite); n];
            drop(
                m.begin_publication_ranges_checked(&outputs, 0, &required)
                    .unwrap(),
            );
        }
        assert!(matches!(
            m.begin_publication_ranges_checked(&outputs, 0, &[(a, Protection::Read); 65]),
            Err(Error::Capacity)
        ));
    }
}
