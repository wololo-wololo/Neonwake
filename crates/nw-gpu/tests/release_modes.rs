use nw_gpu::{
    decode::{Op, Queue, Reason, decode},
    pm4::op,
    type3_header,
};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};

const BOTTOM_OF_PIPE: u32 = 0x28 | 5 << 8;
const DST: u32 = 0x1100;

fn release(event: u32, control: u32, context: u32) -> Result<Op, Reason> {
    let m = Memory::new(0x200);
    let backing = m.allocate(0x200).unwrap();
    let root = GuestVa(0x1000);
    m.map(
        ByteRange::new(root, 0x200).unwrap(),
        backing,
        0,
        Protection::ReadWrite,
    )
    .unwrap();
    let words = [
        type3_header(8, op::RELEASE_MEM, 0, false, false).unwrap(),
        event,
        control,
        DST,
        0,
        0x1234,
        0x5678,
        context,
    ];
    let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    m.write_exact(root, &bytes).unwrap();
    decode(&m, Queue::Graphics, root, 8)
        .map(|d| d.commands.into_iter().next().unwrap().op)
        .map_err(|e| e.reason)
}

fn rejected(event: u32, control: u32, context: u32) {
    assert!(
        matches!(
            release(event, control, context),
            Err(Reason::UnsupportedField {
                opcode: op::RELEASE_MEM,
                ..
            })
        ),
        "event={event:#x} control={control:#x} context={context:#x}"
    );
}

#[test]
fn release_does_not_discard_cache_wait_or_stage_controls() {
    for event in [
        0x28,
        0x28 | 6 << 8,
        0x2f | 5 << 8,
        BOTTOM_OF_PIPE | 1 << 7,
        BOTTOM_OF_PIPE | 1 << 21,
        BOTTOM_OF_PIPE | 1 << 25,
    ] {
        rejected(event, 0, 0);
    }
}

#[test]
fn release_does_not_discard_notification_controls() {
    rejected(BOTTOM_OF_PIPE, 1 << 22, 0);
    rejected(BOTTOM_OF_PIPE, 1 << 24, 7);
    for (interrupt, data) in [(1, 1), (2, 0), (3, 1), (4, 0), (5, 1)] {
        rejected(BOTTOM_OF_PIPE, interrupt << 24 | data << 29, 0);
    }
}

#[test]
fn supported_release_modes_have_distinct_operations() {
    for (interrupt, data) in [(0, 0), (1, 0), (0, 1), (2, 1), (0, 2), (2, 2)] {
        let write = match data {
            0 => None,
            1 => Some((ByteRange::new(GuestVa(DST.into()), 4).unwrap(), 0x1234)),
            _ => Some((
                ByteRange::new(GuestVa(DST.into()), 8).unwrap(),
                0x5678_0000_1234,
            )),
        };
        assert_eq!(
            release(BOTTOM_OF_PIPE, interrupt << 24 | data << 29, 0),
            Ok(Op::Release {
                event: 0x28,
                write,
                interrupt: interrupt != 0
            })
        );
    }
}
