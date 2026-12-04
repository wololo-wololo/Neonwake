//! The builder's flip packet in the decoder (#142): decoded in place on the
//! graphics queue, refused elsewhere or when malformed, and not shader work.

use nw_gpu::authoring::{packet, write_data};
use nw_gpu::builder::{
    ACQUIRE_CACHE, CS_PARTIAL_FLUSH, EVENTS, FLIP_DWORDS, FLIP_SIGNATURE, Flip, MAX_NOP_DWORDS,
    NOP_FIRST, STALL, acquire, event, nops,
};
use nw_gpu::decode::{Op, Queue, Reason, decode};
use nw_gpu::pm4::op;
use nw_memory::{ByteRange, GuestVa, Memory, Protection};

const BUFFER: u64 = 0x10000;
const CALLED: u64 = 0x10800;
const TARGET: u64 = 0x40000;
/// Room for the longest padding test: one maximal NOP and more.
const BUFFER_BYTES: u64 = 0x20000;

const FLIP: Flip = Flip {
    display: 1,
    index: 2,
    mode: 8,
    argument: 0x1_0000_0003,
};

fn memory() -> Memory {
    let m = Memory::new(1 << 20);
    for (base, len) in [(BUFFER, BUFFER_BYTES), (TARGET, 4096)] {
        let b = m.allocate(len as usize).unwrap();
        m.map(
            ByteRange::new(GuestVa(base), len).unwrap(),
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

/// Every packet the builders write decodes as the command it stands for:
/// each event in place, the stall and the padding skipped, on the queues
/// the hardware takes them on.
#[test]
fn every_builder_packet_decodes_as_its_command() {
    let m = memory();
    let events: Vec<u32> = EVENTS
        .iter()
        .flat_map(|&(e, _)| event(e).unwrap())
        .collect();
    let ops = run(&m, Queue::Graphics, &[events, STALL.to_vec()].concat()).unwrap();
    let decoded: Vec<_> = EVENTS
        .iter()
        .map(|&(event, _)| Op::Event { event })
        .collect();
    assert_eq!(ops, decoded);
    // Only the compute partial flush runs on compute; the stall needs the
    // graphics prefetch parser.
    assert_eq!(
        run(&m, Queue::Compute, &event(CS_PARTIAL_FLUSH).unwrap()).unwrap(),
        [Op::Event {
            event: CS_PARTIAL_FLUSH
        }]
    );
    assert_eq!(
        run(&m, Queue::Compute, &STALL),
        Err(Reason::WrongQueue {
            opcode: op::PFP_SYNC_ME
        })
    );
    // The compute barrier, a partial flush then an acquire over all of
    // memory or a range, runs on either queue; the acquire is one command.
    let barrier = |cache, base, size| {
        [
            &event(CS_PARTIAL_FLUSH).unwrap()[..],
            &acquire(cache, base, size).unwrap(),
        ]
        .concat()
    };
    for queue in [Queue::Graphics, Queue::Compute] {
        for words in [
            barrier(ACQUIRE_CACHE, 0, 0),
            barrier(0x200, 0, 0),
            barrier(0x2_D388, TARGET + 3, 0x1001),
            barrier(0x380, (1 << 48) - 1, 1),
        ] {
            assert_eq!(
                run(&m, queue, &words).unwrap(),
                [
                    Op::Event {
                        event: CS_PARTIAL_FLUSH
                    },
                    Op::Acquire
                ],
                "{words:x?}"
            );
        }
    }
    // Padding of any length is skipped and ends exactly where it should:
    // a write after it still decodes. A stale flip under the padding is
    // not revived, because its first payload dword is written.
    for dwords in [1u32, 2, 7, 8, 300, MAX_NOP_DWORDS + 1] {
        let mut words = vec![0; dwords as usize];
        for chunk in words.chunks_mut(FLIP_DWORDS) {
            let n = chunk.len();
            chunk.copy_from_slice(&FLIP.encode()[..n]);
        }
        for (at, header) in nops(dwords) {
            words[at as usize] = header;
            if let Some(first) = words.get_mut(at as usize + 1)
                && nw_gpu::pm4::packet_size(header) > 1
            {
                *first = NOP_FIRST;
            }
        }
        words.extend(write_data(TARGET, &[dwords]));
        for queue in [Queue::Graphics, Queue::Compute] {
            let ops = run(&m, queue, &words).unwrap();
            assert_eq!(ops.len(), 1, "{dwords} {queue:?}");
            assert!(matches!(ops[0], Op::WriteData { .. }), "{dwords}");
        }
    }
}
