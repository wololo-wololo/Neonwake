//! Interpreter for the project's own synthetic encoding.
//!
//! The encoding exists only to test the harness. It is not PM4 or a guest ISA,
//! and passing it says nothing about either. See `docs/REPLAY_FIXTURES.md`.

use crate::fixture::{Payload, PayloadKind};
use crate::memory::{Memory, Span};
use crate::{Diagnostic, Reason};

const MAGIC: u32 = 0x4e57;
const MAX_RANGE_BYTES: u64 = 16 << 20;
/// Byte-operations allowed per replay, so that hostile fixtures terminate.
pub const WORK_BUDGET: u64 = 256 << 20;

#[derive(Clone, Copy)]
pub(crate) enum ShaderOp {
    Add(u32),
    Xor(u32),
    Mul(u32),
}

impl ShaderOp {
    fn apply(self, value: u32) -> u32 {
        match self {
            Self::Add(operand) => value.wrapping_add(operand),
            Self::Xor(operand) => value ^ operand,
            Self::Mul(operand) => value.wrapping_mul(operand),
        }
    }
}

/// Decodes little-endian words, rejecting input that is not a whole number of
/// `unit`-word items.
pub(crate) fn words(bytes: &[u8], unit: usize, malformed: Reason) -> Result<Vec<u32>, Reason> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4 * unit) {
        return Err(malformed);
    }
    let (words, _) = bytes.as_chunks();
    Ok(words.iter().copied().map(u32::from_le_bytes).collect())
}

pub(crate) fn decode_shader(bytes: &[u8]) -> Result<Vec<ShaderOp>, Diagnostic> {
    words(bytes, 2, Reason::MalformedShader)?
        .as_chunks()
        .0
        .iter()
        .map(|&[op, operand]| match op {
            1 => Ok(ShaderOp::Add(operand)),
            2 => Ok(ShaderOp::Xor(operand)),
            3 => Ok(ShaderOp::Mul(operand)),
            _ => Err(Diagnostic::with_value(
                Reason::UnsupportedShaderOp,
                op.into(),
            )),
        })
        .collect()
}

/// Charges `count` words of work before anything is allocated for them, and
/// returns their size in bytes.
pub(crate) fn charge(budget: &mut u64, count: u32, operations: usize) -> Result<usize, Reason> {
    let len = u64::from(count) * 4;
    if len == 0 {
        return Err(Reason::MalformedPacket);
    }
    let cost = len.saturating_mul(operations as u64);
    if len > MAX_RANGE_BYTES || cost > *budget {
        return Err(Reason::LimitExceeded);
    }
    *budget -= cost;
    Ok(len as usize)
}

fn resolve(
    memory: &Memory,
    low: u32,
    high: u32,
    len: usize,
    write: bool,
) -> Result<Vec<Span>, Diagnostic> {
    memory.resolve(u64::from(high) << 32 | u64::from(low), len, write)
}

fn execute_packet(
    packet: &[u32],
    payloads: &[Payload],
    memory: &mut Memory,
    budget: &mut u64,
) -> Result<(), Diagnostic> {
    let (target, output) = match (packet[0] & 0xff, &packet[1..]) {
        (1, &[low, high, count, value]) => {
            let len = charge(budget, count, 1)?;
            let target = resolve(memory, low, high, len, true)?;
            (target, value.to_le_bytes().repeat(count as usize))
        }
        (2, &[src_low, src_high, dst_low, dst_high, count]) => {
            let len = charge(budget, count, 1)?;
            let source = resolve(memory, src_low, src_high, len, false)?;
            let target = resolve(memory, dst_low, dst_high, len, true)?;
            (target, memory.read(&source))
        }
        (3, &[shader, src_low, src_high, dst_low, dst_high, count]) => {
            let shader = payloads
                .get(shader as usize)
                .filter(|payload| payload.kind == PayloadKind::SyntheticShader)
                .ok_or(Reason::UnknownReference)?;
            // Charging by encoded size first also bounds repeated decoding.
            let len = charge(budget, count, shader.bytes.len().div_ceil(8))?;
            let shader = decode_shader(&shader.bytes)?;
            let source = resolve(memory, src_low, src_high, len, false)?;
            let target = resolve(memory, dst_low, dst_high, len, true)?;
            let mut output = memory.read(&source);
            for element in output.as_chunks_mut().0 {
                let input = u32::from_le_bytes(*element);
                let result = shader.iter().fold(input, |value, op| op.apply(value));
                *element = result.to_le_bytes();
            }
            (target, output)
        }
        (1..=3, _) => return Err(Reason::MalformedPacket.into()),
        (op, _) => {
            return Err(Diagnostic::with_value(Reason::UnsupportedPacket, op.into()));
        }
    };
    Ok(memory.publish(&target, &output)?)
}

/// Executes packets in order and counts each completed one in `executed`, even
/// when a later packet fails. `skip_first` is fault injection.
pub fn execute(
    commands: &[u8],
    payloads: &[Payload],
    memory: &mut Memory,
    budget: &mut u64,
    skip_first: bool,
    executed: &mut u32,
) -> Result<(), Diagnostic> {
    let words = words(commands, 1, Reason::MalformedPacket)?;
    let mut rest = words.as_slice();
    let mut index = 0;
    while let Some(&header) = rest.first() {
        let at = |diagnostic| Diagnostic {
            command: Some(index),
            ..diagnostic
        };
        let len = (header >> 8 & 0xff) as usize;
        if header >> 16 != MAGIC || len == 0 || len > rest.len() {
            return Err(at(Reason::MalformedPacket.into()));
        }
        let (packet, tail) = rest.split_at(len);
        if !(skip_first && index == 0) {
            execute_packet(packet, payloads, memory, budget).map_err(at)?;
            *executed += 1;
        }
        rest = tail;
        index += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX_WORDS: u32 = (MAX_RANGE_BYTES / 4) as u32;

    #[test]
    fn packet_size_limit_is_exact_and_independent_of_budget() {
        let mut budget = u64::MAX;
        assert!(charge(&mut budget, MAX_WORDS, 1).is_ok());
        let result = charge(&mut budget, MAX_WORDS + 1, 1);
        assert_eq!(result, Err(Reason::LimitExceeded));
    }

    #[test]
    fn budget_is_exact_and_shared_between_packets() {
        let mut budget = 16;
        assert_eq!(charge(&mut budget, 1, 3), Ok(4));
        assert_eq!(charge(&mut budget, 1, 2), Err(Reason::LimitExceeded));
        assert_eq!(charge(&mut budget, 1, 1), Ok(4));
        assert_eq!(budget, 0);
    }
}
