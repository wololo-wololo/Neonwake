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

#[test]
fn acquire_range_and_cache_actions_cannot_disappear() {
    for index in [0, 1, 2, 3, 4, 6] {
        let mut payload = [0; 7];
        payload[index] = 1;
        rejects(
            Queue::Graphics,
            &packet(op::ACQUIRE_MEM, &payload),
            op::ACQUIRE_MEM,
        );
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
