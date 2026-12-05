//! VEX.128 XOR and VEX.128/256 unaligned moves needed at startup, plus the
//! VEX.128 quadword add and quadword extracts to r64/m64 (#214).
//! No floating-point arithmetic, host SIMD state, or guest native bytes execute.
use super::{Error, MemoryPort, Participant, Registers, access, ir};
use iced_x86::{Code, Instruction, OpKind, Register};

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Move,
    /// VMOVSD register forms: low quadword from src2, high quadword from src1.
    MergeLowQword,
    CompareBytes,
    TestBits,
    StringIndex,
    Xor,
    AlignedMove,
    ShuffleBytes,
    /// VPADDQ: two independent wrapping 64-bit lanes.
    AddQwords,
    AddDwords,
    ShuffleDwords,
    /// VMOVD/Q low-lane transfers and VPEXTRQ r64/m64 (lane imm8[0]).
    ExtractLane,
    /// Repeat the low quadword into two or four destination lanes.
    BroadcastQword,
    /// Repeat a 128-bit memory source into both YMM halves.
    Broadcast128,
    /// Repeat the low byte into every destination byte.
    BroadcastByte,
    /// Four quadword selectors in imm8, over the old 256-bit source.
    PermuteQwords,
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
        OpKind::Memory if matches!(i.memory_size().size(), 1 | 4 | 8 | 16 | 32) => {
            ir::memory_operand(*i, n, i.memory_size().size())
        }
        OpKind::Immediate8 => Ok(ir::Operand::Imm(i.immediate8().into())),
        _ => Err(Error::UnsupportedInstruction),
    }
}

