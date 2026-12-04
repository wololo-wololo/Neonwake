//! Authored checks of the canonical engine on Model storage: one backing per
//! allocation, aliases, splits, budgets and rollback. Addresses are synthetic.
use super::*;
use nw_memory::Backend;

const ARENA: u64 = 0x10_0000_0000;
const ARENA_LEN: u64 = 0x100_0000;
const MIB: u64 = 1 << 20;

fn config() -> VmConfig {
    VmConfig {
        direct_size: 64 * MIB,
        flexible_size: 4 * MIB,
        arena: GuestVa(ARENA),
        arena_len: ARENA_LEN,
    }
}
fn vm() -> Vm {
    Vm::new(Memory::with_backend(128 << 20, Backend::Model), config()).unwrap()
}
fn direct(phys: u64, len: u64, prot: u16) -> Area {
    Area::new(len, Kind::Direct { phys }, prot, 0, false)
}
fn place(vm: &mut Vm, at: Option<u64>, area: Area) -> u64 {
    let (at, change) = vm.plan_place(at, area, PAGE, false).unwrap();
    let memory = vm.memory().clone();
    vm.apply(&memory, change).unwrap().unwrap();
    at
}
fn apply(vm: &mut Vm, change: Change) {
    let memory = vm.memory().clone();
    vm.apply(&memory, change).unwrap().unwrap();
}
fn write(vm: &Vm, at: u64, bytes: &[u8]) {
    vm.memory().write_exact(GuestVa(at), bytes).unwrap();
}
fn read(vm: &Vm, at: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0; len];
    vm.memory().read_exact(GuestVa(at), &mut out).unwrap();
    out
}
fn spans(vm: &Vm) -> Vec<(u64, u64, Kind, u16)> {
    vm.areas()
        .map(|(s, a)| (s, a.len, a.kind, a.prot))
        .collect()
}

#[test]
fn allocations_are_lowest_aligned_fits_with_one_backing_each() {
    let mut vm = vm();
    let a = vm
        .allocate(0, 64 * MIB, 0x10000, 0x10000, 0)
        .unwrap()
        .unwrap();
    let b = vm
        .allocate(0, 64 * MIB, 0x4000, 0x40000, 3)
        .unwrap()
        .unwrap();
    let c = vm.allocate(0, 64 * MIB, 0x4000, PAGE, 0).unwrap().unwrap();
    assert_eq!((a, b, c), (0, 0x40000, 0x10000));
    let backings: Vec<_> = vm.allocations().map(|(_, a)| a.backing).collect();
    assert_eq!(backings.len(), 3);
    assert!(backings[0] != backings[1] && backings[1] != backings[2]);
    assert_eq!(vm.memory().allocated_bytes().unwrap(), 0x10000 + 0x4000 * 2);
    // A window that the first allocation already fills is full.
    assert_eq!(
        vm.allocate(0, 0x10000, 0x4000, PAGE, 0).unwrap(),
        Err(EAGAIN)
    );
    // An unaligned window start is rounded up to the alignment.
    assert_eq!(
        vm.allocate(0x100, MIB, 0x4000, PAGE, 0).unwrap(),
        Ok(0x14000)
    );
    // A block that would end past the window does not fit.
    assert_eq!(
        vm.allocate(64 * MIB - 0x4000, 64 * MIB, 0x8000, PAGE, 0)
            .unwrap(),
        Err(EAGAIN)
    );
    assert_eq!(vm.memory().allocated_bytes().unwrap(), 0x1c000);
}

#[test]
fn two_aliases_of_one_allocation_share_bytes_and_unmap_independently() {
    let mut vm = vm();
    let phys = vm.allocate(0, MIB, 0x10000, PAGE, 0).unwrap().unwrap();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    let first = place(&mut vm, None, direct(phys, 0x10000, rw));
    let second = place(&mut vm, None, direct(phys + 0x4000, 0x8000, rw));
    assert_eq!((first, second), (ARENA, ARENA + 0x10000));
    write(&vm, first + 0x4000, b"alias");
    assert_eq!(read(&vm, second, 5), b"alias");
    write(&vm, second + 0x7ffb, b"tail!");
    assert_eq!(read(&vm, first + 0xbffb, 5), b"tail!");
    let mappings: Vec<_> = vm.areas().map(|(_, a)| a.mapping.unwrap()).collect();
    let one = |m: Mapping| {
        vm.memory()
            .try_lease_read(m)
            .unwrap()
            .backing_version()
            .unwrap()
            .0
    };
    assert_eq!(one(mappings[0]), one(mappings[1]));
    let change = vm.plan_unmap(first, first + 0x10000).unwrap();
    apply(&mut vm, change);
    assert_eq!(read(&vm, second, 5), b"alias");
    assert_eq!(
        vm.memory().read_exact(GuestVa(first), &mut [0]),
        Err(nw_memory::Error::OutOfBounds)
    );
}

