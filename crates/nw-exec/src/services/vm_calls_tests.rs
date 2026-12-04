//! Authored checks of the qualified argument rules (#131). Every rejected
//! value is either a corroborated guest error or outside the subset.
use super::*;

const UNSUPPORTED: Refusal = Refusal::Unsupported;

#[test]
fn map_flags_admit_only_the_qualified_bits() {
    assert_eq!(map_flags(0), Ok((false, false, false)));
    assert_eq!(map_flags(MAP_QUALIFIED), Ok((true, true, true)));
    for bit in (0..32).map(|b| 1u32 << b) {
        if MAP_QUALIFIED & bit == 0 {
            assert_eq!(map_flags(bit), Err(UNSUPPORTED), "{bit:#x}");
        }
    }
}

#[test]
fn map_protection_normalises_write_and_refuses_unmodelled_bits() {
    assert_eq!(map_prot(0x2, true), Ok(0x3));
    assert_eq!(map_prot(0x20, true), Ok(0x20));
    assert_eq!(map_prot(0x33, false), Ok(0x33));
    // Undefined bits are EINVAL; execute depends on the memory kind.
    assert_eq!(map_prot(0x8, true), Err(EINVAL));
    assert_eq!(map_prot(0x400, false), Err(EINVAL));
    assert_eq!(map_prot(0x5, true), Err(EINVAL));
    assert_eq!(map_prot(0x5, false), Err(UNSUPPORTED));
    // Auxiliary permissions are retained independently of CPU permissions.
    for (input, output) in [(0x40, 0x40), (0x80, 0xc0), (0x82, 0xc3), (0xf2, 0xf3)] {
        assert_eq!(map_prot(input, true), Ok(output));
    }
    // ACP permissions remain outside the qualified subset.
    for bit in [0x100, 0x200] {
        assert_eq!(map_prot(bit, true), Err(UNSUPPORTED), "{bit:#x}");
    }
}

#[test]
fn alignment_and_placement_follow_the_qualified_rules() {
    assert_eq!(alignment(0), Ok(PAGE));
    assert_eq!(alignment(0x10000), Ok(0x10000));
    for bad in [0x1000, 0x6000, 0x3, PAGE + 1] {
        assert_eq!(alignment(bad), Err(EINVAL), "{bad:#x}");
    }
    assert_eq!(alignment(MAX_ALIGNMENT), Err(UNSUPPORTED));

    let at = 0x10_0000_0000;
    assert_eq!(placement(0, false, PAGE, true), Ok(None));
    assert_eq!(placement(at, true, 0x10000, true), Ok(Some(at)));
    assert_eq!(placement(0, true, PAGE, true), Err(UNSUPPORTED));
    assert_eq!(placement(at + 0x100, true, PAGE, false), Err(EINVAL));
    assert_eq!(placement(at + 0x100, false, PAGE, true), Err(EINVAL));
    assert_eq!(placement(at + 0x100, false, PAGE, false), Err(UNSUPPORTED));
    assert_eq!(placement(at + PAGE, true, 0x10000, true), Err(UNSUPPORTED));
    assert_eq!(placement(at, false, PAGE, true), Err(UNSUPPORTED));
}

#[test]
fn page_ranges_round_outward_and_wrapping_is_einval() {
    assert_eq!(pages(0x4001, 1), Ok((0x4000, 0x8000)));
    assert_eq!(pages(0x4000, 0x4000), Ok((0x4000, 0x8000)));
    assert_eq!(pages(u64::MAX - 0x10, 0x20), Err(EINVAL));
    assert_eq!(pages(u64::MAX - 2, 1), Err(EINVAL));
}

#[test]
fn console_codes_are_the_base_plus_errno() {
    assert_eq!(code(Errno::EINVAL), 0x8002_0016);
    assert_eq!(code(Errno::EACCES), 0x8002_000d);
    assert!(known_type(0) && known_type(9) && known_type(11) && known_type(12));
    assert!(!known_type(10) && !known_type(13) && !known_type(u32::MAX));
}

/// A hole is EACCES only while the arena is exclusively the service's: once
/// another owner maps there after construction, the query stops the session
/// instead of reporting a hole over a mapped page.
#[test]
fn query_of_a_hole_stops_when_another_owner_mapped_into_the_arena() {
    use crate::coordinator::{AddressMode, CheckedCanonicalPort};
    use crate::services::vm::VmConfig;
    use nw_memory::{Backend, ByteRange, Memory, Protection};
    use std::time::Duration;

    let arena = 0x10_0000_0000;
    let info = 0x1_0000;
    let hole = arena + 4 * PAGE;
    for foreign in [false, true] {
        let memory = Memory::with_backend(1 << 20, Backend::Model);
        let data = memory.allocate(PAGE as usize).unwrap();
        let range = ByteRange::new(GuestVa(info), PAGE).unwrap();
        memory.map(range, data, 0, Protection::ReadWrite).unwrap();
        let config = VmConfig {
            direct_size: 1 << 20,
            flexible_size: 1 << 20,
            arena: GuestVa(arena),
            arena_len: 16 * PAGE,
        };
        let vm = Vm::new(memory.clone(), config).unwrap();
        if foreign {
            let other = memory.allocate(PAGE as usize).unwrap();
            let range = ByteRange::new(GuestVa(hole), PAGE).unwrap();
            memory.map(range, other, 0, Protection::Read).unwrap();
        }
        let c = Coordinator::start(
            CheckedCanonicalPort::new(memory.clone()),
            AddressMode::CheckedTranslated,
        )
        .unwrap();
        let mut sealed = c
            .seal(c.quiesce(Duration::from_secs(5)).unwrap())
            .map_err(|e| e.1)
            .unwrap();
        let answer = query(&vm, &c, &mut sealed, hole, 0, info, QUERY_INFO_LEN).unwrap();
        if foreign {
            assert!(matches!(answer, Err(Refusal::Unsupported)));
        } else {
            assert!(matches!(answer, Err(Refusal::Guest(Errno::EACCES))));
        }
        c.close(sealed).map_err(|e| e.1).unwrap();
    }
}
