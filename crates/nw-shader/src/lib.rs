// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! RDNA decoding, control-flow analysis and translation to verified SSA.
//!
//! Adapted from RPS5E. The low-level compiler modules operate on trusted models;
//! the Neonwake memory integration supplies bounded immutable snapshots. SSA is
//! not SPIR-V, and CPU interpretation does not establish Vulkan or console fidelity.
#![forbid(unsafe_code)]

pub mod cfg;
pub mod compile_jobs;
mod decode;
pub mod disasm;
pub mod hash;
pub mod inline_constants;
pub mod interp;
pub mod ir;
mod ir_types;
pub mod memory;
pub mod mesh;
pub mod module_cache;
pub mod opcode;
pub mod opt;
pub mod program;
pub mod resources;
pub mod spirv;
pub mod ssa;
mod stack;
pub mod testing;
pub mod translate;
pub mod wave;

pub use program::{
    CodeSlice, CodeSource, DecodeError, FUSED_CONTINUATION_ALIGNMENT, FusedLayout,
    MAX_DECLARED_SHADER_SIZE, Termination, decode_blob, decode_fused_program, decode_program,
    decode_program_through, decode_segment,
};

pub use decode::InstructionError;
pub use ir_types::*;
pub use opcode::{FlatOp, FlatSegment, Opcode};

pub const MAX_CODE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Empty,
    TooLarge,
    UnalignedBytes,
    PcOverflow,
    Instruction { pc: u32, cause: InstructionError },
    UnsupportedOpcode { pc: u32, opcode: Opcode },
}

/// Decode one instruction. Unknown raw opcodes are explicitly unsupported.
/// A named instruction is not a promise that Neonwake can execute it.
pub fn decode_instruction(pc: u32, words: &[u32]) -> Result<Instruction, Error> {
    let instruction =
        decode::decode_instruction(pc, words).map_err(|cause| Error::Instruction { pc, cause })?;
    if instruction.opcode.is_raw() {
        return Err(Error::UnsupportedOpcode {
            pc,
            opcode: instruction.opcode,
        });
    }
    if pc.checked_add(instruction.size_bytes()).is_none() {
        return Err(Error::PcOverflow);
    }
    Ok(instruction)
}

/// A bounded linear walk, stopping permanently after the first error.
pub struct Instructions<'a> {
    words: &'a [u32],
    offset: usize,
}

impl<'a> Instructions<'a> {
    pub fn new(words: &'a [u32]) -> Result<Self, Error> {
        if words.is_empty() {
            return Err(Error::Empty);
        }
        if words.len() > MAX_CODE_BYTES / 4 {
            return Err(Error::TooLarge);
        }
        Ok(Self { words, offset: 0 })
    }
}

impl Iterator for Instructions<'_> {
    type Item = Result<Instruction, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.offset == self.words.len() {
            return None;
        }
        let result = decode_instruction((self.offset * 4) as u32, &self.words[self.offset..]);
        match &result {
            Ok(instruction) => self.offset += instruction.words.len(),
            Err(_) => self.offset = self.words.len(),
        }
        Some(result)
    }
}

impl std::iter::FusedIterator for Instructions<'_> {}

/// Convert an unaligned byte slice to an owned little-endian code snapshot.
pub fn code_words(bytes: &[u8]) -> Result<Vec<u32>, Error> {
    if bytes.is_empty() {
        return Err(Error::Empty);
    }
    if bytes.len() > MAX_CODE_BYTES {
        return Err(Error::TooLarge);
    }
    if !bytes.len().is_multiple_of(4) {
        return Err(Error::UnalignedBytes);
    }
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .collect())
}