#[test]
fn partial_unmap_and_protect_split_areas_and_keep_bytes() {
    let mut vm = vm();
    let phys = vm.allocate(0, MIB, 0x10000, PAGE, 0).unwrap().unwrap();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    let at = place(&mut vm, None, direct(phys, 0x10000, rw));
    for page in 0..4 {
        write(&vm, at + page * PAGE, &[page as u8 + 1]);
    }
    let change = vm
        .plan_protect(at + PAGE, at + 2 * PAGE, PROT_CPU_READ, None)
        .unwrap();
    apply(&mut vm, change);
    let change = vm.plan_unmap(at + 3 * PAGE, at + 4 * PAGE).unwrap();
    apply(&mut vm, change);
    assert_eq!(
        spans(&vm),
        [
            (at, PAGE, Kind::Direct { phys }, rw),
            (
                at + PAGE,
                PAGE,
                Kind::Direct { phys: phys + PAGE },
                PROT_CPU_READ
            ),
            (
                at + 2 * PAGE,
                PAGE,
                Kind::Direct {
                    phys: phys + 2 * PAGE
                },
                rw
            ),
        ]
    );
    for page in 0..3 {
        assert_eq!(read(&vm, at + page * PAGE, 1), [page as u8 + 1]);
    }
    assert_eq!(
        vm.memory().write_exact(GuestVa(at + PAGE), &[9]),
        Err(nw_memory::Error::Permission)
    );
    // Protecting across the unmapped page skips the gap.
    let change = vm.plan_protect(at, at + 4 * PAGE, rw, None).unwrap();
    apply(&mut vm, change);
    assert!(vm.areas().all(|(_, a)| a.prot == rw));
    assert_eq!(read(&vm, at + PAGE, 1), [2]);
    // A memory-type change or a reservation is outside the subset.
    assert_eq!(
        vm.plan_protect(at, at + PAGE, rw, Some(3)).err(),
        Some(Refusal::Unsupported)
    );
    let (r, change) = vm
        .plan_place(
            None,
            Area::new(PAGE, Kind::Reserved, 0, 0, false),
            PAGE,
            false,
        )
        .unwrap();
    apply(&mut vm, change);
    assert_eq!(
        vm.plan_protect(r, r + PAGE, rw, None).err(),
        Some(Refusal::Unsupported)
    );
}

#[test]
fn flexible_budget_is_charged_per_mapped_byte_and_backing_freed_when_unmapped() {
    let mut vm = vm();
    let backing = vm.create_flexible(2 * MIB, 0).unwrap().unwrap();
    let kind = Kind::Flexible { backing, offset: 0 };
    let area = Area::new(2 * MIB, kind, PROT_CPU_READ | PROT_CPU_WRITE, 0, false);
    let (at, mut change) = vm.plan_place(None, area, PAGE, false).unwrap();
    Vm::attach(&mut change, backing);
    apply(&mut vm, change);
    assert_eq!(vm.flexible_used(), 2 * MIB);
    assert_eq!(
        vm.create_flexible(2 * MIB + PAGE, 0).unwrap(),
        Err(Refusal::Unsupported)
    );
    let change = vm.plan_unmap(at, at + MIB).unwrap();
    apply(&mut vm, change);
    assert_eq!(vm.flexible_used(), MIB);
    assert_eq!(vm.flexible_held(), 2 * MIB);
    assert_eq!(vm.memory().allocated_bytes().unwrap(), 2 * MIB as usize);
    // Held backings are capped at twice the budget even when the guest
    // budget would allow more: the session stops instead.
    let b = vm.create_flexible(3 * MIB, 0).unwrap().unwrap();
    let c = vm.create_flexible(3 * MIB, 0).unwrap().unwrap();
    assert_eq!(vm.flexible_held(), 8 * MIB);
    assert_eq!(vm.create_flexible(PAGE, 0).unwrap(), Err(Refusal::Limit));
    vm.discard_flexible(b).unwrap();
    vm.discard_flexible(c).unwrap();
    assert_eq!(vm.flexible_held(), 2 * MIB);
    let change = vm.plan_unmap(at + MIB, at + 2 * MIB).unwrap();
    apply(&mut vm, change);
    assert_eq!(vm.flexible_used(), 0);
    assert_eq!(vm.flexible_held(), 0);
    assert_eq!(vm.memory().allocated_bytes().unwrap(), 0);
}

