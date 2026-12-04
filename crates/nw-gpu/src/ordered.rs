//! Per-operation register authority for one decoded submission.
//!
//! [`crate::decode::decode`] keeps every register write in order, but a draw
//! or dispatch runs with the registers as they were *when the command
//! processor reached it*, not with the submission's final values. [`Ordered`]
//! indexes the writes once so that any command can ask for the value a
//! register held at that command: later writes never leak backwards, and a
//! register the submission did not write before the command is unwritten
//! (`None`), never a guessed default.
//!
//! [`Ordered::compute_launch`] gathers the launch data of one dispatch from
//! that view: its program, user data, workgroup-ID and thread-ID inputs, LDS
//! size and float mode. Fields that would change the launch in ways nothing
//! models yet (scratch, trap handlers, exceptions, the thread-group size
//! SGPR) are refused rather than ignored.
//!
//! This is an index over a [`Decoded`] value, not execution: the caller still
//! owns ordering, memory ownership and completion (see `GPU_SCHEDULING.md`).

use crate::decode::{Decoded, Groups, Op, RegSpace};
use nw_memory::GuestVa;

/// SH register offsets [`Ordered::compute_launch`] reads, beyond the ones in
/// [`crate::decode::reg`]. Offsets follow Mesa's public gfx10.3 register
/// database (`src/amd/registers/gfx103.json`).
pub mod reg {
    /// FLOAT_MODE (19:12), PRIV (20), DX10_CLAMP (21), DEBUG_MODE (22),
    /// IEEE_MODE (23), CDBG_USER (25), FP16_OVFL (26), reserved (28:27).
    pub const COMPUTE_PGM_RSRC1: u32 = 0x212;
    /// SCRATCH_EN (0), USER_SGPR (5:1), TRAP_PRESENT (6), TGID_X/Y/Z_EN
    /// (7, 8, 9), TG_SIZE_EN (10), TIDIG_COMP_CNT (12:11), EXCP_EN_MSB
    /// (14:13), LDS_SIZE (23:15), EXCP_EN (30:24).
    pub const COMPUTE_PGM_RSRC2: u32 = 0x213;
    pub const COMPUTE_USER_DATA_0: u32 = 0x240;
}

/// User-data SGPRs a compute program can receive (`USER_SGPR` is 5 bits, and
/// there are 16 `COMPUTE_USER_DATA_*` registers).
pub const MAX_COMPUTE_USER_DATA: usize = 16;

/// Compute LDS is allocated in blocks of 128 dwords on gfx7 and later
/// (Mesa's `ac_shader_util` and RadeonSI use the same granularity).
pub const LDS_BLOCK_BYTES: u32 = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchError {
    /// The command is not a dispatch.
    NotADispatch,
    /// The command is not a draw ([`crate::graphics`]).
    NotADraw,
    /// A register the launch needs was not written before the dispatch.
    MissingState { what: &'static str },
    /// A launch field whose effect is not modelled is set.
    Unsupported { field: &'static str },
}

/// One dispatch's launch, as the registers stood when it was reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComputeLaunch {
    /// Index of the dispatch in [`Decoded::commands`].
    pub command: usize,
    pub shader: GuestVa,
    pub groups: Groups,
    pub threads: [u32; 3],
    pub wave32: bool,
    /// See [`Op::Dispatch`]: `None` when never written.
    pub shared_vgprs: Option<u8>,
    /// `COMPUTE_PGM_RSRC1`: the program's float mode.
    pub rsrc1: u32,
    /// `USER_SGPR`: how many words of `user_data` the program receives in
    /// s0 onwards. Every one was written before the dispatch.
    pub user_sgprs: u8,
    pub user_data: [u32; MAX_COMPUTE_USER_DATA],
    /// `TGID_*_EN`: the workgroup ID SGPRs that follow the user data, in
    /// X, Y, Z order, skipping disabled axes.
    pub workgroup_ids: [bool; 3],
    /// `TIDIG_COMP_CNT + 1`: thread-ID VGPRs v0 (X), v1 (Y), v2 (Z) present.
    pub thread_id_components: u8,
    /// `LDS_SIZE` in bytes.
    pub lds_bytes: u32,
}

impl ComputeLaunch {
    pub fn user_data(&self) -> &[u32] {
        &self.user_data[..usize::from(self.user_sgprs)]
    }
}

/// Register history of one decoded submission, indexed by register.
///
/// Built in O(V log V) time and O(V) memory for V register values written;
/// each lookup is O(log V). Nothing is allocated per draw or dispatch.
#[derive(Debug)]
pub struct Ordered<'a> {
    decoded: &'a Decoded,
    /// Each written register's key, ascending.
    keys: Vec<u32>,
    /// `history[starts[i]..starts[i + 1]]` holds register `keys[i]`'s
    /// writes as (command index, value), in command order.
    starts: Vec<u32>,
    history: Vec<(u32, u32)>,
    /// Command indices of each `ClearState`, ascending.
    clears: Vec<u32>,
}

const fn key(space: RegSpace, offset: u32) -> u32 {
    (space as u32) << 16 | offset
}

