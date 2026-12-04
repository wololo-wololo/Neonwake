//! Packets the command-buffer builder services write and [`crate::decode`]
//! reads (#142).
//!
//! The builder services are host implementations of a command-buffer
//! library, so the encoding of what they append is the repository's own;
//! only the decoder and the executor consume it. Where a hardware packet
//! means what a builder call asks, that packet is written:
//!
//! - **Flip**: a type-3 `NOP` whose payload starts with [`FLIP_SIGNATURE`].
//!   The command processor skips a NOP, so the packet carries host data
//!   without being a hardware command, as drivers' NOP-embedded markers
//!   do. Layout in dwords: the NOP header ([`FLIP_DWORDS`] long), the
//!   signature, the display handle, the buffer index (`i32`, -1 for a blank
//!   flip), the flip mode (carried, not interpreted) and the argument (low,
//!   then high dword). A NOP with the signature and any other length is
//!   malformed, never skipped.
//! - **Event**: an addressless `EVENT_WRITE` of one of [`EVENTS`] with the
//!   event index the hardware requires for it, in AMD's public layout.
//! - **Stall**: a `PFP_SYNC_ME`, which holds the prefetch parser until the
//!   micro engine catches up.
//! - **Acquire**: an `ACQUIRE_MEM` in its RDNA form ([`acquire`]) whose
//!   `GCR_CNTL` is the call's cache actions ([`ACQUIRE_CACHE`]) and whose
//!   coherence range is the call's, or all of memory.
//! - **Padding**: type-3 `NOP`s ([`nops`]), at most [`MAX_NOP_DWORDS`] each,
//!   or the one-dword NOP for a single dword.

use crate::pm4::{self, op};

/// The first payload dword of a flip packet ("NWFL").
pub const FLIP_SIGNATURE: u32 = u32::from_be_bytes(*b"NWFL");
/// Dwords of a flip packet, header included.
pub const FLIP_DWORDS: usize = 7;
/// AMD `CS_PARTIAL_FLUSH`: wait for earlier compute work (Mesa's public
/// `VGT_EVENT_TYPE` values).
pub const CS_PARTIAL_FLUSH: u32 = 0x07;
/// AMD `VS_PARTIAL_FLUSH`: wait for earlier vertex work.
pub const VS_PARTIAL_FLUSH: u32 = 0x0F;
/// AMD `PS_PARTIAL_FLUSH`: wait for earlier pixel work.
pub const PS_PARTIAL_FLUSH: u32 = 0x10;
/// AMD `FLUSH_AND_INV_DB_META`: flush and invalidate the depth metadata
/// cache.
pub const FLUSH_AND_INV_DB_META: u32 = 0x2C;
/// AMD `FLUSH_AND_INV_CB_META`: flush and invalidate the color metadata
/// cache.
pub const FLUSH_AND_INV_CB_META: u32 = 0x2E;
/// The events the event builder writes, each with its hardware event index
/// (4 for a partial flush, 0 otherwise).
pub const EVENTS: [(u32, u32); 5] = [
    (CS_PARTIAL_FLUSH, 4),
    (VS_PARTIAL_FLUSH, 4),
    (PS_PARTIAL_FLUSH, 4),
    (FLUSH_AND_INV_DB_META, 0),
    (FLUSH_AND_INV_CB_META, 0),
];
/// Dwords of the longest NOP [`nops`] writes: the maximum-count NOP is the
/// one-dword encoding, so one count below it.
pub const MAX_NOP_DWORDS: u32 = pm4::MAX_LENGTH - 1;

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
            pm4::make_unchecked(FLIP_DWORDS as u32, op::NOP, 0),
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

/// Dwords of an event packet, header included.
pub const EVENT_DWORDS: usize = 2;

/// The `EVENT_WRITE` packet of `event` with its hardware index, or `None`
/// unless it is one of [`EVENTS`]. O(1).
pub fn event(event: u32) -> Option<[u32; EVENT_DWORDS]> {
    let header = pm4::make_unchecked(EVENT_DWORDS as u32, op::EVENT_WRITE, 0);
    let &(_, index) = EVENTS.iter().find(|&&(e, _)| e == event)?;
    Some([header, event | index << 8])
}

/// The `PFP_SYNC_ME` packet: its one payload dword is reserved (0).
pub const STALL: [u32; 2] = [pm4::make_unchecked(2, op::PFP_SYNC_ME, 0), 0];