#[test]
fn release_frees_one_whole_unmapped_allocation_and_refuses_the_rest() {
    let mut vm = vm();
    let phys = vm.allocate(0, MIB, 0x8000, PAGE, 0).unwrap().unwrap();
    let other = vm.allocate(0, MIB, 0x4000, PAGE, 0).unwrap().unwrap();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    let a = place(&mut vm, None, direct(phys, 0x8000, rw));
    let b = place(&mut vm, None, direct(phys, 0x4000, rw));
    let unsupported = Ok(Err(Refusal::Unsupported));
    // Mapped, partial, spanning and unallocated ranges are all refused.
    assert_eq!(vm.release(phys, 0x8000), unsupported);
    assert_eq!(vm.release(phys, 0x4000), unsupported);
    assert_eq!(vm.release(phys, 0xc000), unsupported);
    assert_eq!(vm.release(0x40000, 0x4000), unsupported);
    for at in [a, b] {
        let change = vm.plan_unmap(at, at + 0x8000).unwrap();
        apply(&mut vm, change);
    }
    assert_eq!(vm.release(phys, 0x8000), Ok(Ok(())));
    // Released: a second release and a map of the old range are refused.
    assert_eq!(vm.release(phys, 0x8000), unsupported);
    assert_eq!(vm.holding(phys, PAGE), None);
    assert_eq!(vm.memory().allocated_bytes().unwrap(), 0x4000);
    assert_eq!(vm.release(other, 0x4000), Ok(Ok(())));
    assert_eq!(vm.areas().count(), 0);
    assert_eq!(vm.memory().allocated_bytes().unwrap(), 0);
    assert_eq!(vm.memory().snapshot_mappings(8).unwrap().entries().len(), 0);
}

#[test]
fn failed_apply_restores_every_alias_and_area() {
    let mut vm = vm();
    let phys = vm.allocate(0, MIB, 0x10000, PAGE, 0).unwrap().unwrap();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    let at = place(&mut vm, None, direct(phys, 0x10000, rw));
    write(&vm, at + 0xc000, b"kept");
    // A foreign owner maps where the replacement would go, so the change's
    // second insert fails after its unmap already happened.
    let foreign = vm.memory().allocate(PAGE as usize).unwrap();
    let blocker = vm
        .memory()
        .map(
            ByteRange::new(GuestVa(at + 0x20000), PAGE).unwrap(),
            foreign,
            0,
            Protection::Read,
        )
        .unwrap();
    let mut change = vm.plan_protect(at, at + PAGE, PROT_CPU_READ, None).unwrap();
    change.insert.push((at + 0x20000, direct(phys, PAGE, rw)));
    let before = spans(&vm);
    let memory = vm.memory().clone();
    assert_eq!(vm.apply(&memory, change), Err(nw_memory::Error::Overlap));
    assert_eq!(spans(&vm), before);
    assert_eq!(read(&vm, at + 0xc000, 4), b"kept");
    write(&vm, at, b"rw");
    let table = vm.memory().snapshot_mappings(8).unwrap();
    assert_eq!(table.entries().len(), 2);
    drop(table);
    vm.memory().unmap(blocker).unwrap();
    // The restored areas hold their fresh mapping handles: later edits work.
    let change = vm
        .plan_protect(at, at + 0x10000, PROT_CPU_READ, None)
        .unwrap();
    apply(&mut vm, change);
    let change = vm.plan_unmap(at, at + 0x10000).unwrap();
    apply(&mut vm, change);
    assert_eq!(vm.memory().snapshot_mappings(8).unwrap().entries().len(), 0);
}