impl<'a> Ordered<'a> {
    /// Indexes `decoded`'s register writes. Fails only if `decoded` has more
    /// than `u32::MAX` commands or values, which the decoder's dword budget
    /// makes impossible.
    pub fn new(decoded: &'a Decoded) -> Option<Self> {
        let mut writes: Vec<(u32, u32, u32)> = Vec::new();
        let mut clears = Vec::new();
        for (index, command) in decoded.commands.iter().enumerate() {
            let index = u32::try_from(index).ok()?;
            match &command.op {
                Op::SetRegisters {
                    space,
                    offset,
                    values,
                } => {
                    let words = decoded.data.get(values.clone())?;
                    for (i, &value) in words.iter().enumerate() {
                        let offset = offset.checked_add(u32::try_from(i).ok()?)?;
                        writes.push((key(*space, offset), index, value));
                    }
                }
                Op::ClearState => clears.push(index),
                _ => {}
            }
        }
        // Stable: each register's writes stay in command order.
        writes.sort_by_key(|&(key, _, _)| key);
        let mut keys = Vec::new();
        let mut starts = Vec::new();
        let mut history = Vec::with_capacity(writes.len());
        for (i, &(key, command, value)) in writes.iter().enumerate() {
            if i == 0 || writes[i - 1].0 != key {
                keys.push(key);
                starts.push(u32::try_from(i).ok()?);
            }
            history.push((command, value));
        }
        starts.push(u32::try_from(history.len()).ok()?);
        Some(Self {
            decoded,
            keys,
            starts,
            history,
            clears,
        })
    }

    pub fn decoded(&self) -> &'a Decoded {
        self.decoded
    }

    /// The value register `offset` of `space` held when command `command` was
    /// reached: the last write by an earlier command, or `None` if there was
    /// none. A context register is unwritten again after a `ClearState`,
    /// whose defaults are not guessed. O(log V).
    pub fn register(&self, command: usize, space: RegSpace, offset: u32) -> Option<u32> {
        let command = u32::try_from(command).unwrap_or(u32::MAX);
        let i = self.keys.binary_search(&key(space, offset)).ok()?;
        let writes = &self.history[self.starts[i] as usize..self.starts[i + 1] as usize];
        let before = writes.partition_point(|&(at, _)| at < command);
        let &(written, value) = writes.get(before.checked_sub(1)?)?;
        if space == RegSpace::Context {
            let cleared = self.clears.partition_point(|&at| at < command);
            if cleared > 0 && self.clears[cleared - 1] > written {
                return None;
            }
        }
        Some(value)
    }

    /// The launch of the dispatch at `command`, from the registers as they
    /// stood there. O(log V).
    pub fn compute_launch(&self, command: usize) -> Result<ComputeLaunch, LaunchError> {
        let Some(Op::Dispatch {
            groups,
            shader,
            threads,
            wave32,
            shared_vgprs,
        }) = self.decoded.commands.get(command).map(|c| &c.op)
        else {
            return Err(LaunchError::NotADispatch);
        };
        let sh = |offset, what| {
            self.register(command, RegSpace::Sh, offset)
                .ok_or(LaunchError::MissingState { what })
        };
        let rsrc1 = sh(reg::COMPUTE_PGM_RSRC1, "COMPUTE_PGM_RSRC1")?;
        let rsrc2 = sh(reg::COMPUTE_PGM_RSRC2, "COMPUTE_PGM_RSRC2")?;
        let unsupported = |field| Err(LaunchError::Unsupported { field });
        // Privileged, debug and user-debug modes change what the program may
        // do and when it halts; the reserved bits have no defined meaning.
        if rsrc1 >> 20 & 1 != 0 {
            return unsupported("PRIV");
        }
        if rsrc1 >> 22 & 1 != 0 {
            return unsupported("DEBUG_MODE");
        }
        if rsrc1 >> 25 & 1 != 0 {
            return unsupported("CDBG_USER");
        }
        if rsrc1 >> 27 & 3 != 0 {
            return unsupported("COMPUTE_PGM_RSRC1 bits 28:27");
        }
        if rsrc2 & 1 != 0 {
            return unsupported("SCRATCH_EN");
        }
        if rsrc2 >> 6 & 1 != 0 {
            return unsupported("TRAP_PRESENT");
        }
        if rsrc2 >> 10 & 1 != 0 {
            return unsupported("TG_SIZE_EN");
        }
        if rsrc2 >> 13 & 3 != 0 || rsrc2 >> 24 & 0x7F != 0 {
            return unsupported("EXCP_EN");
        }
        if rsrc2 >> 31 != 0 {
            return unsupported("COMPUTE_PGM_RSRC2 bit 31");
        }
        let tidig = rsrc2 >> 11 & 3;
        if tidig == 3 {
            return unsupported("TIDIG_COMP_CNT");
        }
        let user_sgprs = (rsrc2 >> 1 & 0x1F) as u8;
        if usize::from(user_sgprs) > MAX_COMPUTE_USER_DATA {
            return unsupported("USER_SGPR");
        }
        let mut user_data = [0; MAX_COMPUTE_USER_DATA];
        for (i, word) in user_data
            .iter_mut()
            .enumerate()
            .take(usize::from(user_sgprs))
        {
            *word = sh(reg::COMPUTE_USER_DATA_0 + i as u32, "COMPUTE_USER_DATA")?;
        }
        Ok(ComputeLaunch {
            command,
            shader: *shader,
            groups: *groups,
            threads: *threads,
            wave32: *wave32,
            shared_vgprs: *shared_vgprs,
            rsrc1,
            user_sgprs,
            user_data,
            workgroup_ids: [
                rsrc2 >> 7 & 1 != 0,
                rsrc2 >> 8 & 1 != 0,
                rsrc2 >> 9 & 1 != 0,
            ],
            thread_id_components: tidig as u8 + 1,
            lds_bytes: (rsrc2 >> 15 & 0x1FF) * LDS_BLOCK_BYTES,
        })
    }
}

#[cfg(test)]
mod tests;
