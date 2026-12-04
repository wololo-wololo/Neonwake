use nw_gpu::{
    decode::{Op, Queue, Reason, decode},
    pm4::op,
    type3_header,
};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};

struct EventPacket(Memory);

impl EventPacket {
    fn new() -> Self {
        let memory = Memory::new(8);
        let backing = memory.allocate(8).unwrap();
        let address = GuestVa(0x10000);
        memory
            .map(
                ByteRange::new(address, 8).unwrap(),
                backing,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
        let header = type3_header(2, op::EVENT_WRITE, 0, false, false).unwrap();
        memory.write_exact(address, &header.to_le_bytes()).unwrap();
        Self(memory)
    }

    fn decode(&self, queue: Queue, control: u32) -> Result<Op, Reason> {
        self.0
            .write_exact(GuestVa(0x10004), &control.to_le_bytes())
            .unwrap();
        decode(&self.0, queue, GuestVa(0x10000), 2)
            .map(|mut d| d.commands.remove(0).op)
            .map_err(|error| error.reason)
    }
}

#[test]
fn addressless_flushes_require_their_engine_and_hardware_index() {
    let packet = EventPacket::new();
    for queue in [Queue::Graphics, Queue::Compute] {
        // AMD's GFX10 event_type/event_index pairs for these addressless
        // flushes. Index 4 denotes a partial flush; index 0 denotes "other".
        for kind in 0..64 {
            for index in 0..16 {
                let accepted = match (kind, index) {
                    (0x07, 4) => true, // CS_PARTIAL_FLUSH
                    // VS/PS partial flush; VGT_FLUSH and the color and depth
                    // metadata flush-and-invalidate events.
                    (0x0f | 0x10, 4) | (0x24 | 0x2c | 0x2e, 0) => queue == Queue::Graphics,
                    _ => false,
                };
                let result = packet.decode(queue, kind | index << 8);
                if accepted {
                    assert_eq!(result, Ok(Op::Event { event: kind }));
                } else {
                    assert!(
                        matches!(
                            result,
                            Err(Reason::UnsupportedField { .. } | Reason::WrongQueue { .. })
                        ),
                        "{queue:?} kind={kind:#x} index={index} {result:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn extra_event_controls_are_not_silently_discarded() {
    let packet = EventPacket::new();
    for queue in [Queue::Graphics, Queue::Compute] {
        for bit in (6..8).chain(12..32) {
            let result = packet.decode(queue, 0x407 | (1 << bit));
            assert!(
                matches!(result, Err(Reason::UnsupportedField { .. })),
                "{queue:?} bit={bit}"
            );
        }
    }
}