#[test]
fn fixed_placement_replaces_owned_areas_and_refuses_outside_the_arena() {
    let mut vm = vm();
    let phys = vm.allocate(0, MIB, 0x10000, PAGE, 0).unwrap().unwrap();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    let reserved = Area::new(0x10000, Kind::Reserved, 0, 0, false);
    let (at, change) = vm.plan_place(None, reserved, PAGE, false).unwrap();
    assert!(!vm.needs_edit(&change));
    apply(&mut vm, change);
    // No-overwrite over a reservation is outside the subset (sources
    // conflict); over a mapping it is ENOMEM.
    assert_eq!(
        vm.plan_place(Some(at + PAGE), direct(phys, PAGE, rw), PAGE, true)
            .err(),
        Some(Refusal::Unsupported)
    );
    place(&mut vm, Some(at + PAGE), direct(phys, PAGE, rw));
    assert_eq!(
        vm.plan_place(Some(at + PAGE), direct(phys, PAGE, rw), PAGE, true)
            .err(),
        Some(ENOMEM)
    );
    assert_eq!(
        spans(&vm),
        [
            (at, PAGE, Kind::Reserved, 0),
            (at + PAGE, PAGE, Kind::Direct { phys }, rw),
            (at + 2 * PAGE, 0x8000, Kind::Reserved, 0),
        ]
    );
    assert_eq!(
        vm.plan_place(Some(ARENA - PAGE), direct(phys, PAGE, rw), PAGE, false)
            .err(),
        Some(Refusal::Unsupported)
    );
    assert_eq!(
        vm.plan_unmap(ARENA + ARENA_LEN - PAGE, ARENA + ARENA_LEN + PAGE)
            .err(),
        Some(Refusal::Unsupported)
    );
}

#[test]
fn construction_refuses_an_arena_that_already_holds_a_mapping() {
    let memory = Memory::with_backend(MIB as usize, Backend::Model);
    let b = memory.allocate(PAGE as usize).unwrap();
    memory
        .map(
            ByteRange::new(GuestVa(ARENA + ARENA_LEN - PAGE), PAGE).unwrap(),
            b,
            0,
            Protection::Read,
        )
        .unwrap();
    assert!(matches!(
        Vm::new(memory.clone(), config()),
        Err(nw_memory::Error::Overlap)
    ));
    let mut bad = config();
    bad.arena_len = PAGE + 1;
    assert!(matches!(
        Vm::new(memory, bad),
        Err(nw_memory::Error::InvalidOperation)
    ));
}

#[test]
fn adjacent_contiguous_direct_areas_are_mergeable_unless_both_refuse() {
    let mut vm = vm();
    let phys = vm.allocate(0, MIB, 0x20000, PAGE, 0).unwrap().unwrap();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    let mut placed = |area: Area| {
        let (at, change) = vm.plan_place(None, area, PAGE, false).unwrap();
        apply(&mut vm, change);
        at
    };
    let a = placed(Area::new(PAGE, Kind::Direct { phys }, rw, 0, true));
    let b = placed(Area::new(
        PAGE,
        Kind::Direct { phys: phys + PAGE },
        rw,
        0,
        false,
    ));
    // Gap in physical pages, then a different protection.
    let c = placed(Area::new(
        PAGE,
        Kind::Direct {
            phys: phys + 3 * PAGE,
        },
        rw,
        0,
        false,
    ));
    let d = placed(Area::new(
        PAGE,
        Kind::Direct {
            phys: phys + 4 * PAGE,
        },
        1,
        0,
        false,
    ));
    let e = placed(Area::new(
        PAGE,
        Kind::Direct {
            phys: phys + 5 * PAGE,
        },
        1,
        0,
        true,
    ));
    let f = placed(Area::new(
        PAGE,
        Kind::Direct {
            phys: phys + 6 * PAGE,
        },
        1,
        0,
        true,
    ));
    let merge = |at: u64| vm.mergeable(at, vm.query(at, false).unwrap().1);
    assert_eq!(
        [a, b, c, d, e, f].map(merge),
        [true, true, false, true, true, false]
    );
}

#[test]
fn host_caps_stop_with_limit_before_any_change() {
    // Areas: reservations are cheap, so fill the table with them.
    let mut big = config();
    big.arena_len = (MAX_AREAS as u64 + 1) * PAGE;
    let mut vm = Vm::new(Memory::with_backend(128 << 20, Backend::Model), big).unwrap();
    for _ in 0..MAX_AREAS {
        let area = Area::new(PAGE, Kind::Reserved, 0, 0, false);
        let (_, change) = vm.plan_place(None, area, PAGE, false).unwrap();
        apply(&mut vm, change);
    }
    let area = Area::new(PAGE, Kind::Reserved, 0, 0, false);
    assert_eq!(
        vm.plan_place(None, area, PAGE, false).err(),
        Some(Refusal::Limit)
    );
    // Replacing one area exactly keeps the count, so it is still admitted.
    let at = ARENA + 16 * PAGE;
    let area = Area::new(PAGE, Kind::Reserved, 0, 0, false);
    assert!(vm.plan_place(Some(at), area, PAGE, false).is_ok());
    // A full arena: no hole for a non-fixed placement.
    let mut vm = self::vm();
    let area = Area::new(ARENA_LEN, Kind::Reserved, 0, 0, false);
    let (_, change) = vm.plan_place(None, area, PAGE, false).unwrap();
    apply(&mut vm, change);
    let area = Area::new(PAGE, Kind::Reserved, 0, 0, false);
    assert_eq!(
        vm.plan_place(None, area, PAGE, false).err(),
        Some(Refusal::Limit)
    );
    // Allocations.
    for _ in 0..MAX_ALLOCATIONS {
        vm.allocate(0, 64 * MIB, PAGE, PAGE, 0).unwrap().unwrap();
    }
    let bytes = vm.memory().allocated_bytes().unwrap();
    assert_eq!(
        vm.allocate(0, 64 * MIB, PAGE, PAGE, 0).unwrap(),
        Err(Refusal::Limit)
    );
    assert_eq!(vm.memory().allocated_bytes().unwrap(), bytes);
}