/// GFX10 `GCR_CNTL` field values (AMD's public register layout, Mesa's
/// `S_586_*`): the cache actions an acquire may carry.
pub mod gcr {
    /// `GL1_RANGE` = 2: act on the coherence range only.
    pub const GL1_RANGE: u32 = 2 << 2;
    /// Invalidate the metadata cache.
    pub const GLM_INV: u32 = 1 << 5;
    /// Invalidate the scalar cache.
    pub const GLK_INV: u32 = 1 << 7;
    /// Invalidate the vector L0 cache.
    pub const GLV_INV: u32 = 1 << 8;
    /// Invalidate the GL1 cache.
    pub const GL1_INV: u32 = 1 << 9;
    /// `GL2_RANGE` = 2: act on the coherence range only.
    pub const GL2_RANGE: u32 = 2 << 11;
    /// Invalidate the GL2 cache.
    pub const GL2_INV: u32 = 1 << 14;
    /// Write back the GL2 cache.
    pub const GL2_WB: u32 = 1 << 15;
    /// `SEQ` = 2: the actions in reverse order.
    pub const SEQ_REVERSE: u32 = 2 << 16;
}

/// The `GCR_CNTL` bits an acquire may set: invalidations and write-backs
/// of the shader caches, their range-only forms and their reverse order.
/// The executor honours each as part of one full memory barrier in command
/// order, a superset of any of them; every other bit (discards, unsequenced
/// or physical-address forms, reserved bits) is refused.
pub const ACQUIRE_CACHE: u32 = gcr::GL1_RANGE
    | gcr::GLM_INV
    | gcr::GLK_INV
    | gcr::GLV_INV
    | gcr::GL1_INV
    | gcr::GL2_RANGE
    | gcr::GL2_INV
    | gcr::GL2_WB
    | gcr::SEQ_REVERSE;
/// The one poll interval the acquire builder accepts, written unchanged. It
/// only paces the command processor's coherence polling.
pub const ACQUIRE_POLL: u32 = 0x190;
/// Dwords of an `ACQUIRE_MEM` packet, header included.
pub const ACQUIRE_DWORDS: usize = 8;
/// The coherence range that covers all of memory (size, size high, base,
/// base high, in 256-byte units), as Mesa's gfx10 barriers write it.
pub const WHOLE_MEMORY: [u32; 4] = [u32::MAX, 0xFF_FFFF, 0, 0];
/// Exclusive end of the 48-bit packet address space, in 256-byte units.
pub const ADDRESS_END_256: u64 = 1 << 40;

/// The `ACQUIRE_MEM` packet for cache actions `cache` over `size` bytes at
/// `base`, or over all of memory when both are 0; `None` for an action
/// outside [`ACQUIRE_CACHE`], an empty range at a non-zero base, or a range
/// past the 48-bit address space. A range is widened to whole 256-byte
/// units, the packet's granularity. Payload: coherence control (0), size
/// (2), base (2), [`ACQUIRE_POLL`] and `GCR_CNTL`. O(1).
pub fn acquire(cache: u32, base: u64, size: u64) -> Option<[u32; ACQUIRE_DWORDS]> {
    if cache & !ACQUIRE_CACHE != 0 {
        return None;
    }
    let [size_lo, size_hi, base_lo, base_hi] = if (base, size) == (0, 0) {
        WHOLE_MEMORY
    } else {
        let end = base.checked_add(size).filter(|_| size != 0)?.div_ceil(256);
        if end > ADDRESS_END_256 {
            return None;
        }
        let (start, units) = (base / 256, end - base / 256);
        [
            units as u32,
            (units >> 32) as u32,
            start as u32,
            (start >> 32) as u32,
        ]
    };
    Some([
        pm4::make_unchecked(ACQUIRE_DWORDS as u32, op::ACQUIRE_MEM, 0),
        0,
        size_lo,
        size_hi,
        base_lo,
        base_hi,
        ACQUIRE_POLL,
        cache,
    ])
}

/// The NOPs that fill exactly `dwords` dwords, as `(dword offset, NOP
/// header)`: [`MAX_NOP_DWORDS`]-dword NOPs, then one for the rest (the
/// one-dword NOP for a single dword). Nothing for 0. O(dwords /
/// MAX_NOP_DWORDS).
///
/// A NOP's payload is skipped, so only its header (and, by the caller, its
/// first payload dword) need be written; see [`NOP_FIRST`].
pub fn nops(dwords: u32) -> impl Iterator<Item = (u32, u32)> {
    (0..dwords).step_by(MAX_NOP_DWORDS as usize).map(move |at| {
        let len = (dwords - at).min(MAX_NOP_DWORDS);
        (at, pm4::make_unchecked(len, op::NOP, 0))
    })
}

