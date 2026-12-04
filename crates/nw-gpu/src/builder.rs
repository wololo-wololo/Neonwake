//! Packets the command-buffer builder services write and [`crate::decode`]
//! reads (#142).
//!
//! The builder services are host implementations of a command-buffer
//! library, so the encoding of what they append is the repository's own;
//! only the decoder and the executor consume it. Two packets exist:
//!
//! - **Flip**: a type-3 `NOP` whose payload starts with [`FLIP_SIGNATURE`].
//!   The command processor skips a NOP, so the packet carries host data
//!   without being a hardware command, as drivers' NOP-embedded markers
//!   do. Layout in dwords: the NOP header ([`FLIP_DWORDS`] long), the
//!   signature, the display handle, the buffer index (`i32`, -1 for a blank
//!   flip), the flip mode (carried, not interpreted) and the argument (low,
//!   then high dword). A NOP with the signature and any other length is
//!   malformed, never skipped.
//! - **Event**: an addressless `EVENT_WRITE` of one of [`EVENTS`] with
//!   event index 0, in AMD's public packet layout.

use crate::pm4::op;

/// The first payload dword of a flip packet ("NWFL").
pub const FLIP_SIGNATURE: u32 = u32::from_be_bytes(*b"NWFL");
/// Dwords of a flip packet, header included.
pub const FLIP_DWORDS: usize = 7;
/// AMD `FLUSH_AND_INV_DB_META`: flush and invalidate the depth metadata
/// cache (Mesa's public `VGT_EVENT_TYPE` values).
pub const FLUSH_AND_INV_DB_META: u32 = 0x2C;
/// AMD `FLUSH_AND_INV_CB_META`: flush and invalidate the color metadata
/// cache.
pub const FLUSH_AND_INV_CB_META: u32 = 0x2E;
/// The events the event builder writes.
pub const EVENTS: [u32; 2] = [FLUSH_AND_INV_DB_META, FLUSH_AND_INV_CB_META];

/// One flip request in a draw command buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flip {
    pub display: u32,
    /// A registered buffer's index, or -1 for a blank flip.
    pub index: i32,
    /// The requested flip timing; carried, not interpreted.
    pub mode: u32,
    pub argument: u64,
}

impl Flip {
    /// The flip packet. O(1).
    pub fn encode(self) -> [u32; FLIP_DWORDS] {
        [
            nop_header(),
            FLIP_SIGNATURE,
            self.display,
            self.index as u32,
            self.mode,
            self.argument as u32,
            (self.argument >> 32) as u32,
        ]
    }

    /// The flip a NOP payload carries: `None` without the signature, and
    /// `Some(None)` for a signed payload of the wrong length.
    pub(crate) fn decode(payload: &[u32]) -> Option<Option<Self>> {
        if payload.first() != Some(&FLIP_SIGNATURE) {
            return None;
        }
        let &[_, display, index, mode, low, high] = payload else {
            return Some(None);
        };
        Some(Some(Self {
            display,
            index: index as i32,
            mode,
            argument: u64::from(low) | u64::from(high) << 32,
        }))
    }
}

const fn nop_header() -> u32 {
    crate::pm4::make_unchecked(FLIP_DWORDS as u32, op::NOP, 0)
}

/// Dwords of an event packet, header included.
pub const EVENT_DWORDS: usize = 2;

/// The `EVENT_WRITE` packet of `event` (index 0), or `None` unless it is
/// one of [`EVENTS`]. O(1).
pub fn event(event: u32) -> Option<[u32; EVENT_DWORDS]> {
    let header = crate::pm4::make_unchecked(EVENT_DWORDS as u32, op::EVENT_WRITE, 0);
    EVENTS.contains(&event).then_some([header, event])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::type3_header;

    #[test]
    fn a_flip_round_trips_through_its_packet() {
        let flip = Flip {
            display: 3,
            index: -1,
            mode: 9,
            argument: 0x8000_0001_0000_0002,
        };
        let words = flip.encode();
        assert_eq!(words[0], type3_header(7, op::NOP, 0, false, false).unwrap());
        assert_eq!(crate::pm4::packet_size(words[0]) as usize, FLIP_DWORDS);
        assert_eq!(Flip::decode(&words[1..]), Some(Some(flip)));
        assert_eq!(Flip::decode(&words[1..6]), Some(None), "short");
        assert_eq!(Flip::decode(&[0, 1, 2, 3, 4, 5]), None, "unsigned");
        assert_eq!(Flip::decode(&[]), None);
    }

    #[test]
    fn only_the_listed_events_have_a_packet() {
        let header = type3_header(2, op::EVENT_WRITE, 0, false, false).unwrap();
        for e in 0..0x100 {
            let expected = EVENTS.contains(&e).then_some([header, e]);
            assert_eq!(event(e), expected, "{e:#x}");
        }
    }
}