#[test]
fn audit_refuses_foreign_arena_mappings_and_a_full_mapping_table() {
    let mut vm = vm();
    let phys = vm.allocate(0, MIB, 0x10000, PAGE, 0).unwrap().unwrap();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    let at = place(&mut vm, None, direct(phys, PAGE, rw));
    assert_eq!(vm.audit(None), Ok(Ok(())));
    // Another owner maps into the arena after construction.
    let foreign = vm.memory().allocate(PAGE as usize).unwrap();
    let range = ByteRange::new(GuestVa(at + 4 * PAGE), PAGE).unwrap();
    let blocker = vm
        .memory()
        .map(range, foreign, 0, Protection::Read)
        .unwrap();
    assert_eq!(vm.audit(None), Ok(Err(Refusal::Unsupported)));
    vm.memory().unmap(blocker).unwrap();
    // Mappings outside the arena are not ours to judge, but count.
    let mut outside = Vec::new();
    for i in 0..nw_memory::MAX_CPU_EPOCH_MAPPINGS as u64 - 1 {
        let range = ByteRange::new(GuestVa(ARENA + ARENA_LEN + i * PAGE), PAGE).unwrap();
        outside.push(
            vm.memory()
                .map(range, foreign, 0, Protection::Read)
                .unwrap(),
        );
    }
    assert_eq!(vm.audit(None), Ok(Ok(())));
    let (_, change) = vm
        .plan_place(None, direct(phys + PAGE, PAGE, rw), PAGE, false)
        .unwrap();
    assert_eq!(vm.audit(Some(&change)), Ok(Err(Refusal::Limit)));
    // Replacing a mapping with one keeps the count.
    let (_, change) = vm
        .plan_place(Some(at), direct(phys + PAGE, PAGE, rw), PAGE, false)
        .unwrap();
    assert_eq!(vm.audit(Some(&change)), Ok(Ok(())));
    for m in outside {
        vm.memory().unmap(m).unwrap();
    }
}

#[test]
fn spans_aliases_and_replaced_flexible_bytes() {
    let mut vm = vm();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    let backing = vm.create_flexible(4 * PAGE, 0).unwrap().unwrap();
    let kind = Kind::Flexible { backing, offset: 0 };
    let (at, mut change) = vm
        .plan_place(None, Area::new(4 * PAGE, kind, rw, 0, false), PAGE, false)
        .unwrap();
    Vm::attach(&mut change, backing);
    apply(&mut vm, change);
    // Replacing one page of a split area changes only that page.
    let change = vm
        .plan_protect(at + PAGE, at + 2 * PAGE, PROT_CPU_READ, None)
        .unwrap();
    assert!(!vm.touches(&change, at, at + 8));
    assert!(vm.touches(&change, at + PAGE + 8, at + PAGE + 16));
    assert!(!vm.touches(&change, at + 2 * PAGE, at + 2 * PAGE + 8));
    assert_eq!(vm.flexible_in(at + PAGE, at + 3 * PAGE), 2 * PAGE);
    assert_eq!(vm.flexible_in(at - PAGE, at + PAGE), PAGE);
    // The budget (4 MiB) counts bytes a fixed map replaces as freed.
    let used = vm.flexible_used();
    let room = 4 * MIB - used;
    assert_eq!(
        vm.create_flexible(room + PAGE, 0).unwrap(),
        Err(Refusal::Unsupported)
    );
    let b = vm.create_flexible(room + PAGE, PAGE).unwrap().unwrap();
    vm.discard_flexible(b).unwrap();
    // Direct pages mapped once are detected as aliases.
    let phys = vm.allocate(0, MIB, 0x10000, PAGE, 0).unwrap().unwrap();
    place(&mut vm, None, direct(phys + PAGE, PAGE, rw));
    assert!(vm.aliases(phys, 2 * PAGE));
    assert!(!vm.aliases(phys, PAGE));
    assert!(!vm.aliases(phys + 2 * PAGE, 2 * PAGE));
}

