//! The builder's flip packet in the decoder (#142): decoded in place on the
//! graphics queue, refused elsewhere or when malformed, and not shader work.

use nw_gpu::authoring::{packet, write_data};
use nw_gpu::builder::{FLIP_SIGNATURE, Flip};
use nw_gpu::decode::{Op, Queue, Reason, decode};
use nw_gpu::pm4::op;
use nw_memory::{ByteRange, GuestVa, Memory, Protection};

const BUFFER: u64 = 0x10000;
const CALLED: u64 = 0x10800;
const TARGET: u64 = 0x20000;

const FLIP: Flip = Flip {
    display: 1,
    index: 2,
    mode: 8,
    argument: 0x1_0000_0003,
};

fn memory() -> Memory {
    let m = Memory::new(1 << 16);
    for base in [BUFFER, TARGET] {
        let b = m.allocate(4096).unwrap();
        m.map(
            ByteRange::new(GuestVa(base), 4096).unwrap(),
            b,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    }
    m
}

fn run(m: &Memory, queue: Queue, words: &[u32]) -> Result<Vec<Op>, Reason> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    m.write_exact(GuestVa(BUFFER), &bytes).unwrap();
    decode(m, queue, GuestVa(BUFFER), words.len() as u32)
        .map(|d| d.commands.into_iter().map(|c| c.op).collect())
        .map_err(|e| e.reason)
}

#[test]
fn a_flip_decodes_in_command_order_between_other_commands() {
    let m = memory();
    let words = [
        write_data(TARGET, &[1]),
        FLIP.encode().to_vec(),
        // An unsigned NOP of the same length is still skipped.
        packet(op::NOP, &[0, 1, 2, 3, 4, 5]),
        write_data(TARGET + 4, &[2]),
    ]
    .concat();
    let ops = run(&m, Queue::Graphics, &words).unwrap();
    assert_eq!(ops.len(), 3);
    assert!(matches!(ops[0], Op::WriteData { .. }));
    assert_eq!(ops[1], Op::Flip(FLIP));
    assert!(matches!(ops[2], Op::WriteData { .. }));
    assert_eq!(ops[1].accesses().count(), 0, "no fixed range");
}

#[test]
fn a_flip_is_graphics_only_and_never_shortened_or_padded() {
    let m = memory();
    assert_eq!(
        run(&m, Queue::Compute, &FLIP.encode()),
        Err(Reason::WrongQueue { opcode: op::NOP })
    );
    let flip = FLIP.encode();
    for payload in [&flip[1..6], &[&flip[1..], &[0][..]].concat()[..]] {
        assert_eq!(
            run(&m, Queue::Graphics, &packet(op::NOP, payload)),
            Err(Reason::Malformed { opcode: op::NOP }),
            "{payload:x?}"
        );
    }
    // The signature alone, as a one-dword payload.
    assert_eq!(
        run(&m, Queue::Graphics, &packet(op::NOP, &[FLIP_SIGNATURE])),
        Err(Reason::Malformed { opcode: op::NOP })
    );
}

#[test]
fn a_flip_is_not_shader_work_so_later_buffers_still_fetch() {
    let m = memory();
    let called = write_data(TARGET, &[7]);
    let bytes: Vec<u8> = called.iter().flat_map(|w| w.to_le_bytes()).collect();
    m.write_exact(GuestVa(CALLED), &bytes).unwrap();
    let call = packet(
        op::INDIRECT_BUFFER,
        &[CALLED as u32, (CALLED >> 32) as u32, called.len() as u32],
    );
    let ops = run(
        &m,
        Queue::Graphics,
        &[FLIP.encode().to_vec(), call].concat(),
    )
    .unwrap();
    assert_eq!(ops.len(), 2);
    assert_eq!(ops[0], Op::Flip(FLIP));
    let target = ByteRange::new(GuestVa(TARGET), 4).unwrap();
    assert!(matches!(&ops[1], Op::WriteData { dst, .. } if *dst == target));
}
