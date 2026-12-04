use nw_gpu::{
    decode::{Decoded, Error, Queue, Reason, decode},
    pm4::{self, op},
    type3_header,
};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};

const ROOT: u64 = 0x10000;
const CHILD: u32 = 0x11000;

fn packet(opcode: u32, payload: &[u32]) -> Vec<u32> {
    let mut words = vec![type3_header(1 + payload.len() as u32, opcode, 0, false, false).unwrap()];
    words.extend_from_slice(payload);
    words
}

fn run(queue: Queue, words: &[u32]) -> Result<Decoded, Error> {
    let memory = Memory::new(0x4000);
    let backing = memory.allocate(0x4000).unwrap();
    memory
        .map(
            ByteRange::new(GuestVa(ROOT), 0x4000).unwrap(),
            backing,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    memory.write_exact(GuestVa(ROOT), &bytes).unwrap();
    memory
        .write_exact(GuestVa(u64::from(CHILD)), &pm4::FILLER.to_le_bytes())
        .unwrap();
    decode(&memory, queue, GuestVa(ROOT), words.len() as u32)
}

fn rejects(queue: Queue, words: &[u32], opcode: u32) {
    let error = run(queue, words).unwrap_err();
    assert!(
        matches!(error.reason, Reason::UnsupportedField { opcode: op, .. } if op == opcode),
        "{error:?}"
    );
}

#[test]
fn indirect_buffers_use_the_selected_engines_control_format() {
    let valid = 1 << 23;
    for (queue, control) in [(Queue::Graphics, 1), (Queue::Compute, valid | 1)] {
        let ib = |control| packet(op::INDIRECT_BUFFER, &[CHILD, 0, control]);
        assert_eq!(run(queue, &ib(control)).unwrap().buffers.len(), 2);
        rejects(queue, &ib(control ^ valid), op::INDIRECT_BUFFER);
        rejects(queue, &ib(control | 1 << 24), op::INDIRECT_BUFFER);
        rejects(queue, &ib(control | 1 << 30), op::INDIRECT_BUFFER);
    }
}

#[test]
fn predicated_draw_cannot_become_unconditional() {
    let mut draw = packet(op::DRAW_INDEX_AUTO, &[3, 2]);
    draw[0] |= 1;
    let words = [packet(op::NUM_INSTANCES, &[1]), draw].concat();
    rejects(Queue::Graphics, &words, op::DRAW_INDEX_AUTO);
}

#[test]
fn indirect_dma_offsets_are_not_absolute_accesses() {
    for flag in [1 << 1, 1 << 2] {
        let words = packet(op::DMA_DATA, &[flag, 0x40, 0, 0x80, 0, 4]);
        rejects(Queue::Graphics, &words, op::DMA_DATA);
    }
}

#[test]
fn state_stack_and_context_shadowing_require_distinct_operations() {
    for command in [1, 2, 3] {
        rejects(
            Queue::Graphics,
            &packet(op::CLEAR_STATE, &[command]),
            op::CLEAR_STATE,
        );
    }
    for payload in [[0x80000002, 0], [0, 0x80000002]] {
        rejects(
            Queue::Graphics,
            &packet(op::CONTEXT_CONTROL, &payload),
            op::CONTEXT_CONTROL,
        );
    }
}

/// An acquire is one full memory barrier in command order, so its range and
/// the modelled cache actions are honoured as a superset; every other
/// coherence control, cache bit, poll-interval bit or out-of-space range is
/// refused rather than dropped. Values written out, not shared with the
/// decoder.
#[test]
fn acquire_ranges_and_cache_actions_are_a_full_barrier_or_refused() {
    const CACHE: u32 = 0x2_D3A8;
    let acquire = |payload: [u32; 7]| packet(op::ACQUIRE_MEM, &payload);
    let whole = |poll, cache| [0, u32::MAX, 0xFF_FFFF, 0, 0, poll, cache];
    for queue in [Queue::Graphics, Queue::Compute] {
        let accepted = |payload: [u32; 7]| {
            let commands = run(queue, &acquire(payload)).unwrap().commands;
            assert_eq!(commands.len(), 1, "{payload:x?}");
            assert_eq!(commands[0].op, nw_gpu::decode::Op::Acquire, "{payload:x?}");
        };
        let reason = |payload: [u32; 7]| run(queue, &acquire(payload)).unwrap_err().reason;
        for bit in (0..32).map(|b| 1u32 << b) {
            let payload = whole(0x190, bit);
            if bit & CACHE != 0 {
                accepted(payload);
            } else {
                rejects(queue, &acquire(payload), op::ACQUIRE_MEM);
            }
            // Any coherence control, and a poll interval past 16 bits.
            let mut control = whole(0x190, 0x200);
            control[0] = bit;
            rejects(queue, &acquire(control), op::ACQUIRE_MEM);
            let poll = whole(bit, 0x200);
            if bit >> 16 == 0 {
                accepted(poll);
            } else {
                rejects(queue, &acquire(poll), op::ACQUIRE_MEM);
            }
        }
        accepted(whole(0x190, CACHE));
        accepted([0; 7]);
        // Ranges in 256-byte units: up to the 48-bit end, not past it.
        for (size, size_hi, base, base_hi) in [
            (1, 0, 0, 0),
            (0, 0, 7, 0),
            (2, 0, 0xFFFF_FFFE, 0xFF),
            (0, 1, 0, 0xFF),
            (0, 0x100, 0, 0),
        ] {
            accepted([0, size, size_hi, base, base_hi, 0x190, 0x2_D388]);
        }
        for (size, size_hi, base, base_hi) in [
            (3, 0, 0xFFFF_FFFE, 0xFF),
            (1, 0, 0, 0x100),
            (0, 0x101, 0, 0),
            (u32::MAX, 0xFF_FFFF, 1, 0),
            (u32::MAX, u32::MAX, u32::MAX, u32::MAX),
        ] {
            assert_eq!(
                reason([0, size, size_hi, base, base_hi, 0x190, 0x200]),
                Reason::AddressOverflow
            );
        }
    }
}

#[test]
fn indirect_draw_register_destinations_cannot_disappear() {
    for (opcode, source) in [(op::DRAW_INDIRECT, 2), (op::DRAW_INDEX_INDIRECT, 0)] {
        for (vertex_location, instance_location) in [(7, 0), (0, 9)] {
            let words = [
                packet(op::SET_BASE, &[1, CHILD, 0]),
                packet(op::INDEX_BASE, &[CHILD, 0]),
                packet(op::INDEX_BUFFER_SIZE, &[4]),
                packet(op::INDEX_TYPE, &[0]),
                packet(opcode, &[0, vertex_location, instance_location, source]),
            ]
            .concat();
            rejects(Queue::Graphics, &words, opcode);
        }
    }
}
