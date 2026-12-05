//! Validated scalar instruction records. No iced type crosses the public API.
use super::Error;
use iced_x86::{
    Code, Decoder, DecoderError, DecoderOptions, Instruction, Mnemonic as M, OpKind, Register,
};

#[derive(Clone, Copy, Debug)]
pub(super) struct Reg {
    pub index: usize,
    pub width: usize,
    pub shift: u32,
}
impl Reg {
    pub fn from(r: Register) -> Result<Self, Error> {
        let index = match r.full_register() {
            Register::RAX => 0,
            Register::RCX => 1,
            Register::RDX => 2,
            Register::RBX => 3,
            Register::RSP => 4,
            Register::RBP => 5,
            Register::RSI => 6,
            Register::RDI => 7,
            Register::R8 => 8,
            Register::R9 => 9,
            Register::R10 => 10,
            Register::R11 => 11,
            Register::R12 => 12,
            Register::R13 => 13,
            Register::R14 => 14,
            Register::R15 => 15,
            _ => return Err(Error::UnsupportedInstruction),
        };
        Ok(Self {
            index,
            width: r.size(),
            shift: if matches!(r, Register::AH | Register::CH | Register::DH | Register::BH) {
                8
            } else {
                0
            },
        })
    }
    pub fn get(self, gpr: &[u64; 16]) -> u64 {
        (gpr[self.index] >> self.shift) & mask(self.width)
    }
    pub fn set(self, gpr: &mut [u64; 16], value: u64) {
        let value = value & mask(self.width);
        if self.width >= 4 {
            gpr[self.index] = value;
        } else {
            let m = mask(self.width) << self.shift;
            gpr[self.index] = (gpr[self.index] & !m) | (value << self.shift);
        }
    }
}
pub(super) fn mask(width: usize) -> u64 {
    u64::MAX >> (64 - width * 8)
}

