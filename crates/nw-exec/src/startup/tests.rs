use super::*;
use nw_memory::{Backend, ByteRange, Protection};

/// One read-only code range above the authored 64 MiB cap, on the model
/// backend: `from_ranges` keeps its old cap, the explicit limit admits it,
/// and admission still takes one lease per range (no byte work).
#[test]
fn explicit_code_limit_admits_a_range_above_the_authored_cap() {
    let size = (64 << 20) + LAYOUT;
    let memory = Memory::with_backend(size, Backend::Model);
    let backing = memory.allocate(size).unwrap();
    let range = ByteRange::new(GuestVa(0x4000_0000), size as u64).unwrap();
    memory.map(range, backing, 0, Protection::Read).unwrap();
    assert_eq!(
        Machine::from_ranges(&memory, &[range], &[]).map(|_| ()),
        Err(crate::Error::Limit)
    );
    assert_eq!(
        Machine::with_limit(&memory, &[range], &[], size as u64 - 1).map(|_| ()),
        Err(crate::Error::Limit)
    );
    let machine = Machine::with_limit(&memory, &[range], &[], MAX_CODE_BYTES).unwrap();
    assert!(
        machine
            .check_entry(GuestVa(0x4000_0000 + size as u64 - 1))
            .is_ok()
    );
    assert!(
        machine
            .check_entry(GuestVa(0x4000_0000 + size as u64))
            .is_err()
    );
    drop(machine);
    memory.close_private().unwrap();
}

const LAYOUT: usize = 16 << 10;