#[test]
fn large_alignment_search_never_overlaps_prior_or_intermediate_ranges() {
    // Direct search: [0x1_0000, 0x5_0000) and [0x6_0000, 0x9_0000) exist.
    // A 0x4_0000-aligned search from 0x1000 must skip past both to 0xc_0000,
    // never landing inside [0x6_0000, 0x9_0000) at 0x8_0000.
    let mut vm = vm();
    let a = vm
        .allocate(0x1_0000, 64 * MIB, 0x4_0000, PAGE, 0)
        .unwrap()
        .unwrap();
    let b = vm
        .allocate(0x6_0000, 64 * MIB, 0x3_0000, PAGE, 0)
        .unwrap()
        .unwrap();
    assert_eq!((a, b), (0x1_0000, 0x6_0000));
    let c = vm
        .allocate(0x1000, 64 * MIB, 0x1_0000, 0x4_0000, 0)
        .unwrap()
        .unwrap();
    assert_eq!(c, 0xc_0000);

    // Hole search with an arena base unaligned to 0x4_0000: an existing area
    // starting before `align_up(arena, 0x4_0000)` and ending inside it must not
    // be skipped by `plan_place(None, ...)`.
    let arena = ARENA + 0x1_0000;
    let mut unaligned = Vm::new(
        Memory::with_backend(128 << 20, Backend::Model),
        VmConfig {
            arena: GuestVa(arena),
            ..config()
        },
    )
    .unwrap();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    let ua = unaligned
        .allocate(0x1_0000, 64 * MIB, 0x4_0000, PAGE, 0)
        .unwrap()
        .unwrap();
    let ub = unaligned
        .allocate(0x6_0000, 64 * MIB, 0x3_0000, PAGE, 0)
        .unwrap()
        .unwrap();
    let first = place(&mut unaligned, Some(arena), direct(ua, 0x4_0000, rw));
    assert_eq!(first, arena);
    let second = place(
        &mut unaligned,
        Some(arena + 0x5_0000),
        direct(ub, 0x3_0000, rw),
    );
    assert_eq!(second, arena + 0x5_0000);
    let hole = unaligned
        .plan_place(
            None,
            Area::new(0x1_0000, Kind::Reserved, 0, 0, false),
            0x4_0000,
            false,
        )
        .unwrap()
        .0;
    assert!(
        hole >= arena + 0x8_0000 && hole.is_multiple_of(0x4_0000),
        "hole={hole:#x}"
    );
    assert_eq!(hole, ARENA + 0xc_0000);
}

#[test]
fn flexible_plan_checks_placement_before_held_budget_or_allocation() {
    let mut vm = vm();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    // Fill flexible_held up to FLEXIBLE_HELD_FACTOR * flexible_size (8 MiB),
    // leaving a mapped flexible area at ARENA.
    let (at, change) = vm
        .plan_flexible(None, 4 * MIB, rw, false, false)
        .unwrap()
        .unwrap();
    assert_eq!(at, ARENA);
    apply(&mut vm, change);
    let unmapped = vm.plan_unmap(ARENA + PAGE, ARENA + 4 * MIB).unwrap();
    apply(&mut vm, unmapped);
    let b1 = vm.create_flexible(3 * MIB, 0).unwrap().unwrap();
    let b2 = vm.create_flexible(MIB - PAGE, 0).unwrap().unwrap();
    let _ = (b1, b2);
    // flexible_held == 8 MiB (2 * flexible_size), so creating another backing
    // would fail with Limit, yet no_overwrite over ARENA must return ENOMEM
    // first without touching the flexible budget.
    assert_eq!(
        vm.plan_flexible(Some(ARENA), PAGE, rw, true, false)
            .unwrap()
            .err(),
        Some(ENOMEM)
    );
    assert_eq!(
        vm.plan_flexible(Some(ARENA - PAGE), PAGE, rw, true, false)
            .unwrap()
            .err(),
        Some(Refusal::Unsupported)
    );
    // Unmapped bounds helpers stay safe on empty/wrapping inputs.
    assert_eq!(vm.flexible_in(ARENA + PAGE, ARENA), 0);
    assert!(!vm.aliases(u64::MAX - PAGE + 1, PAGE));
}

