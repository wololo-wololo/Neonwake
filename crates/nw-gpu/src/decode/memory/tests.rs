use super::*;
use nw_memory::{Error, Mapping};

fn mapped(
    m: &Memory,
    backing: BackingId,
    start: u64,
    len: u64,
    offset: usize,
    p: Protection,
) -> Mapping {
    m.map(range(start, len).unwrap(), backing, offset as u64, p)
        .unwrap()
}

#[test]
fn canonical_ranges_distinguish_backings_and_disjoint_offsets() {
    let m = Memory::new(64);
    let a = m.allocate(32).unwrap();
    let b = m.allocate(32).unwrap();
    mapped(&m, a, 0x1000, 16, 0, Protection::ReadWrite);
    mapped(&m, a, 0x2000, 16, 8, Protection::ReadWrite);
    mapped(&m, b, 0x3000, 16, 0, Protection::ReadWrite);
    let mut d = CommandMemory::new(&m).unwrap();
    d.fetch(range(0x1000, 12).unwrap(), &mut [0; 12]).unwrap();
    d.record(range(0x3000, 12).unwrap()).unwrap(); // different backing
    d.record(range(0x2004, 4).unwrap()).unwrap(); // touching, not overlapping
    assert_eq!(
        d.record(range(0x2000, 4).unwrap()),
        Err(Reason::WritesCommands { address: 0x2000 })
    );
}

#[test]
fn fragmented_fetch_and_write_check_every_view_and_offset() {
    let m = Memory::new(32);
    let a = m.allocate(16).unwrap();
    let b = m.allocate(16).unwrap();
    mapped(&m, a, 0x1000, 4, 4, Protection::ReadWrite);
    mapped(&m, b, 0x1004, 4, 8, Protection::ReadWrite);
    mapped(&m, b, 0x2000, 16, 0, Protection::ReadWrite);
    m.write_exact(GuestVa(0x1000), &[1, 2, 3, 4, 5, 6, 7, 8])
        .unwrap();
    let mut d = CommandMemory::new(&m).unwrap();
    let mut bytes = [0; 8];
    d.fetch(range(0x1000, 8).unwrap(), &mut bytes).unwrap();
    assert_eq!(bytes, [1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(
        d.record(range(0x2000, 16).unwrap()),
        Err(Reason::WritesCommands { address: 0x2008 })
    );
    drop(d);
    let mut d = CommandMemory::new(&m).unwrap();
    d.record(range(0x2008, 4).unwrap()).unwrap();
    assert_eq!(
        d.fetch(range(0x1000, 8).unwrap(), &mut bytes),
        Err(Reason::GpuProducedCommands { address: 0x1004 })
    );
    drop(d);
    // The inverse: a destination spanning two views must check its second.
    let mut d = CommandMemory::new(&m).unwrap();
    d.fetch(range(0x2008, 4).unwrap(), &mut [0; 4]).unwrap();
    assert_eq!(
        d.record(range(0x1000, 8).unwrap()),
        Err(Reason::WritesCommands { address: 0x1004 })
    );
}

#[test]
fn holes_permissions_and_pending_writers_fail_without_waiting() {
    let m = Memory::new(32);
    let b = m.allocate(32).unwrap();
    let rw = mapped(&m, b, 0x1000, 4, 0, Protection::ReadWrite);
    mapped(&m, b, 0x1008, 4, 8, Protection::None);
    mapped(&m, b, 0x2000, 4, 0, Protection::Read);
    let mut d = CommandMemory::new(&m).unwrap();
    for (addr, len, error) in [
        (0x1000, 8, Error::OutOfBounds),
        (0x1008, 4, Error::Permission),
    ] {
        assert!(
            matches!(d.fetch(range(addr, len).unwrap(), &mut [0; 8]), Err(Reason::Memory { error: e, .. }) if e == error)
        );
    }
    assert_eq!(
        d.record(range(0x2000, 4).unwrap()),
        Err(Reason::Memory {
            address: 0x2000,
            error: Error::Permission
        })
    );
    let writer = m.try_lease(rw).unwrap();
    assert_eq!(
        d.fetch(range(0x1000, 4).unwrap(), &mut [0; 4]),
        Err(Reason::Memory {
            address: 0x1000,
            error: Error::Busy
        })
    );
    drop(writer);
    d.fetch(range(0x2000, 4).unwrap(), &mut [0; 4]).unwrap();
    assert!(matches!(m.try_lease(rw), Err(Error::Busy)));
    assert_eq!(m.unmap(rw), Err(Error::Busy));
    assert_eq!(m.protect(rw, Protection::Read), Err(Error::Busy));
    drop(d);
    m.try_lease(rw)
        .unwrap()
        .write(GuestVa(0x1000), &[9; 4])
        .unwrap();
    m.unmap(rw).unwrap();
}

#[test]
fn span_budget_and_growth_are_measured_before_work() {
    for n in [256, 1024, 4096] {
        let m = Memory::new(n * 4);
        let b = m.allocate(n * 4).unwrap();
        for i in 0..n {
            mapped(
                &m,
                b,
                0x1000 + (i * 4) as u64,
                4,
                i * 4,
                Protection::ReadWrite,
            );
        }
        let mut d = CommandMemory::new(&m).unwrap();
        d.fetch(range(0x1000, (n * 4) as u64).unwrap(), &mut vec![0; n * 4])
            .unwrap();
        assert_eq!(d.translated, n);
        assert_eq!(d.leases.len(), n);
        println!(
            "views={n} spans={} read_leases={} copied_bytes={}",
            d.translated,
            d.leases.len(),
            n * 4
        );
    }
    let m = Memory::new(4);
    let b = m.allocate(4).unwrap();
    mapped(&m, b, 0x1000, 4, 0, Protection::ReadWrite);
    let mut d = CommandMemory::new(&m).unwrap();
    for _ in 0..MAX_TRANSLATED_SPANS {
        d.record(range(0x1000, 4).unwrap()).unwrap();
    }
    assert_eq!(d.translated, MAX_TRANSLATED_SPANS);
    assert_eq!(d.record(range(0x1000, 4).unwrap()), Err(Reason::Budget));
    assert_eq!(d.translated, MAX_TRANSLATED_SPANS);
}

#[test]
fn mapping_budget_is_checked_before_snapshot() {
    let m = Memory::new(1);
    let b = m.allocate(1).unwrap();
    for i in 0..MAX_MAPPINGS {
        mapped(&m, b, i as u64 * 2, 1, 0, Protection::ReadWrite);
    }
    drop(CommandMemory::new(&m).unwrap());
    mapped(&m, b, MAX_MAPPINGS as u64 * 2, 1, 0, Protection::ReadWrite);
    assert!(matches!(CommandMemory::new(&m), Err(Reason::Budget)));
}
