//! VEX.128 XOR and VEX.128/256 unaligned moves needed at startup, plus the
//! VEX.128 quadword add and quadword extracts to r64/m64 (#214).
//! No floating-point arithmetic, host SIMD state, or guest native bytes execute.
use super::{Error, MemoryPort, Participant, Registers, access, ir};
use iced_x86::{Code, Instruction, OpKind, Register};

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Move,
    Xor,
    AlignedMove,
    ShuffleBytes,
    /// VPADDQ: two independent wrapping 64-bit lanes.
    AddQwords,
    /// VMOVQ r64/m64 (lane 0) and VPEXTRQ r64/m64 (lane imm8[0]).
    ExtractQword,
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
        // The admitted code fixes the size, including the m64 extract destination.
        OpKind::Memory if matches!(i.memory_size().size(), 4 | 8 | 16 | 32) => {
            ir::memory_operand(*i, n, i.memory_size().size())
        }
        OpKind::Immediate8 => Ok(ir::Operand::Imm(i.immediate8().into())),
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
        // Intel SDM Vol. 2B (325383-078US), PADDB/PADDW/PADDD/PADDQ, 4-210..4-216:
        // VEX.128.66.0F.WIG D4 /r. VEX.256 and EVEX are distinct codes.
        Code::VEX_Vpaddq_xmm_xmm_xmmm128 => Operation::AddQwords,
        // MOVD/MOVQ, 4-56..4-59: VEX.128.66.0F.W1 7E /r. PEXTRB/PEXTRD/PEXTRQ,
        // 4-288..4-290: VEX.128.66.0F3A.W1 16 /r ib. W0 is VMOVD r/m32 / VPEXTRD;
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
    if matches!(op, Operation::AddQwords) {
        let rhs = read(operands[2], p, r)?;
        // Only the two low lanes; no carry crosses a lane boundary.
        for (lane, right) in bytes.as_chunks_mut::<8>().0[..2]
            .iter_mut()
            .zip(rhs.as_chunks::<8>().0)
        {
            *lane = u64::from_le_bytes(*lane)
                .wrapping_add(u64::from_le_bytes(*right))
                .to_le_bytes();
        }
    }
    if matches!(op, Operation::ExtractQword) {
        // VMOVQ has no immediate; the decoder leaves operand 2 as Imm(0).
        // Only imm8[0] selects the lane; the SDM ignores imm8[7:1].
        let ir::Operand::Imm(select) = operands[2] else {
            return Err(Error::UnsupportedInstruction);
        };
        let lane = bytes.as_chunks::<8>().0[(select & 1) as usize];
        bytes = [0; 32];
        bytes[..8].copy_from_slice(&lane);
    }
    match operands[0] {
        ir::Operand::Vector { index, .. } => {
            r.ymm[index] = bytes;
        }
        // Only ExtractQword has a GPR destination: r64, low eight bytes.
        ir::Operand::Reg(reg) => {
            reg.set(&mut r.gpr, u64::from_le_bytes(bytes.as_chunks::<8>().0[0]))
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
