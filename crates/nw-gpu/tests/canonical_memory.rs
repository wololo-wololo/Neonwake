use nw_gpu::{
    decode::{Queue, Reason, decode},
    pm4::op,
    type3_header,
};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};

const BASE: u64 = 0x1200000000;
const ALIAS: u64 = BASE + 0x10000000;
fn packet(op: u32, payload: &[u32]) -> Vec<u32> {
    let mut words = vec![type3_header(payload.len() as u32 + 1, op, 0, false, false).unwrap()];
    words.extend_from_slice(payload);
    words
}
fn put(m: &Memory, va: u64, words: &[u32]) {
    m.write_exact(
        GuestVa(va),
        &words
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect::<Vec<_>>(),
    )
    .unwrap();
}
fn memory() -> Memory {
    let m = Memory::new(0x10000);
    let b = m.allocate(0x10000).unwrap();
    // Both views have nonzero and different backing offsets.
    m.map(
        ByteRange::new(GuestVa(BASE), 0x4000).unwrap(),
        b,
        0x1000,
        Protection::ReadWrite,
    )
    .unwrap();
    m.map(
        ByteRange::new(GuestVa(ALIAS), 0x4000).unwrap(),
        b,
        0x2000,
        Protection::ReadWrite,
    )
    .unwrap();
    m
}
#[test]
fn alias_write_to_fetched_commands_is_rejected() {
    let m = memory();
    let words = packet(
        op::WRITE_DATA,
        &[5 << 8, ALIAS as u32, (ALIAS >> 32) as u32, 0],
    );
    put(&m, BASE + 0x1000, &words);
    assert_eq!(
        decode(
            &m,
            Queue::Graphics,
            GuestVa(BASE + 0x1000),
            words.len() as u32
        )
        .unwrap_err()
        .reason,
        Reason::WritesCommands { address: ALIAS }
    );
    m.shutdown().unwrap(); // Error return released mapping and byte pins.
}
#[test]
fn fetch_of_gpu_written_alias_is_rejected() {
    let m = memory();
    put(&m, ALIAS, &packet(op::EVENT_WRITE, &[0x407])); // CS_PARTIAL_FLUSH
    let dst = BASE + 0x1000;
    let words = [
        packet(op::WRITE_DATA, &[5 << 8, dst as u32, (dst >> 32) as u32, 0]),
        packet(
            op::INDIRECT_BUFFER,
            &[ALIAS as u32, (ALIAS >> 32) as u32, 2 | 1 << 23],
        ),
    ]
    .concat();
    put(&m, BASE, &words);
    assert_eq!(
        decode(&m, Queue::Compute, GuestVa(BASE), words.len() as u32)
            .unwrap_err()
            .reason,
        Reason::GpuProducedCommands { address: ALIAS }
    );
    m.shutdown().unwrap();
}
