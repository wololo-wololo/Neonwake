//! VEX.128 XOR and VEX.128/256 unaligned moves needed at startup.
//! No floating-point arithmetic, host SIMD state, or guest native bytes execute.
use super::{Error, MemoryPort, Participant, Registers, access, ir};
use iced_x86::{Code, Instruction, OpKind, Register};

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Move,
    Xor,
    AlignedMove,
    ShuffleBytes,
}

fn register(register: Register) -> Result<ir::Operand, Error> {
    let (base, width) = if (Register::XMM0..=Register::XMM15).contains(&register) {
        (Register::XMM0, 16)
    } else if (Register::YMM0..=Register::YMM15).contains(&register) {
        (Register::YMM0, 32)
    } else {
        return Err(Error::UnsupportedInstruction);
    };
    Ok(ir::Operand::Vector {
        index: register as usize - base as usize,
        width,
    })
}

pub(super) fn operand(i: &Instruction, n: u32) -> Result<ir::Operand, Error> {
    match i.op_kind(n) {
        OpKind::Register => {
            let reg = i.op_register(n);
            if reg.is_gpr() {
                Ok(ir::Operand::Reg(ir::Reg::from(reg)?))
            } else {
                register(reg)
            }
        }
        OpKind::Memory if matches!(i.memory_size().size(), 4 | 16 | 32) => {
            ir::memory_operand(*i, n, i.memory_size().size())
        }
        _ => Err(Error::UnsupportedInstruction),
    }
}

pub(super) fn decode(i: &Instruction) -> Result<Option<Operation>, Error> {
    let op = match i.code() {
        Code::VEX_Vmovd_xmm_rm32
        | Code::VEX_Vmovups_xmm_xmmm128
        | Code::VEX_Vmovups_xmmm128_xmm
        | Code::VEX_Vmovups_ymm_ymmm256
        | Code::VEX_Vmovups_ymmm256_ymm
        | Code::VEX_Vmovdqu_xmm_xmmm128
        | Code::VEX_Vmovdqu_xmmm128_xmm
        | Code::VEX_Vmovdqu_ymm_ymmm256
        | Code::VEX_Vmovdqu_ymmm256_ymm => Operation::Move,
        Code::VEX_Vxorps_xmm_xmm_xmmm128 | Code::VEX_Vpxor_xmm_xmm_xmmm128 => Operation::Xor,
        Code::VEX_Vmovdqa_xmm_xmmm128 | Code::VEX_Vmovdqa_xmmm128_xmm => Operation::AlignedMove,
        Code::VEX_Vpshufb_xmm_xmm_xmmm128 => Operation::ShuffleBytes,
        _ => return Ok(None),
    };
    if i.has_lock_prefix() {
        return Err(Error::UnsupportedInstruction);
    }
    Ok(Some(op))
}

fn read<P: MemoryPort>(
    operand: ir::Operand,
    p: &mut Participant<P>,
    registers: &Registers,
) -> Result<[u8; 32], Error> {
    let mut bytes = [0; 32];
    let width = operand.width();
    match operand {
        ir::Operand::Reg(reg) => {
            bytes[..width].copy_from_slice(&reg.get(&registers.gpr).to_le_bytes()[..width])
        }
        ir::Operand::Vector { index, .. } => {
            bytes[..width].copy_from_slice(&registers.ymm[index][..width])
        }
        ir::Operand::Memory { .. } => {
            p.read(
                access(
                    registers.tcb,
                    operand.address(&registers.gpr, registers.fs, registers.gs)?,
                    width,
                    false,
                )?,
                &mut bytes[..width],
            )?;
        }
        _ => return Err(Error::UnsupportedInstruction),
    }
    Ok(bytes)
}

pub(super) fn execute<P: MemoryPort>(
    op: Operation,
    operands: [ir::Operand; 3],
    p: &mut Participant<P>,
    r: &mut Registers,
) -> Result<(), Error> {
    // Read every source before committing anything, including aliased operands.
    let width = operands[0].width();
    if matches!(op, Operation::AlignedMove) {
        for operand in &operands[..2] {
            if matches!(operand, ir::Operand::Memory { .. })
                && operand.address(&r.gpr, r.fs, r.gs)? % width as u64 != 0
            {
                return Err(Error::Range);
            }
        }
    }
    let mut bytes = read(operands[1], p, r)?;
    if matches!(op, Operation::Xor) {
        let rhs = read(operands[2], p, r)?;
        for (byte, right) in bytes.iter_mut().zip(rhs) {
            *byte ^= right;
        }
    }
    if matches!(op, Operation::ShuffleBytes) {
        let control = read(operands[2], p, r)?;
        let source = bytes;
        for index in 0..width {
            bytes[index] = if control[index] & 0x80 != 0 {
                0
            } else {
                source[(control[index] & 15) as usize]
            };
        }
    }
    match operands[0] {
        ir::Operand::Vector { index, .. } => {
            r.ymm[index] = bytes;
        }
        address @ ir::Operand::Memory { .. } => {
            p.write(
                access(r.tcb, address.address(&r.gpr, r.fs, r.gs)?, width, true)?,
                &bytes[..width],
            )?;
        }
        _ => return Err(Error::UnsupportedInstruction),
    }
    Ok(())
}