#[derive(Clone, Copy)]
pub(super) enum Operand {
    Vector {
        index: usize,
        width: usize,
    },
    Reg(Reg),
    Imm(u64),
    Memory {
        instruction: Instruction,
        operand: u32,
        width: usize,
    },
}
impl Operand {
    pub fn width(self) -> usize {
        match self {
            Self::Vector { width, .. } => width,
            Self::Reg(r) => r.width,
            Self::Memory { width, .. } => width,
            Self::Imm(_) => 8,
        }
    }
    pub fn address(self, gpr: &[u64; 16], fs: u64, gs: u64) -> Result<u64, Error> {
        let Self::Memory {
            instruction,
            operand,
            ..
        } = self
        else {
            return Err(Error::UnsupportedInstruction);
        };
        instruction
            .virtual_address(operand, 0, |register, _, _| match register {
                Register::FS => Some(fs),
                Register::GS => Some(gs),
                Register::ES | Register::CS | Register::SS | Register::DS => Some(0),
                _ => Reg::from(register).ok().map(|reg| reg.get(gpr)),
            })
            .ok_or(Error::Range)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Op {
    Vector(super::vector::Operation),
    Mov,
    Extend(bool),
    Lea,
    Add,
    Adc,
    Sub,
    Sbb,
    And,
    Or,
    Xor,
    Cmp,
    Test,
    Inc,
    Dec,
    Neg,
    Not,
    Shl,
    Shr,
    Sar,
    Imul,
    Mulx,
    Div,
    LeadingZeros,
    PopulationCount,
    StoreFence,
    BitTest,
    SignAccumulator(usize),
    SignHigh(usize),
    Shlx,
    Shrx,
    Sarx,
    Push,
    Pop,
    Leave,
    Call,
    Jump,
    Branch(u8),
    Set(u8),
    Cmov(u8),
    Ret(u16),
    Exchange,
    Xadd,
    CompareExchange,
    CompareExchange128,
    Nop,
}
pub(super) struct Decoded {
    pub op: Op,
    pub operands: [Operand; 3],
    pub count: usize,
    pub next: u64,
    pub locked: bool,
}

pub(super) fn decode(ip: u64, bytes: &[u8]) -> Result<Decoded, Error> {
    let mut decoder = Decoder::with_ip(64, bytes, ip, DecoderOptions::AMD);
    let i = decoder.decode();
    if decoder.last_error() != DecoderError::None || i.is_invalid() {
        return Err(Error::UnsupportedInstruction);
    }
    if super::super::decode::unsupported(&i) || i.has_rep_prefix() || i.has_repne_prefix() {
        return Err(Error::UnsupportedInstruction);
    }
    if let Some(op) = super::vector::decode(&i)? {
        let mut operands = [Operand::Imm(0); 3];
        for n in 0..i.op_count() {
            operands[n as usize] = super::vector::operand(&i, n)?;
        }
        return Ok(Decoded {
            op: Op::Vector(op),
            operands,
            count: i.op_count() as usize,
            next: ip.checked_add(i.len() as u64).ok_or(Error::Range)?,
            locked: false,
        });
    }
    let condition = i.condition_code() as u8;
    let op = match i.mnemonic() {
        M::Mov => Op::Mov,
        M::Movzx => Op::Extend(false),
        M::Movsx | M::Movsxd => Op::Extend(true),
        M::Lea => Op::Lea,
        M::Popcnt
            if matches!(
                i.code(),
                Code::Popcnt_r16_rm16 | Code::Popcnt_r32_rm32 | Code::Popcnt_r64_rm64
            ) =>
        {
            Op::PopulationCount
        }
        M::Lzcnt
            if matches!(
                i.code(),
                Code::Lzcnt_r16_rm16 | Code::Lzcnt_r32_rm32 | Code::Lzcnt_r64_rm64
            ) =>
        {
            Op::LeadingZeros
        }
        M::Add => Op::Add,
        M::Adc => Op::Adc,
        M::Sub => Op::Sub,
        M::Sbb => Op::Sbb,
        M::And => Op::And,
        M::Or => Op::Or,
        M::Xor => Op::Xor,
        M::Cmp => Op::Cmp,
        M::Test => Op::Test,
        M::Inc => Op::Inc,
        M::Dec => Op::Dec,
        M::Neg => Op::Neg,
        M::Not => Op::Not,
        M::Shl | M::Sal => Op::Shl,
        M::Shr => Op::Shr,
        M::Sar => Op::Sar,
        M::Imul if i.op_count() >= 2 => Op::Imul,
        M::Mulx
            if matches!(
                i.code(),
                Code::VEX_Mulx_r32_r32_rm32 | Code::VEX_Mulx_r64_r64_rm64
            ) =>
        {
            Op::Mulx
        }
        M::Div
            if matches!(
                i.code(),
                Code::Div_rm8 | Code::Div_rm16 | Code::Div_rm32 | Code::Div_rm64
            ) =>
        {
            Op::Div
        }
        M::Push => Op::Push,
        M::Pop => Op::Pop,
        M::Leave if i.code() == Code::Leaveq => Op::Leave,
        M::Call if i.code() == Code::Call_rel32_64 || i.code() == Code::Call_rm64 => Op::Call,
        M::Jmp
            if matches!(
                i.code(),
                Code::Jmp_rel8_64 | Code::Jmp_rel32_64 | Code::Jmp_rm64
            ) =>
        {
            Op::Jump
        }
        M::Ret if matches!(i.code(), Code::Retnq | Code::Retnq_imm16) => {
            Op::Ret(if i.op_count() == 0 {
                0
            } else {
                i.immediate16()
            })
        }
        M::Xchg => Op::Exchange,
        M::Xadd => Op::Xadd,
        M::Cmpxchg => Op::CompareExchange,
        M::Cmpxchg16b if i.code() == Code::Cmpxchg16b_m128 => Op::CompareExchange128,
        M::Shlx
            if matches!(
                i.code(),
                Code::VEX_Shlx_r32_rm32_r32 | Code::VEX_Shlx_r64_rm64_r64
            ) =>
        {
            Op::Shlx
        }
        M::Shrx
            if matches!(
                i.code(),
                Code::VEX_Shrx_r32_rm32_r32 | Code::VEX_Shrx_r64_rm64_r64
            ) =>
        {
            Op::Shrx
        }
        M::Sarx
            if matches!(
                i.code(),
                Code::VEX_Sarx_r32_rm32_r32 | Code::VEX_Sarx_r64_rm64_r64
            ) =>
        {
            Op::Sarx
        }
        M::Bt
            if i.op0_kind() == OpKind::Register
                && matches!(
                    i.code(),
                    Code::Bt_rm16_r16
                        | Code::Bt_rm32_r32
                        | Code::Bt_rm64_r64
                        | Code::Bt_rm16_imm8
                        | Code::Bt_rm32_imm8
                        | Code::Bt_rm64_imm8
                ) =>
        {
            Op::BitTest
        }
        M::Cbw if i.code() == Code::Cbw => Op::SignAccumulator(1),
        M::Cwde if i.code() == Code::Cwde => Op::SignAccumulator(2),
        M::Cdqe if i.code() == Code::Cdqe => Op::SignAccumulator(4),
        M::Cwd if i.code() == Code::Cwd => Op::SignHigh(2),
        M::Cdq if i.code() == Code::Cdq => Op::SignHigh(4),
        M::Cqo if i.code() == Code::Cqo => Op::SignHigh(8),
        M::Nop => Op::Nop,
        M::Sfence if i.code() == Code::Sfence => Op::StoreFence,
        _ if i.is_jcc_short_or_near() => Op::Branch(condition),
        M::Seta
        | M::Setae
        | M::Setb
        | M::Setbe
        | M::Sete
        | M::Setg
        | M::Setge
        | M::Setl
        | M::Setle
        | M::Setne
        | M::Setno
        | M::Setnp
        | M::Setns
        | M::Seto
        | M::Setp
        | M::Sets => Op::Set(condition),
        M::Cmova
        | M::Cmovae
        | M::Cmovb
        | M::Cmovbe
        | M::Cmove
        | M::Cmovg
        | M::Cmovge
        | M::Cmovl
        | M::Cmovle
        | M::Cmovne
        | M::Cmovno
        | M::Cmovnp
        | M::Cmovns
        | M::Cmovo
        | M::Cmovp
        | M::Cmovs => Op::Cmov(condition),
        _ => return Err(Error::UnsupportedInstruction),
    };
    let count = i.op_count() as usize;
    if count > 3 {
        return Err(Error::UnsupportedInstruction);
    }
    let mut operands = [Operand::Imm(0); 3];
    if !matches!(op, Op::Ret(_) | Op::Nop | Op::Leave) {
        for n in 0..i.op_count() {
            operands[n as usize] = match i.op_kind(n) {
                OpKind::Register => Operand::Reg(Reg::from(i.op_register(n))?),
                OpKind::Memory => {
                    let width = if matches!(op, Op::Lea) {
                        8
                    } else {
                        i.memory_size().size()
                    };
                    if !matches!(width, 1 | 2 | 4 | 8)
                        && !(matches!(op, Op::CompareExchange128) && width == 16)
                    {
                        return Err(Error::UnsupportedInstruction);
                    }
                    let mut address_instruction = i;
                    if matches!(op, Op::Lea) {
                        address_instruction.set_segment_prefix(Register::None);
                    }
                    memory_operand(address_instruction, n, width)?
                }
                OpKind::NearBranch64 => Operand::Imm(i.near_branch64()),
                OpKind::Immediate8 => Operand::Imm(i.immediate8() as u64),
                OpKind::Immediate16 => Operand::Imm(i.immediate16() as u64),
                OpKind::Immediate32 => Operand::Imm(i.immediate32() as u64),
                OpKind::Immediate64 => Operand::Imm(i.immediate64()),
                OpKind::Immediate8to16 => Operand::Imm(i.immediate8to16() as u64),
                OpKind::Immediate8to32 => Operand::Imm(i.immediate8to32() as u64),
                OpKind::Immediate8to64 => Operand::Imm(i.immediate8to64() as u64),
                OpKind::Immediate32to64 => Operand::Imm(i.immediate32to64() as u64),
                _ => return Err(Error::UnsupportedInstruction),
            };
        }
    }
    if matches!(op, Op::Push | Op::Pop) && !matches!(i.stack_pointer_increment(), 8 | -8) {
        return Err(Error::UnsupportedProfile);
    }
    if i.has_lock_prefix()
        && (!matches!(
            op,
            Op::Exchange
                | Op::Xadd
                | Op::CompareExchange
                | Op::CompareExchange128
                | Op::Add
                | Op::Inc
                | Op::Dec
        ) || !matches!(operands.first(), Some(Operand::Memory { .. })))
    {
        return Err(Error::UnsupportedInstruction);
    }
    Ok(Decoded {
        op,
        operands,
        count,
        next: ip.checked_add(i.len() as u64).ok_or(Error::Range)?,
        locked: i.has_lock_prefix(),
    })
}

/// Shared GPR-based memory addressing validation for scalar and vector operands.
pub(super) fn memory_operand(
    instruction: Instruction,
    operand: u32,
    width: usize,
) -> Result<Operand, Error> {
    for r in [instruction.memory_base(), instruction.memory_index()] {
        if !matches!(r, Register::None | Register::RIP | Register::EIP) {
            Reg::from(r)?;
        }
    }
    Ok(Operand::Memory {
        instruction,
        operand,
        width,
    })
}
