//! Command-buffer builder services (#142): host implementations of the
//! command-buffer library calls that append to a guest command buffer, and
//! of the one that writes NOPs at a raw address. See docs/GPU_PROVIDERS.md.
//!
//! The guest allocates and initialises its own [`COMMAND_BUFFER_LEN`]-byte
//! command-buffer object (all fields little-endian):
//!
//! | Offset | Field |
//! | --- | --- |
//! | 0x00 | `u64` begin |
//! | 0x08 | `u64` end |
//! | 0x10 | `u64` cursor: where the next dword is written |
//! | 0x18 | `u64` current chunk end |
//! | 0x20 | `u64` out-of-space callback (a guest function) |
//! | 0x28 | `u64` callback user data |
//! | 0x30 | `u32` reserved dwords at the chunk end |
//!
//! The guest reads the cursor itself (to pad a chunk and to size its
//! submission), so a builder writes its packet at the cursor and advances
//! the cursor by exactly the packet's length. It reads only the cursor, the
//! chunk end and the reserved count, and writes only the cursor. It
//! answers the guest address of the packet it wrote: the cursor before the
//! call.
//!
//! No builder answer is an error: the guest checks none, so a refusal would
//! silently drop a command the submission then lacks. A fault, a packet
//! that does not fit before the reserved dwords, a misaligned cursor or an
//! argument outside the modelled set stops the session
//! (`UnsupportedProfile`) with guest memory unchanged. Running out of room
//! stops it too: the guest's out-of-space callback is guest code, which a
//! service cannot call.
use super::dispatch::{COMMAND_BUFFER_LEN, Service, int};
use super::errno::Errno;
use super::marshal::checked;
use super::{Signature, decode};
use crate::Error;
use crate::coordinator::{MemoryPort, Request, ServiceAccess};
use nw_gpu::builder::{
    ACQUIRE_DWORDS, ACQUIRE_POLL, CS_PARTIAL_FLUSH, EVENT_DWORDS, FLIP_DWORDS, Flip, NOP_FIRST,
    STALL, acquire, event, nops,
};
use nw_memory::{ByteRange, GuestVa};

/// Byte offset of the cursor in the command-buffer object, the only field
/// a builder writes.
const CURSOR: u64 = 0x10;
/// The object's 8-byte fields; the reserved count is the low half of the
/// last.
const FIELDS: usize = COMMAND_BUFFER_LEN as usize / 8;
const _: () = assert!(FIELDS * 8 == COMMAND_BUFFER_LEN as usize && FIELDS == 7);

/// Dwords of the longest fixed packet a builder appends.
const MAX_DWORDS: usize = max(
    max(FLIP_DWORDS, EVENT_DWORDS),
    max(ACQUIRE_DWORDS, STALL.len()),
);

const fn max(a: usize, b: usize) -> usize {
    if a > b { a } else { b }
}

/// What a builder writes.
enum Packet {
    /// These words, at most [`MAX_DWORDS`].
    Words([u32; MAX_DWORDS], usize),
    /// NOPs filling this many dwords.
    Nops(u32),
}

impl Packet {
    fn words(words: &[u32]) -> Self {
        let mut packet = [0; MAX_DWORDS];
        packet[..words.len()].copy_from_slice(words);
        Self::Words(packet, words.len())
    }

    /// Bytes the packet covers.
    fn len(&self) -> u64 {
        match *self {
            Self::Words(_, n) => n as u64 * 4,
            Self::Nops(dwords) => u64::from(dwords) * 4,
        }
    }

    /// Writes the packet at `at`, which the caller checked writable for
    /// [`Self::len`] bytes in this sealed epoch, so a failure is a host
    /// failure. A NOP's payload is skipped, so only its header and first
    /// payload dword are written: O(1) writes for words, O(dwords /
    /// `MAX_NOP_DWORDS`) for NOPs, each O(log M).
    fn write<P: MemoryPort>(
        &self,
        access: &mut ServiceAccess<'_, P>,
        at: u64,
    ) -> Result<(), Error> {
        match *self {
            Self::Words(words, n) => {
                let mut bytes = [0; MAX_DWORDS * 4];
                for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&words[..n]) {
                    *chunk = word.to_le_bytes();
                }
                access.write(GuestVa(at), &bytes[..n * 4])
            }
            Self::Nops(dwords) => {
                for (offset, header) in nops(dwords) {
                    let at = GuestVa(at + u64::from(offset) * 4);
                    let one = nw_gpu::pm4::packet_size(header) == 1;
                    let mut bytes = [0; 8];
                    bytes[..4].copy_from_slice(&header.to_le_bytes());
                    bytes[4..].copy_from_slice(&NOP_FIRST.to_le_bytes());
                    access.write(at, &bytes[..if one { 4 } else { 8 }])?;
                }
                Ok(())
            }
        }
    }
}