pub(super) fn decode(i: &Instruction) -> Result<Option<Operation>, Error> {
    let op = match i.code() {
        Code::VEX_Vmovd_xmm_rm32
        | Code::VEX_Vmovq_xmm_rm64
        | Code::VEX_Vmovups_xmm_xmmm128
        | Code::VEX_Vmovups_xmmm128_xmm
        | Code::VEX_Vmovups_ymm_ymmm256
        | Code::VEX_Vmovups_ymmm256_ymm
        | Code::VEX_Vmovdqu_xmm_xmmm128
        | Code::VEX_Vmovdqu_xmmm128_xmm
        | Code::VEX_Vmovdqu_ymm_ymmm256
        | Code::VEX_Vmovdqu_ymmm256_ymm
        | Code::VEX_Vmovsd_xmm_m64
        | Code::VEX_Vmovsd_m64_xmm => Operation::Move,
        Code::VEX_Vmovsd_xmm_xmm_xmm | Code::VEX_Vmovsd_xmm_xmm_xmm_0F11 => {
            Operation::MergeLowQword
        }
        Code::VEX_Vxorps_xmm_xmm_xmmm128 | Code::VEX_Vpxor_xmm_xmm_xmmm128 => Operation::Xor,
        Code::VEX_Vmovdqa_xmm_xmmm128
        | Code::VEX_Vmovdqa_xmmm128_xmm
        | Code::VEX_Vmovntdq_m128_xmm
        | Code::VEX_Vmovntdq_m256_ymm => Operation::AlignedMove,
        Code::VEX_Vpshufb_xmm_xmm_xmmm128 => Operation::ShuffleBytes,
        // Intel SDM Vol. 2B (325383-078US), PADDB/PADDW/PADDD/PADDQ, 4-210..4-216:
        // VEX.128.66.0F.WIG D4 /r. VEX.256 and EVEX are distinct codes.
        Code::VEX_Vpaddq_xmm_xmm_xmmm128 => Operation::AddQwords,
        // MOVD/MOVQ, 4-56..4-59: VEX.128.66.0F.W1 7E /r. PEXTRB/PEXTRD/PEXTRQ,
        // 4-288..4-290: VEX.128.66.0F3A.W1 16 /r ib. W0 is VMOVD r/m32 / VPEXTRD;
        // iced rejects VEX.L=1 and vvvv != 1111b, which are #UD here.
        Code::VEX_Vmovd_rm32_xmm
        | Code::VEX_Vmovq_rm64_xmm
        | Code::VEX_Vmovq_xmm_xmmm64
        | Code::VEX_Vmovq_xmmm64_xmm
        | Code::VEX_Vpextrq_rm64_xmm_imm8 => Operation::ExtractLane,
        Code::VEX_Vpbroadcastq_xmm_xmmm64
        | Code::VEX_Vpbroadcastq_ymm_xmmm64
        | Code::VEX_Vbroadcastsd_ymm_m64
        | Code::VEX_Vbroadcastsd_ymm_xmm => Operation::BroadcastQword,
        Code::VEX_Vbroadcastf128_ymm_m128 => Operation::Broadcast128,
        Code::VEX_Vpbroadcastb_xmm_xmmm8 | Code::VEX_Vpbroadcastb_ymm_xmmm8 => {
            Operation::BroadcastByte
        }
        Code::VEX_Vpermq_ymm_ymmm256_imm8 => Operation::PermuteQwords,
        Code::VEX_Vpcmpeqb_xmm_xmm_xmmm128 | Code::VEX_Vpcmpeqb_ymm_ymm_ymmm256 => {
            Operation::CompareBytes
        }
        Code::VEX_Vptest_xmm_xmmm128 | Code::VEX_Vptest_ymm_ymmm256 => Operation::TestBits,
        Code::VEX_Vpcmpistri_xmm_xmmm128_imm8 => {
            // Qualified unsigned-byte equal-any/equal-each profile only.
            if !matches!(i.immediate8() & 15, 0 | 8) {
                return Err(Error::UnsupportedProfile);
            }
            Operation::StringIndex
        }
        Code::VEX_Vpaddd_xmm_xmm_xmmm128 | Code::VEX_Vpaddd_ymm_ymm_ymmm256 => Operation::AddDwords,
        Code::VEX_Vpshufd_xmm_xmmm128_imm8 | Code::VEX_Vpshufd_ymm_ymmm256_imm8 => {
            Operation::ShuffleDwords
        }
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
    if matches!(op, Operation::StringIndex) {
        let left = read(operands[0], p, r)?;
        let right = read(operands[1], p, r)?;
        let ir::Operand::Imm(control) = operands[2] else {
            return Err(Error::UnsupportedInstruction);
        };
        let a = left[..16].iter().position(|&b| b == 0).unwrap_or(16);
        let b = right[..16].iter().position(|&b| b == 0).unwrap_or(16);
        let mut result = 0u16;
        for i in 0..16 {
            let equal = if control & 8 == 0 {
                i < b && left[..a].contains(&right[i])
            } else {
                (i >= a && i >= b) || (i < a && i < b && left[i] == right[i])
            };
            result |= u16::from(equal) << i;
        }
        result ^= match (control >> 4) & 3 {
            1 => u16::MAX,
            3 => ((1u32 << b) - 1) as u16,
            _ => 0,
        };
        let index = if result == 0 {
            16
        } else if control & 64 == 0 {
            result.trailing_zeros()
        } else {
            15 - result.leading_zeros()
        };
        r.gpr[1] = u64::from(index);
        r.flags = (r.flags & !0x8d5)
            | u64::from(result != 0)
            | (u64::from(b < 16) << 6)
            | (u64::from(a < 16) << 7)
            | (u64::from(result & 1 != 0) << 11);
        return Ok(());
    }
    if matches!(op, Operation::TestBits) {
        let left = read(operands[0], p, r)?;
        let right = read(operands[1], p, r)?;
        let zero = left[..width]
            .iter()
            .zip(&right[..width])
            .all(|(&a, &b)| a & b == 0);
        let carry = left[..width]
            .iter()
            .zip(&right[..width])
            .all(|(&a, &b)| !a & b == 0);
        // Intel PTEST: CF/ZF are computed, OF/SF/AF/PF cleared; other flags unchanged.
        r.flags = (r.flags & !0x8d5) | u64::from(carry) | (u64::from(zero) << 6);
        return Ok(());
    }
    let mut bytes = read(operands[1], p, r)?;
    if matches!(op, Operation::MergeLowQword) {
        let low = read(operands[2], p, r)?;
        bytes[..8].copy_from_slice(&low[..8]);
    }
    if matches!(op, Operation::CompareBytes) {
        let right = read(operands[2], p, r)?;
        for (byte, right) in bytes[..width].iter_mut().zip(&right[..width]) {
            *byte = if *byte == *right { 0xff } else { 0 };
        }
    }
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
    if matches!(op, Operation::AddDwords) {
        let right = read(operands[2], p, r)?;
        for (lane, right) in bytes[..width]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(right[..width].as_chunks::<4>().0)
        {
            *lane = u32::from_le_bytes(*lane)
                .wrapping_add(u32::from_le_bytes(*right))
                .to_le_bytes();
        }
    }
    if matches!(op, Operation::ShuffleDwords) {
        let ir::Operand::Imm(select) = operands[2] else {
            return Err(Error::UnsupportedInstruction);
        };
        let source = bytes;
        for (i, dst) in bytes[..width].as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *dst =
                source.as_chunks::<4>().0[(i / 4) * 4 + ((select >> ((i % 4) * 2)) & 3) as usize];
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
    if matches!(op, Operation::PermuteQwords) {
        let ir::Operand::Imm(select) = operands[2] else {
            return Err(Error::UnsupportedInstruction);
        };
        let source = bytes;
        for (i, destination) in bytes.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            *destination = source.as_chunks::<8>().0[((select >> (i * 2)) & 3) as usize];
        }
    }
    if matches!(op, Operation::Broadcast128) {
        bytes.copy_within(..16, 16);
    }
    if matches!(op, Operation::BroadcastByte) {
        let value = bytes[0];
        bytes = [0; 32];
        bytes[..width].fill(value);
    }
    if matches!(op, Operation::BroadcastQword) {
        let lane = bytes.as_chunks::<8>().0[0];
        bytes = [0; 32];
        for destination in bytes[..width].as_chunks_mut::<8>().0 {
            *destination = lane;
        }
    }
    if matches!(op, Operation::ExtractLane) {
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
        // Only ExtractLane has a GPR destination: r32/r64, with width-aware zero extension.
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
