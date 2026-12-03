//! Only the VEX.128 bitwise XOR and unaligned move forms needed at startup.
//! No floating-point arithmetic, host SIMD state, or guest native bytes execute.
use super::{Error, MemoryPort, Participant, Registers, guest_range, ir};
use iced_x86::{Code, Instruction, OpKind, Register};

#[derive(Clone, Copy)]
pub(super) enum Operand {
    Register(usize),
    Memory(ir::Operand),
}

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Move {
        destination: Operand,
        source: Operand,
    },
    Xor {
        destination: usize,
        lhs: usize,
        rhs: Operand,
    },
}

fn xmm(register: Register) -> Result<usize, Error> {
    if (Register::XMM0..=Register::XMM15).contains(&register) {
        Ok(register as usize - Register::XMM0 as usize)
    } else {
        Err(Error::UnsupportedInstruction)
    }
}

fn operand(i: &Instruction, n: u32) -> Result<Operand, Error> {
    match i.op_kind(n) {
        OpKind::Register => Ok(Operand::Register(xmm(i.op_register(n))?)),
        OpKind::Memory if i.memory_size().size() == 16 => {
            Ok(Operand::Memory(ir::memory_operand(*i, n, 16)?))
        }
        _ => Err(Error::UnsupportedInstruction),
    }
}

pub(super) fn decode(i: &Instruction) -> Result<Option<Operation>, Error> {
    let op = match i.code() {
        Code::VEX_Vmovups_xmm_xmmm128 | Code::VEX_Vmovups_xmmm128_xmm => Operation::Move {
            destination: operand(i, 0)?,
            source: operand(i, 1)?,
        },
        Code::VEX_Vxorps_xmm_xmm_xmmm128 => Operation::Xor {
            destination: xmm(i.op0_register())?,
            lhs: xmm(i.op1_register())?,
            rhs: operand(i, 2)?,
        },
        _ => return Ok(None),
    };
    if i.has_lock_prefix() {
        return Err(Error::UnsupportedInstruction);
    }
    Ok(Some(op))
}

fn read<P: MemoryPort>(
    operand: Operand,
    p: &mut Participant<P>,
    registers: &Registers,
) -> Result<[u8; 16], Error> {
    let mut bytes = [0; 16];
    match operand {
        Operand::Register(index) => bytes.copy_from_slice(&registers.ymm[index][..16]),
        Operand::Memory(address) => {
            p.read(guest_range(address.address(registers)?, 16)?, &mut bytes)?;
        }
    }
    Ok(bytes)
}

pub(super) fn execute<P: MemoryPort>(
    op: Operation,
    p: &mut Participant<P>,
    before: &Registers,
    after: &mut Registers,
) -> Result<(), Error> {
    let (destination, bytes) = match op {
        Operation::Move {
            destination,
            source,
        } => (destination, read(source, p, before)?),
        Operation::Xor {
            destination,
            lhs,
            rhs,
        } => {
            let mut bytes = read(rhs, p, before)?;
            for (byte, left) in bytes.iter_mut().zip(&before.ymm[lhs]) {
                *byte ^= left;
            }
            (Operand::Register(destination), bytes)
        }
    };
    match destination {
        Operand::Register(index) => {
            after.ymm[index][..16].copy_from_slice(&bytes);
            after.ymm[index][16..].fill(0);
        }
        Operand::Memory(address) => {
            p.write(guest_range(address.address(before)?, 16)?, &bytes)?;
        }
    }
    Ok(())
}