/// The area's canonical mapping handles, in address order.
fn handles(vm: &Vm) -> Vec<Option<Mapping>> {
    vm.areas().map(|(_, a)| a.mapping).collect()
}

#[test]
fn edits_of_memory_another_owner_holds_are_refused_without_change() {
    let mut vm = vm();
    let phys = vm.allocate(0, MIB, 0x10000, PAGE, 0).unwrap().unwrap();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    let at = place(&mut vm, None, direct(phys, 2 * PAGE, rw));
    write(&vm, at + PAGE, b"kept");
    let memory = vm.memory().clone();
    let mapping = handles(&vm)[0].unwrap();
    let before = (spans(&vm), handles(&vm), memory.allocated_bytes().unwrap());
    let unchanged = |vm: &Vm| {
        assert_eq!(
            (spans(vm), handles(vm), memory.allocated_bytes().unwrap()),
            before
        );
    };
    // A CPU lease, or a pending GPU publication, on the backing: the alias
    // is probed before any step, so even its handle stays.
    let lease = memory.try_lease_read(mapping).unwrap();
    for change in [
        vm.plan_protect(at, at + PAGE, PROT_CPU_READ, None).unwrap(),
        vm.plan_unmap(at + PAGE, at + 2 * PAGE).unwrap(),
    ] {
        assert_eq!(vm.apply(&memory, change), Ok(Err(Refusal::Busy)));
        unchanged(&vm);
    }
    // A fixed flexible map over the held pages frees the backing it made.
    let (_, change) = vm
        .plan_flexible(Some(at), PAGE, rw, false, false)
        .unwrap()
        .unwrap();
    assert_eq!(vm.apply(&memory, change), Ok(Err(Refusal::Busy)));
    assert_eq!((vm.flexible_used(), vm.flexible_held()), (0, 0));
    unchanged(&vm);
    drop(lease);
    let range = ByteRange::new(GuestVa(at), 4).unwrap();
    let version = memory
        .try_lease_read(mapping)
        .unwrap()
        .backing_version()
        .unwrap()
        .1;
    let publication = memory.begin_publication(mapping, range, version).unwrap();
    let change = vm.plan_protect(at, at + PAGE, PROT_CPU_READ, None).unwrap();
    assert_eq!(vm.apply(&memory, change), Ok(Err(Refusal::Busy)));
    unchanged(&vm);
    drop(publication);
    assert_eq!(read(&vm, at + PAGE, 4), b"kept");

    // A pinned mapping table (a GPU submission's frozen snapshot): the first
    // step refuses, and a flexible backing made for the change is freed.
    let table = memory.snapshot_mappings(8).unwrap();
    let (_, change) = vm
        .plan_flexible(None, PAGE, rw, false, false)
        .unwrap()
        .unwrap();
    assert_eq!(vm.apply(&memory, change), Ok(Err(Refusal::Busy)));
    assert_eq!((vm.flexible_used(), vm.flexible_held()), (0, 0));
    unchanged(&vm);
    let change = vm.plan_unmap(at, at + PAGE).unwrap();
    assert_eq!(vm.apply(&memory, change), Ok(Err(Refusal::Busy)));
    unchanged(&vm);
    drop(table);

    // An edit across two areas, where only the second is held: the probe
    // refuses before the first is unmapped, so its handle stays too.
    let other = vm.allocate(0, MIB, PAGE, PAGE, 0).unwrap().unwrap();
    let next = place(&mut vm, Some(at + 2 * PAGE), direct(other, PAGE, rw));
    let before = (spans(&vm), handles(&vm), memory.allocated_bytes().unwrap());
    let held = handles(&vm)[1].unwrap();
    let lease = memory.try_lease_read(held).unwrap();
    let change = vm.plan_unmap(at, next + PAGE).unwrap();
    assert_eq!(vm.apply(&memory, change), Ok(Err(Refusal::Busy)));
    assert_eq!(
        (spans(&vm), handles(&vm), memory.allocated_bytes().unwrap()),
        before
    );
    drop(lease);

    // With the owners gone, the same edits apply.
    let change = vm.plan_protect(at, at + PAGE, PROT_CPU_READ, None).unwrap();
    apply(&mut vm, change);
    assert_eq!(read(&vm, at + PAGE, 4), b"kept");
}

