//! Command-buffer builder services (#142): host implementations of the
//! draw command-buffer library calls that append to a guest command
//! buffer. See docs/GPU_PROVIDERS.md.
//!
//! A command buffer is named by its [`COMMAND_BUFFER_LEN`]-byte record:
//! the address the next dword is written at (`u64` at 0) and the address
//! just past the buffer (`u64` at 8), both little-endian. A builder writes
//! its packet at the cursor through checked service access and then
//! advances the cursor by the packet's length. The library is the host's,
//! so this layout and the packets ([`nw_gpu::builder`]) are the
//! repository's; every builder service shares them, and the commands are
//! later submitted from the buffer's start (`GpuSubmitDraw`).
//!
//! No builder answer is checked by any decoded call site, so a builder
//! never answers an error: a refusal would silently drop a command the
//! submission then lacks. A fault, a full buffer, a misaligned cursor or an
//! argument outside the modelled set stops the session
//! (`UnsupportedProfile`) with guest memory unchanged.
use super::dispatch::{COMMAND_BUFFER_LEN, Service, int};
use super::errno::Errno;
use super::marshal::checked;
use super::{Signature, decode};
use crate::Error;
use crate::coordinator::{MemoryPort, Request, ServiceAccess};
use nw_gpu::builder::{EVENT_DWORDS, FLIP_DWORDS, Flip, event};
use nw_memory::GuestVa;

/// Dwords of the longest packet a builder appends.
const MAX_DWORDS: usize = if FLIP_DWORDS > EVENT_DWORDS {
    FLIP_DWORDS
} else {
    EVENT_DWORDS
};

/// Serves one builder call: `GpuCommandFlip`, `GpuCommandWaitSafe` or
/// `GpuCommandEvent`. O(1): at most one record read and two writes, each
/// O(log M + k) for M mappings.
pub(super) fn serve<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    service: Service,
    signature: &Signature,
    request: &Request,
) -> Result<Result<u64, Errno>, Error> {
    let args = decode(access, signature, request)?.map_err(|_| Error::UnsupportedProfile)?;
    let mut packet = [0; MAX_DWORDS];
    let packet = match service {
        Service::GpuCommandFlip => {
            packet = Flip {
                display: int(&args, 1)? as u32,
                index: int(&args, 2)? as i32,
                mode: int(&args, 3)? as u32,
                argument: int(&args, 4)? as u64,
            }
            .encode();
            &packet[..]
        }
        Service::GpuCommandEvent => {
            if int(&args, 2)? != 0 {
                return Err(Error::UnsupportedProfile);
            }
            let words = event(int(&args, 1)? as u32).ok_or(Error::UnsupportedProfile)?;
            packet[..words.len()].copy_from_slice(&words);
            &packet[..words.len()]
        }
        // Flips are accepted at once and no scan-out reads a buffer after
        // its flip, so every buffer is already safe to render into: nothing
        // is appended.
        Service::GpuCommandWaitSafe => return Ok(Ok(0)),
        _ => return Err(Error::Host),
    };
    let (record, _) = args.buffer(0).ok_or(Error::Host)?;
    append(access, record, packet)
}

/// Writes `packet` at the cursor of the command-buffer record at `record`
/// (checked writable by marshalling) and advances the cursor past it, or
/// stops the session with nothing written.
fn append<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    record: GuestVa,
    packet: &[u32],
) -> Result<Result<u64, Errno>, Error> {
    let mut fields = [[0; 8]; COMMAND_BUFFER_LEN as usize / 8];
    access.read(record, fields.as_flattened_mut())?;
    let [cursor, end] = fields.map(u64::from_le_bytes);
    let len = packet.len() * 4;
    let next = cursor
        .checked_add(len as u64)
        .filter(|&next| cursor.is_multiple_of(4) && next <= end)
        .ok_or(Error::UnsupportedProfile)?;
    // The packet must not overwrite the record that names it.
    // Marshalling checked the record, so its end does not wrap.
    let record_end = record.0.saturating_add(u64::from(COMMAND_BUFFER_LEN));
    if cursor < record_end && record.0 < next {
        return Err(Error::UnsupportedProfile);
    }
    if checked(access.check(GuestVa(cursor), len, true))?.is_err() {
        return Err(Error::UnsupportedProfile);
    }
    let mut bytes = [0; MAX_DWORDS * 4];
    for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(packet) {
        *chunk = word.to_le_bytes();
    }
    // Both ranges were checked writable in this sealed epoch, so a failure
    // from here on is a host failure.
    access.write(GuestVa(cursor), &bytes[..len])?;
    access.write(record, &next.to_le_bytes())?;
    Ok(Ok(0))
}
