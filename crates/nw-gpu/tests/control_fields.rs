use nw_gpu::{
    decode::{Queue, Reason, decode},
    pm4::op,
    type3_header,
};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};

fn packet(op: u32, payload: &[u32]) -> Vec<u32> {
    let mut result = vec![type3_header(payload.len() as u32 + 1, op, 0, false, false).unwrap()];
    result.extend_from_slice(payload);
    result
}
fn rejects(words: Vec<u32>, opcode: u32) {
    let m = Memory::new(0x2000);
    let b = m.allocate(0x2000).unwrap();
    m.map(
        ByteRange::new(GuestVa(0x1000), 0x2000).unwrap(),
        b,
        0,
        Protection::ReadWrite,
    )
    .unwrap();
    m.write_exact(
        GuestVa(0x1000),
        &words
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let reason = decode(&m, Queue::Graphics, GuestVa(0x1000), words.len() as u32)
        .unwrap_err()
        .reason;
    assert!(
        matches!(reason, Reason::UnsupportedField { opcode: o, .. } if o == opcode),
        "{reason:?}"
    );
}
#[test]
fn discarded_controls_never_become_the_default_operation() {
    let mut registers = packet(op::SET_SH_REG, &[0, 7]);
    registers[0] |= 4; // Reset-filter-CAM is not represented in register IR.
    rejects(registers, op::SET_SH_REG);
    rejects(
        packet(op::WRITE_DATA, &[5 << 8 | 1 << 20, 0x2000, 0, 7]),
        op::WRITE_DATA,
    );
    rejects(
        packet(op::DMA_DATA, &[1 << 31, 0x2000, 0, 0x2100, 0, 4]),
        op::DMA_DATA,
    );
    rejects(packet(op::INDEX_TYPE, &[4]), op::INDEX_TYPE);
    rejects(
        [
            packet(op::NUM_INSTANCES, &[1]),
            packet(op::DRAW_INDEX_AUTO, &[3, 2 | 1 << 4]),
        ]
        .concat(),
        op::DRAW_INDEX_AUTO,
    );
    rejects(
        packet(op::WAIT_REG_MEM, &[3 << 4 | 3, 0x2000, 0, 1, !0, 0]),
        op::WAIT_REG_MEM,
    );
}