/// Serves one builder call. A fixed packet performs a constant number of
/// checks and copies. Canonical alias checks across S mapping spans cost
/// O(log M + S log S) for M mappings and allocate only for fragmented
/// ranges. Padding writes one header and payload prefix per NOP packet.
pub(super) fn serve<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    service: Service,
    signature: &Signature,
    request: &Request,
) -> Result<Result<u64, Errno>, Error> {
    let args = decode(access, signature, request)?.map_err(|_| Error::UnsupportedProfile)?;
    let packet = match service {
        Service::GpuCommandFlip => Packet::words(
            &Flip {
                display: int(&args, 1)? as u32,
                index: int(&args, 2)? as i32,
                mode: int(&args, 3)? as u32,
                argument: int(&args, 4)? as u64,
            }
            .encode(),
        ),
        Service::GpuCommandEvent => {
            if int(&args, 2)? != 0 {
                return Err(Error::UnsupportedProfile);
            }
            Packet::words(&event(int(&args, 1)? as u32).ok_or(Error::UnsupportedProfile)?)
        }
        // The compute command buffer has the same object; its event is the
        // compute partial flush, and its acquire carries the call's cache
        // actions and range (`nw_gpu::builder::acquire`).
        Service::GpuCommandComputeEvent => {
            if (int(&args, 1)?, int(&args, 2)?) != (i64::from(CS_PARTIAL_FLUSH), 0) {
                return Err(Error::UnsupportedProfile);
            }
            Packet::words(&event(CS_PARTIAL_FLUSH).ok_or(Error::Host)?)
        }
        Service::GpuCommandComputeAcquire => {
            if int(&args, 4)? != i64::from(ACQUIRE_POLL) {
                return Err(Error::UnsupportedProfile);
            }
            let (cache, base, size) = (int(&args, 1)? as u32, int(&args, 2)?, int(&args, 3)?);
            Packet::words(
                &acquire(cache, base as u64, size as u64).ok_or(Error::UnsupportedProfile)?,
            )
        }
        Service::GpuCommandStall => Packet::words(&STALL),
        Service::GpuCommandNop => Packet::Nops(int(&args, 1)? as u32),
        // Flips are accepted at once and no scan-out reads a buffer after
        // its flip, so every buffer is already safe to render into: nothing
        // is appended.
        Service::GpuCommandWaitSafe => Packet::Nops(0),
        Service::GpuCommandSetNop => {
            let at = int(&args, 0)? as u64;
            return set_nop(access, at, Packet::Nops(int(&args, 1)? as u32));
        }
        _ => return Err(Error::Host),
    };
    let (object, _) = args.buffer(0).ok_or(Error::Host)?;
    append(access, object, &packet)
}

/// Writes `packet` at the cursor of the command-buffer object at `object`
/// (checked readable and writable by marshalling), advances the cursor past
/// it and answers the packet's address, or stops the session with nothing
/// written.
fn append<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    object: GuestVa,
    packet: &Packet,
) -> Result<Result<u64, Errno>, Error> {
    let mut fields = [[0; 8]; FIELDS];
    access.read(object, fields.as_flattened_mut())?;
    // Only the cursor, the chunk end and the reserved count (the low half of
    // the last field) are read.
    let [_, _, cursor, chunk_end, _, _, last] = fields.map(u64::from_le_bytes);
    if packet.len() == 0 {
        // Nothing is written, so no room is needed: the guest clamps its
        // padding at 0 and asks for none even when its cursor is inside the
        // reserve.
        return if cursor.is_multiple_of(4) {
            Ok(Ok(cursor))
        } else {
            Err(Error::UnsupportedProfile)
        };
    }
    let reserved = u64::from(last as u32);
    // The room the guest itself counts: the chunk end less the reserved
    // dwords. A packet must end at or before it.
    let limit = chunk_end.checked_sub(reserved * 4);
    let next = cursor
        .checked_add(packet.len())
        .filter(|&next| cursor.is_multiple_of(4) && limit.is_some_and(|limit| next <= limit))
        .ok_or(Error::UnsupportedProfile)?;
    let output = packet_range(access, cursor, packet)?;
    // A distant guest VA may alias the object's beginning, cursor or callback.
    let object_range = ByteRange::new(object, u64::from(COMMAND_BUFFER_LEN))?;
    if access.ranges_overlap(object_range, output)? {
        return Err(Error::UnsupportedProfile);
    }
    packet.write(access, cursor)?;
    // Inside the object marshalling checked writable: no wrap.
    access.write(GuestVa(object.0 + CURSOR), &next.to_le_bytes())?;
    Ok(Ok(cursor))
}

/// `(address, dwords)`: NOPs filling `dwords` dwords at `address`, with no
/// command-buffer object; answers `address`.
fn set_nop<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    at: u64,
    packet: Packet,
) -> Result<Result<u64, Errno>, Error> {
    if !at.is_multiple_of(4) {
        return Err(Error::UnsupportedProfile);
    }
    if packet.len() != 0 {
        packet_range(access, at, &packet)?;
        packet.write(access, at)?;
    }
    Ok(Ok(at))
}

/// Checks a nonempty packet's entire destination before either builder can
/// write. Distinct guest bytes must have distinct canonical backing bytes
/// so one command header cannot overwrite another through an alias.
fn packet_range<P: MemoryPort>(
    access: &ServiceAccess<'_, P>,
    at: u64,
    packet: &Packet,
) -> Result<ByteRange, Error> {
    let len = usize::try_from(packet.len()).map_err(|_| Error::UnsupportedProfile)?;
    if checked(access.check(GuestVa(at), len, true))?.is_err() {
        return Err(Error::UnsupportedProfile);
    }
    let range = ByteRange::new(GuestVa(at), packet.len())?;
    if access.range_has_aliases(range)? {
        return Err(Error::UnsupportedProfile);
    }
    Ok(range)
}
