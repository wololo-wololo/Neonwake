//! Per-operation launch authority on authored submissions decoded from
//! canonical memory.

use nw_gpu::authoring::*;
use nw_gpu::decode::{Groups, Op, Queue, RegSpace, decode};
use nw_gpu::ordered::{LaunchError, Ordered};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};

const BASE: u64 = 0x40_0000_0000;
const SIZE: usize = 1 << 20;

fn memory() -> Memory {
    let m = Memory::new(SIZE);
    let b = m.allocate(SIZE).unwrap();
    m.map(
        ByteRange::new(GuestVa(BASE), SIZE as u64).unwrap(),
        b,
        0,
        Protection::ReadWrite,
    )
    .unwrap();
    m
}

fn submit(m: &Memory, words: &[u32]) -> nw_gpu::decode::Decoded {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    m.write_exact(GuestVa(BASE), &bytes).unwrap();
    decode(m, Queue::Compute, GuestVa(BASE), words.len() as u32).unwrap()
}

#[test]
fn launches_vary_with_the_state_between_operations() {
    let m = memory();
    let (a, b) = (BASE + 0x1_0000, BASE + 0x2_0000);
    let args = BASE + 0x3_0000;
    let words = [
        compute_program(a, [64, 1, 1], 0xC0 << 12, rsrc2(2, [true; 3], 1, 0)),
        user_data(&[0x100, 0x200]),
        dispatch([2, 1, 1], false),
        write_data(args, &[3, 1, 1]),
        // Only the second user-data word and the thread count change.
        user_data(&[0x100, 0x300]),
        nw_gpu::authoring::sh(nw_gpu::decode::reg::COMPUTE_NUM_THREAD_X, &[32]),
        dispatch_indirect(args, true),
        compute_program(b, [8, 8, 1], 0, rsrc2(3, [true, true, false], 2, 4)),
        user_data(&[7, 8, 9]),
        dispatch([1, 1, 1], false),
        release(args + 12, 1),
    ]
    .concat();
    let d = submit(&m, &words);
    let ordered = Ordered::new(&d).unwrap();
    let dispatches: Vec<usize> = d
        .commands
        .iter()
        .enumerate()
        .filter(|(_, c)| matches!(c.op, Op::Dispatch { .. }))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(dispatches.len(), 3);
    let launches: Vec<_> = dispatches
        .iter()
        .map(|&i| ordered.compute_launch(i).unwrap())
        .collect();
    assert_eq!(launches[0].shader, GuestVa(a));
    assert_eq!(launches[0].user_data(), [0x100, 0x200]);
    assert_eq!(launches[0].threads, [64, 1, 1]);
    assert!(!launches[0].wave32);
    assert_eq!(launches[0].groups, Groups::Direct([2, 1, 1]));
    assert_eq!(launches[1].shader, GuestVa(a));
    assert_eq!(launches[1].user_data(), [0x100, 0x300]);
    assert_eq!(launches[1].threads, [32, 1, 1]);
    assert!(launches[1].wave32);
    assert_eq!(
        launches[1].groups,
        Groups::Indirect(ByteRange::new(GuestVa(args), 12).unwrap())
    );
    assert_eq!(launches[2].shader, GuestVa(b));
    assert_eq!(launches[2].user_data(), [7, 8, 9]);
    assert_eq!(launches[2].threads, [8, 8, 1]);
    assert_eq!(launches[2].workgroup_ids, [true, true, false]);
    assert_eq!(launches[2].thread_id_components, 2);
    assert_eq!(launches[2].lds_bytes, 2048);
    assert_eq!(launches[2].shared_vgprs, Some(0));
    // The final state is the last launch's, never the first's.
    let last = d.commands.len();
    assert_eq!(
        ordered.register(last, RegSpace::Sh, 0x241),
        Some(8),
        "final user data"
    );
    assert_eq!(
        ordered.register(dispatches[0], RegSpace::Sh, 0x241),
        Some(0x200)
    );
}

#[test]
fn a_dispatch_before_its_launch_registers_is_refused() {
    let m = memory();
    let words = [
        nw_gpu::authoring::sh(nw_gpu::decode::reg::COMPUTE_NUM_THREAD_X, &[64, 1, 1]),
        nw_gpu::authoring::sh(nw_gpu::decode::reg::COMPUTE_PGM_LO, &[0x100, 0]),
        dispatch([1, 1, 1], false),
        // Written after the dispatch: does not count for it.
        nw_gpu::authoring::sh(nw_gpu::ordered::reg::COMPUTE_PGM_RSRC1, &[0, 0]),
    ]
    .concat();
    let d = submit(&m, &words);
    let ordered = Ordered::new(&d).unwrap();
    assert_eq!(
        ordered.compute_launch(2),
        Err(LaunchError::MissingState {
            what: "COMPUTE_PGM_RSRC1"
        })
    );
}