#[test]
fn a_busy_step_after_other_steps_restores_them_and_is_refused() {
    let mut vm = vm();
    let phys = vm.allocate(0, MIB, 2 * PAGE, PAGE, 0).unwrap().unwrap();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    // The allocation's first page is mapped and held by another owner.
    let held = place(&mut vm, None, direct(phys, PAGE, rw));
    let flexible = Area::new(PAGE, Kind::Reserved, rw, 0, false);
    let (at, change) = vm.plan_place(None, flexible, PAGE, false).unwrap();
    apply(&mut vm, change);
    let (_, change) = vm
        .plan_flexible(Some(at), PAGE, rw, false, false)
        .unwrap()
        .unwrap();
    apply(&mut vm, change);
    write(&vm, at, b"flex");
    let memory = vm.memory().clone();
    let lease = memory
        .try_lease_read(
            memory
                .resolve(ByteRange::new(GuestVa(held), PAGE).unwrap())
                .unwrap(),
        )
        .unwrap();
    let before = (
        spans(&vm),
        vm.flexible_used(),
        memory.allocated_bytes().unwrap(),
    );
    // Mapping the second page over the flexible area unmaps it first; the
    // map then meets the held backing, and the unmap is undone.
    let (_, change) = vm
        .plan_place(Some(at), direct(phys + PAGE, PAGE, rw), PAGE, false)
        .unwrap();
    assert_eq!(vm.apply(&memory, change), Ok(Err(Refusal::Busy)));
    assert_eq!(
        (
            spans(&vm),
            vm.flexible_used(),
            memory.allocated_bytes().unwrap()
        ),
        before
    );
    assert_eq!(read(&vm, at, 4), b"flex");
    drop(lease);
    // The restored area holds its fresh handle: later edits work.
    let change = vm.plan_unmap(at, at + PAGE).unwrap();
    apply(&mut vm, change);
}

/// Open limit (docs/AUDIT_175_FIXES.md): on the console the CPU may edit
/// unrelated pages of memory that the GPU is still writing; the GPU keeps
/// its view until it retires. Canonical memory refuses edits of a backing
/// with a pending publication and never waits, and nothing versions mapping
/// tables yet, so this fails today.
#[test]
#[ignore = "open limit: concurrent CPU topology edits while the GPU owns the backing (#142)"]
fn unrelated_edits_proceed_while_the_gpu_writes_the_allocation() {
    let mut vm = vm();
    let phys = vm.allocate(0, MIB, 0x10000, PAGE, 0).unwrap().unwrap();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    let at = place(&mut vm, None, direct(phys, 2 * PAGE, rw));
    let memory = vm.memory().clone();
    let mapping = handles(&vm)[0].unwrap();
    let range = ByteRange::new(GuestVa(at + PAGE), 4).unwrap();
    let publication = memory.begin_publication(mapping, range, 0).unwrap();
    let change = vm.plan_protect(at, at + PAGE, PROT_CPU_READ, None).unwrap();
    assert_eq!(vm.apply(&memory, change), Ok(Ok(())));
    drop(publication);
}

#[test]
fn a_change_refused_before_any_step_frees_its_flexible_backing() {
    let mut vm = vm();
    let rw = PROT_CPU_READ | PROT_CPU_WRITE;
    let plan = |vm: &mut Vm| {
        vm.plan_flexible(None, PAGE, rw, false, false)
            .unwrap()
            .unwrap()
            .1
    };
    // An area to remove that the engine does not hold (an internal error).
    let memory = vm.memory().clone();
    let mut change = plan(&mut vm);
    assert!(change.created.is_some());
    assert_eq!(memory.allocated_bytes().unwrap() as u64, PAGE);
    change.remove.push(ARENA + ARENA_LEN - PAGE);
    assert_eq!(
        vm.apply(&memory, change),
        Err(nw_memory::Error::StaleMapping)
    );
    assert_eq!((vm.flexible_used(), vm.flexible_held()), (0, 0));
    assert_eq!(memory.allocated_bytes().unwrap(), 0);
    // Another address space.
    let change = plan(&mut vm);
    assert_eq!(memory.allocated_bytes().unwrap() as u64, PAGE);
    let foreign = Memory::with_backend(1 << 20, Backend::Model);
    assert_eq!(
        vm.apply(&foreign, change),
        Err(nw_memory::Error::StaleMapping)
    );
    assert_eq!((vm.flexible_used(), vm.flexible_held()), (0, 0));
    assert_eq!(memory.allocated_bytes().unwrap(), 0);
}