/// The first payload dword a padding NOP is given. Stale bytes after a NOP
/// header could otherwise start with [`FLIP_SIGNATURE`] and turn padding
/// into a flip, so a NOP with a payload always has this one written.
pub const NOP_FIRST: u32 = 0;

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
        // Written out, not derived from the table.
        let expected = |e| match e {
            0x07 | 0x0F | 0x10 => Some([header, e | 4 << 8]),
            0x2C | 0x2E => Some([header, e]),
            _ => None,
        };
        for e in 0..0x100 {
            assert_eq!(event(e), expected(e), "{e:#x}");
        }
    }

    #[test]
    fn the_stall_is_a_pfp_sync_me() {
        let header = type3_header(2, op::PFP_SYNC_ME, 0, false, false).unwrap();
        assert_eq!(STALL, [header, 0]);
    }

    #[test]
    fn acquires_carry_their_cache_actions_and_range() {
        // Written out, not derived from the constants.
        let header = type3_header(8, op::ACQUIRE_MEM, 0, false, false).unwrap();
        assert_eq!(header, 0xC006_5800);
        let whole = |cache| [header, 0, u32::MAX, 0xFF_FFFF, 0, 0, 0x190, cache];
        for cache in [0, 0x200, 0x280, 0x300, 0x380, 0x2_0380 | 0x20, 0x2_D3A8] {
            assert_eq!(acquire(cache, 0, 0), Some(whole(cache)), "{cache:#x}");
        }
        // A range widens to whole 256-byte units.
        assert_eq!(
            acquire(0x2_D388, 0x1234_5680, 0x100),
            Some([header, 0, 2, 0, 0x12_3456, 0, 0x190, 0x2_D388])
        );
        assert_eq!(
            acquire(0x200, 0x100, 0x100),
            Some([header, 0, 1, 0, 1, 0, 0x190, 0x200])
        );
        // A range from 0, and one ending exactly at the 48-bit end.
        assert_eq!(
            acquire(0x200, 0, 1),
            Some([header, 0, 1, 0, 0, 0, 0x190, 0x200])
        );
        let top = (1u64 << 48) - 0x200;
        assert_eq!(
            acquire(0x200, top, 0x200),
            Some([header, 0, 2, 0, 0xFFFF_FFFE, 0xFF, 0x190, 0x200])
        );
        // Every bit outside the set, an empty range at a non-zero base, a
        // range past the address space, and one that wraps.
        for bit in (0..32).map(|b| 1u32 << b).filter(|b| b & 0x2_D3A8 == 0) {
            assert_eq!(acquire(0x200 | bit, 0, 0), None, "{bit:#x}");
        }
        assert_eq!(acquire(0x200, 0x100, 0), None);
        assert_eq!(acquire(0x200, top, 0x201), None);
        assert_eq!(acquire(0x200, u64::MAX, 2), None);
    }

    #[test]
    fn nops_fill_exactly_the_dwords_asked() {
        let one = 0xFFFF_1000;
        let nop = |n| type3_header(n, op::NOP, 0, false, false).unwrap();
        let max = MAX_NOP_DWORDS;
        assert_eq!(nops(0).count(), 0);
        assert_eq!(nops(1).collect::<Vec<_>>(), [(0, one)]);
        assert_eq!(nops(2).collect::<Vec<_>>(), [(0, nop(2))]);
        assert_eq!(nops(max).collect::<Vec<_>>(), [(0, nop(max))]);
        assert_eq!(
            nops(max + 1).collect::<Vec<_>>(),
            [(0, nop(max)), (max, one)]
        );
        assert_eq!(
            nops(2 * max + 5).collect::<Vec<_>>(),
            [(0, nop(max)), (max, nop(max)), (2 * max, nop(5))]
        );
        // Each NOP is as long as the walk steps over, and the walk ends
        // exactly at the end.
        for n in [1, 2, 3, max - 1, max, max + 1, max + 2, 3 * max] {
            let mut next = 0;
            for (at, header) in nops(n) {
                assert_eq!(at, next, "{n}");
                assert_eq!(crate::pm4::opcode(header), op::NOP);
                next += crate::pm4::packet_size(header);
            }
            assert_eq!(next, n);
        }
    }
}
