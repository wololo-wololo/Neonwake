//! Only the VEX.128 bitwise XOR and unaligned move forms needed at startup.
//! No floating-point arithmetic, host SIMD state, or guest native bytes execute.
use super::{Error, MemoryPort, Participant, Registers, access, ir};
use iced_x86::{Code, Instruction, OpKind, Register};

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Move,
    Xor,
}

fn xmm(register: Register) -> Result<usize, Error> {
    if (Register::XMM0..=Register::XMM15).contains(&register) {
        Ok(register as usize - Register::XMM0 as usize)
    } else {
        Err(Error::UnsupportedInstruction)
    }
}

pub(super) fn operand(i: &Instruction, n: u32) -> Result<ir::Operand, Error> {
    match i.op_kind(n) {
        OpKind::Register => Ok(ir::Operand::Vector(xmm(i.op_register(n))?)),
        OpKind::Memory if i.memory_size().size() == 16 => ir::memory_operand(*i, n, 16),
        _ => Err(Error::UnsupportedInstruction),
    }
}

pub(super) fn decode(i: &Instruction) -> Result<Option<Operation>, Error> {
    let op = match i.code() {
        Code::VEX_Vmovups_xmm_xmmm128 | Code::VEX_Vmovups_xmmm128_xmm => Operation::Move,
        Code::VEX_Vxorps_xmm_xmm_xmmm128 => Operation::Xor,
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
) -> Result<[u8; 16], Error> {
    let mut bytes = [0; 16];
    match operand {
        ir::Operand::Vector(index) => bytes.copy_from_slice(&registers.ymm[index][..16]),
        ir::Operand::Memory { .. } => {
            p.read(
                access(
                    registers.tcb,
                    operand.address(&registers.gpr, registers.fs, registers.gs)?,
                    16,
                    false,
                )?,
                &mut bytes,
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
    let mut bytes = read(operands[1], p, r)?;
    if matches!(op, Operation::Xor) {
        let rhs = read(operands[2], p, r)?;
        for (byte, right) in bytes.iter_mut().zip(rhs) {
            *byte ^= right;
        }
    }
    match operands[0] {
        ir::Operand::Vector(index) => {
            r.ymm[index][..16].copy_from_slice(&bytes);
            r.ymm[index][16..].fill(0);
        }
        address @ ir::Operand::Memory { .. } => {
            p.write(
                access(r.tcb, address.address(&r.gpr, r.fs, r.gs)?, 16, true)?,
                &bytes,
            )?;
        }
        _ => return Err(Error::UnsupportedInstruction),
    }
    Ok(())
}
