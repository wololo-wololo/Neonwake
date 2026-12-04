//! Bounded PM4 packet framing for immutable synthetic/replay snapshots.
//!
//! [`Packets`] only frames a snapshot. [`decode`] follows indirect buffers in
//! canonical guest memory and decodes a bounded packet subset into ordered
//! commands; it does not execute them or establish GPU completion.
#![forbid(unsafe_code)]

pub mod authoring;
pub mod builder;
pub mod decode;
pub mod graphics;
pub mod ngg;
pub mod ordered;
pub mod pm4;
pub mod waves;

pub const MAX_STREAM_DWORDS: usize = 1024 * 1024 / 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Empty,
    TooLarge,
    UnsupportedType {
        offset: usize,
        packet_type: u32,
    },
    Truncated {
        offset: usize,
        required: usize,
        remaining: usize,
    },
    InvalidHeaderFields,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet<'a> {
    /// Dword offset in this snapshot, not a guest address.
    pub offset: usize,
    pub header: u32,
    pub payload: &'a [u32],
}

/// Header fields are retained even for unknown opcodes and private NOPs.
/// Framing success must never be treated as permission to execute a packet.
pub struct Packets<'a> {
    words: &'a [u32],
    offset: usize,
}

impl<'a> Packets<'a> {
    pub fn new(words: &'a [u32]) -> Result<Self, Error> {
        if words.is_empty() {
            return Err(Error::Empty);
        }
        if words.len() > MAX_STREAM_DWORDS {
            return Err(Error::TooLarge);
        }
        Ok(Self { words, offset: 0 })
    }
}

impl<'a> Iterator for Packets<'a> {
    type Item = Result<Packet<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.offset == self.words.len() {
            return None;
        }
        let result = packet_at(self.words, self.offset);
        self.offset = match &result {
            Ok(packet) => packet.offset + 1 + packet.payload.len(),
            Err(_) => self.words.len(),
        };
        Some(result)
    }
}

/// Frames the packet starting at `offset`, which must be inside `words`.
/// Shared by [`Packets`] and the command decoder.
pub(crate) fn packet_at(words: &[u32], offset: usize) -> Result<Packet<'_>, Error> {
    let header = words[offset];
    let packet_type = pm4::packet_type(header);
    if packet_type != 2 && packet_type != 3 {
        return Err(Error::UnsupportedType {
            offset,
            packet_type,
        });
    }
    let required = pm4::packet_size(header) as usize;
    let remaining = words.len() - offset;
    if required > remaining {
        return Err(Error::Truncated {
            offset,
            required,
            remaining,
        });
    }
    Ok(Packet {
        offset,
        header,
        payload: &words[offset + 1..offset + required],
    })
}

impl std::iter::FusedIterator for Packets<'_> {}

/// Build a type-3 header without silently masking invalid caller values.
/// The maximum-count NOP is reserved for the special one-dword encoding.
pub fn type3_header(
    dwords: u32,
    opcode: u32,
    custom: u32,
    predicated: bool,
    compute: bool,
) -> Result<u32, Error> {
    if opcode > 0xff
        || custom > 0x3f
        || !(2..=pm4::MAX_LENGTH).contains(&dwords) && !(dwords == 1 && opcode == pm4::op::NOP)
        || dwords == pm4::MAX_LENGTH && opcode == pm4::op::NOP
    {
        return Err(Error::InvalidHeaderFields);
    }
    Ok(pm4::make_unchecked(dwords, opcode, custom)
        | u32::from(predicated)
        | (u32::from(compute) << 1))
}
