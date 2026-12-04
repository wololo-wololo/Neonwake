//! Only the VEX.128 bitwise XOR and unaligned move forms needed at startup,
//! plus the VEX.128 quadword add and quadword extracts to r64/m64 (#214).
//! No floating-point arithmetic, host SIMD state, or guest native bytes execute.
use super::{Error, MemoryPort, Participant, Registers, access, ir};
use iced_x86::{Code, Instruction, OpKind, Register};

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Move,
    Xor,
    /// VPADDQ: two independent wrapping 64-bit lanes.
    AddQwords,
    /// VMOVQ r64/m64 (lane 0) and VPEXTRQ r64/m64 (lane imm8[0]).
    ExtractQword,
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
        OpKind::Register if i.op_register(n).is_gpr() => {
            Ok(ir::Operand::Reg(ir::Reg::from(i.op_register(n))?))
        }
        OpKind::Register => Ok(ir::Operand::Vector(xmm(i.op_register(n))?)),
        // The admitted code fixes the size: m128 sources or an m64 destination.
        OpKind::Memory if matches!(i.memory_size().size(), 8 | 16) => {
            ir::memory_operand(*i, n, i.memory_size().size())
        }
        OpKind::Immediate8 => Ok(ir::Operand::Imm(i.immediate8().into())),
        _ => Err(Error::UnsupportedInstruction),
    }
}

pub(super) fn decode(i: &Instruction) -> Result<Option<Operation>, Error> {
    let op = match i.code() {
        Code::VEX_Vmovups_xmm_xmmm128 | Code::VEX_Vmovups_xmmm128_xmm => Operation::Move,
        Code::VEX_Vxorps_xmm_xmm_xmmm128 => Operation::Xor,
        // Intel SDM Vol. 2B (325383-078US), PADDB/PADDW/PADDD/PADDQ, 4-210..4-216:
        // VEX.128.66.0F.WIG D4 /r. VEX.256 and EVEX are distinct codes.
        Code::VEX_Vpaddq_xmm_xmm_xmmm128 => Operation::AddQwords,
        // MOVD/MOVQ, 4-56..4-59: VEX.128.66.0F.W1 7E /r. PEXTRB/PEXTRD/PEXTRQ,
        // 4-288..4-290: VEX.128.66.0F3A.W1 16 /r ib. W0 is VMOVD/VPEXTRD;
        // iced rejects VEX.L=1 and vvvv != 1111b, which are #UD here.
        Code::VEX_Vmovq_rm64_xmm | Code::VEX_Vpextrq_rm64_xmm_imm8 => Operation::ExtractQword,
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
    let width = operand.width();
    match operand {
        ir::Operand::Vector(index) => bytes.copy_from_slice(&registers.ymm[index][..16]),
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
    let mut bytes = read(operands[1], p, r)?;
    if matches!(op, Operation::Xor) {
        let rhs = read(operands[2], p, r)?;
        for (byte, right) in bytes.iter_mut().zip(rhs) {
            *byte ^= right;
        }
    }
    if matches!(op, Operation::AddQwords) {
        let (lhs, rhs) = (
            u128::from_le_bytes(bytes),
            u128::from_le_bytes(read(operands[2], p, r)?),
        );
        // Truncating casts select lanes; no carry crosses bit 64.
        let low = (lhs as u64).wrapping_add(rhs as u64);
        let high = ((lhs >> 64) as u64).wrapping_add((rhs >> 64) as u64);
        bytes = ((u128::from(high) << 64) | u128::from(low)).to_le_bytes();
    }
    if matches!(op, Operation::ExtractQword) {
        // VMOVQ has no immediate; the decoder leaves operand 2 as Imm(0).
        // Only imm8[0] selects the lane; the SDM ignores imm8[7:1].
        let ir::Operand::Imm(select) = operands[2] else {
            return Err(Error::UnsupportedInstruction);
        };
        let lane = (u128::from_le_bytes(bytes) >> (64 * (select & 1))) as u64;
        bytes = u128::from(lane).to_le_bytes();
    }
    match operands[0] {
        ir::Operand::Vector(index) => {
            r.ymm[index][..16].copy_from_slice(&bytes);
            r.ymm[index][16..].fill(0);
        }
        // Only ExtractQword has a GPR destination: r64, low eight bytes.
        ir::Operand::Reg(reg) => reg.set(&mut r.gpr, u128::from_le_bytes(bytes) as u64),
        address @ ir::Operand::Memory { width, .. } => {
            p.write(
                access(r.tcb, address.address(&r.gpr, r.fs, r.gs)?, width, true)?,
                &bytes[..width],
            )?;
        }
        _ => return Err(Error::UnsupportedInstruction),
    }
    Ok(())
}
