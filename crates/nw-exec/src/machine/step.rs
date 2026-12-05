use super::{
    flags::*,
    ir::{Op, Operand, Reg, mask},
    *,
};
use crate::{coordinator::AtomicOp, tls::TcbGuard};

fn read<P: MemoryPort>(
    operand: Operand,
    p: &mut Participant<P>,
    r: &Registers,
) -> Result<u64, Error> {
    match operand {
        Operand::Vector { .. } => Err(Error::UnsupportedInstruction),
        Operand::Reg(reg) => Ok(reg.get(&r.gpr)),
        Operand::Imm(value) => Ok(value),
        Operand::Memory { width, .. } => load(p, r, operand.address(&r.gpr, r.fs, r.gs)?, width),
    }
}
fn load<P: MemoryPort>(
    p: &mut Participant<P>,
    r: &Registers,
    address: u64,
    width: usize,
) -> Result<u64, Error> {
    let mut bytes = [0; 8];
    let at = access(r.tcb, address, width, false)?;
    p.read(at, &mut bytes[..width])?;
    p.note_load(at, width);
    Ok(u64::from_le_bytes(bytes))
}
fn write<P: MemoryPort>(
    operand: Operand,
    p: &mut Participant<P>,
    r: &mut ScalarState,
    value: u64,
) -> Result<(), Error> {
    match operand {
        Operand::Reg(reg) => {
            reg.set(&mut r.gpr, value);
            Ok(())
        }
        Operand::Memory { width, .. } => p.write(
            access(r.tcb, operand.address(&r.gpr, r.fs, r.gs)?, width, true)?,
            &value.to_le_bytes()[..width],
        ),
        _ => Err(Error::UnsupportedInstruction),
    }
}
fn register(operand: Operand) -> Result<Reg, Error> {
    match operand {
        Operand::Reg(r) => Ok(r),
        _ => Err(Error::UnsupportedInstruction),
    }
}

// Only integer state is staged for scalar instructions. Vector state remains
// in the owning Registers and cannot be copied or modified by this temporary.
struct ScalarState {
    gpr: [u64; 16],
    rip: u64,
    flags: u64,
    fs: u64,
    gs: u64,
    tcb: TcbGuard,
}

fn commit_scalar(r: &mut Registers, next: &ScalarState) {
    // Segment bases are read-only; only these fields may have changed.
    r.gpr = next.gpr;
    r.flags = next.flags;
    r.rip = next.rip;
}

pub(super) fn execute<P: MemoryPort>(
    m: &Machine,
    p: &mut Participant<P>,
    r: &mut Registers,
    i: ir::Decoded,
) -> Result<Event, Error> {
    if let Op::Vector(op) = i.op {
        super::vector::execute(op, i.operands, p, r)?;
        r.rip = i.next;
        return Ok(Event::Continue);
    }
    let mut next = ScalarState {
        gpr: r.gpr,
        rip: i.next,
        flags: r.flags,
        fs: r.fs,
        gs: r.gs,
        tcb: r.tcb,
    };
    let a = i.operands.first().copied().unwrap_or(Operand::Imm(0));
    let b = i.operands.get(1).copied().unwrap_or(Operand::Imm(0));
    let width = a.width();
    let mut event = Event::Continue;
    match i.op {
        // Every canonical write makes bytes visible to admitted CPU participants
        // before the next instruction. There is no deferred NT-store queue.
        // Backing versions publish at epoch seal; GPU ownership stays excluded
        // until that transfer. SFENCE needs no additional version publication.
        Op::StoreFence => {}
        Op::Mov => {
            let value = read(b, p, r)?;
            write(a, p, &mut next, value)?;
        }
        Op::Extend(sign) => {
            let value = read(b, p, r)?;
            let value = if sign {
                signed(value, b.width()) as u64
            } else {
                value
            };
            write(a, p, &mut next, value)?;
        }
        Op::Shlx | Op::Shrx | Op::Sarx => {
            let source = read(b, p, r)?;
            let count = read(i.operands[2], p, r)? & if width == 8 { 63 } else { 31 };
            let result = match i.op {
                Op::Shlx => source << count,
                Op::Shrx => source >> count,
                _ => (signed(source, width) >> count) as u64,
            };
            write(a, p, &mut next, result)?;
        }
        Op::Mulx => {
            // Both sources use the old state, even when destinations alias RDX
            // or an address register. A failed read changes no architectural state.
            let source = read(i.operands[2], p, r)?;
            let product = u128::from(r.gpr[2] & mask(width)) * u128::from(source);
            // Truncate the low half; the shifted high half always fits u64.
            // Write high last: equal destinations retain the high product half.
            write(b, p, &mut next, product as u64)?;
            write(a, p, &mut next, (product >> (width * 8)) as u64)?;
        }
        Op::Div => {
            // Read the divisor before writing implicit destinations (including
            // AL/AH/AX/RAX and DX/RDX aliases). Use u128 for the full dividend.
            let divisor = u128::from(read(a, p, r)?);
            let low_mask = mask(width);
            let dividend = if width == 1 {
                u128::from(r.gpr[0] & 0xffff)
            } else {
                (u128::from(r.gpr[2] & low_mask) << (width * 8)) | u128::from(r.gpr[0] & low_mask)
            };
            let quotient = dividend.checked_div(divisor).ok_or(Error::DivideError)?;
            if quotient > u128::from(low_mask) {
                return Err(Error::DivideError);
            }
            let remainder = (dividend % divisor) as u64;
            let reg = |index, shift| Reg {
                index,
                width,
                shift,
            };
            reg(0, 0).set(&mut next.gpr, quotient as u64);
            if width == 1 {
                reg(0, 8).set(&mut next.gpr, remainder);
            } else {
                reg(2, 0).set(&mut next.gpr, remainder);
            }
            // All arithmetic flags are undefined; preserve them deterministically.
        }
        Op::SignAccumulator(from) => {
            let value = signed(r.gpr[0], from) as u64;
            Reg {
                index: 0,
                width: from * 2,
                shift: 0,
            }
            .set(&mut next.gpr, value);
        }
        Op::SignHigh(width) => {
            let value = if signed(r.gpr[0], width) < 0 {
                u64::MAX
            } else {
                0
            };
            Reg {
                index: 2,
                width,
                shift: 0,
            }
            .set(&mut next.gpr, value);
        }
        Op::BitTest => {
            let value = read(a, p, r)?;
            let bit = read(b, p, r)? & (width as u64 * 8 - 1);
            next.flags = (r.flags & !CF) | ((value >> bit) & 1);
        }
        Op::PopulationCount => {
            let value = read(b, p, r)?;
            write(a, p, &mut next, u64::from(value.count_ones()))?;
            // POPCNT clears every arithmetic flag, except ZF for a zero source.
            next.flags =
                (r.flags & !(CF | PF | AF | ZF | SF | OF)) | if value == 0 { ZF } else { 0 };
        }
        Op::LeadingZeros => {
            let value = read(b, p, r)?;
            let count = u64::from(value.leading_zeros()) - (64 - width as u64 * 8);
            write(a, p, &mut next, count)?;
            // Intel SDM LZCNT: CF reports zero input; ZF reports zero count.
            // Other arithmetic flags are undefined; preserve them deterministically.
            next.flags = (r.flags & !(CF | ZF))
                | if value == 0 { CF } else { 0 }
                | if count == 0 { ZF } else { 0 };
        }
        Op::Lea => {
            let value = b.address(&r.gpr, r.fs, r.gs)?;
            write(a, p, &mut next, value)?;
        }
        Op::Push => {
            let value = read(a, p, r)?; // PUSH RSP/memory uses old RSP.
            let at = r.gpr[4].checked_sub(8).ok_or(Error::Stack)?;
            p.write(access(r.tcb, at, 8, true)?, &value.to_le_bytes())?;
            next.gpr[4] = at;
        }
        Op::Pop => {
            let value = load(p, r, r.gpr[4], 8)?;
            next.gpr[4] = r.gpr[4].checked_add(8).ok_or(Error::Stack)?;
            // POP [RSP] uses incremented RSP; POP RSP overwrites it.
            write(a, p, &mut next, value)?;
        }
        Op::Leave => {
            let value = load(p, r, r.gpr[5], 8)?;
            next.gpr[4] = r.gpr[5].checked_add(8).ok_or(Error::Stack)?;
            next.gpr[5] = value;
        }
        Op::Call | Op::Jump | Op::Branch(_) => {
            let taken = match i.op {
                Op::Branch(c) => condition(c, r.flags),
                _ => true,
            };
            if taken {
                let target = read(a, p, r)?; // CALL [RSP] before pushing.
                m.target(target)?;
                if matches!(i.op, Op::Call) {
                    let at = r.gpr[4].checked_sub(8).ok_or(Error::Stack)?;
                    p.write(access(r.tcb, at, 8, true)?, &i.next.to_le_bytes())?;
                    next.gpr[4] = at;
                }
                next.rip = target;
                if let Some(&id) = m.imports.get(&GuestVa(target)) {
                    event = Event::Import(id);
                }
            }
        }
        Op::Ret(extra) => {
            let target = load(p, r, r.gpr[4], 8)?;
            if target != crate::tls::RETURN_SENTINEL.0 {
                m.target(target)?;
            }
            next.gpr[4] = r.gpr[4].checked_add(8 + extra as u64).ok_or(Error::Stack)?;
            next.rip = target;
            event = Event::Return;
        }
        Op::Set(c) => write(a, p, &mut next, u64::from(condition(c, r.flags)))?,
        Op::Cmov(c) => {
            // Memory CMOV reads/faults even when the condition is false.
            let value = read(b, p, r)?;
            if condition(c, r.flags) {
                write(a, p, &mut next, value)?;
            } else if let Operand::Reg(destination) = a
                && destination.width == 4
            {
                destination.set(&mut next.gpr, destination.get(&r.gpr));
            }
        }
        Op::CompareExchange128 => {
            let expected = (u128::from(r.gpr[2]) << 64) | u128::from(r.gpr[0]);
            let replacement = (u128::from(r.gpr[1]) << 64) | u128::from(r.gpr[3]);
            let address = access(r.tcb, a.address(&r.gpr, r.fs, r.gs)?, 16, true)?;
            let old = p.compare_exchange128(address, expected, replacement)?;
            next.flags = (r.flags & !ZF) | if old == expected { ZF } else { 0 };
            if old != expected {
                next.gpr[0] = old as u64;
                next.gpr[2] = (old >> 64) as u64;
            }
        }
        Op::Exchange | Op::Xadd | Op::CompareExchange => {
            let source = register(b)?;
            let value = source.get(&r.gpr);
            let old = if matches!(a, Operand::Memory { .. }) {
                let op = match i.op {
                    Op::Exchange => AtomicOp::Exchange(value),
                    Op::Xadd => AtomicOp::Add(value),
                    _ => AtomicOp::CompareExchange {
                        expected: r.gpr[0],
                        replacement: value,
                    },
                };
                // Conservative indivisibility also for the unlocked forms.
                p.atomic(
                    access(r.tcb, a.address(&r.gpr, r.fs, r.gs)?, width, true)?,
                    width,
                    op,
                )?
            } else {
                let old = read(a, p, r)?;
                let value = match i.op {
                    Op::Xadd => old.wrapping_add(value),
                    _ => value,
                };
                if !matches!(i.op, Op::CompareExchange) || old == r.gpr[0] & mask(width) {
                    write(a, p, &mut next, value)?;
                }
                old
            };
            match i.op {
                Op::Exchange => source.set(&mut next.gpr, old),
                Op::Xadd => {
                    source.set(&mut next.gpr, old);
                    // If both operands name one register, destination wins.
                    if let Operand::Reg(destination) = a {
                        destination.set(&mut next.gpr, old.wrapping_add(value));
                    }
                    next.flags = arithmetic(r.flags, old, value, false, width, false).1;
                }
                _ => {
                    let expected = r.gpr[0] & mask(width);
                    next.flags = arithmetic(r.flags, expected, old, false, width, true).1;
                    if old != expected {
                        Reg {
                            index: 0,
                            width,
                            shift: 0,
                        }
                        .set(&mut next.gpr, old);
                    }
                }
            }
        }
        Op::Add if i.locked => {
            let value = read(b, p, r)?;
            let old = p.atomic(
                access(r.tcb, a.address(&r.gpr, r.fs, r.gs)?, width, true)?,
                width,
                AtomicOp::Add(value),
            )?;
            let (_, flags) = arithmetic(r.flags, old, value, false, width, false);
            next.flags = flags;
        }
        Op::Inc | Op::Dec if i.locked => {
            let decrement = matches!(i.op, Op::Dec);
            let old = p.atomic(
                access(r.tcb, a.address(&r.gpr, r.fs, r.gs)?, width, true)?,
                width,
                AtomicOp::Add(if decrement { mask(width) } else { 1 }),
            )?;
            let (_, flags) = arithmetic(r.flags, old, 1, false, width, decrement);
            next.flags = (flags & !CF) | (r.flags & CF);
        }
        Op::Nop => {}
        _ => {
            let old = read(a, p, r)?;
            let value = read(b, p, r)?;
            let (result, flags) = match i.op {
                Op::Add | Op::Adc => arithmetic(
                    r.flags,
                    old,
                    value,
                    matches!(i.op, Op::Adc) && r.flags & CF != 0,
                    width,
                    false,
                ),
                Op::Sub | Op::Sbb | Op::Cmp => arithmetic(
                    r.flags,
                    old,
                    value,
                    matches!(i.op, Op::Sbb) && r.flags & CF != 0,
                    width,
                    true,
                ),
                Op::Inc | Op::Dec => {
                    let (v, f) = arithmetic(r.flags, old, 1, false, width, matches!(i.op, Op::Dec));
                    (v, (f & !CF) | (r.flags & CF))
                }
                Op::Neg => arithmetic(r.flags, 0, old, false, width, true),
                Op::Not => (!old, r.flags),
                Op::And | Op::Test | Op::Or | Op::Xor => {
                    let value = match i.op {
                        Op::Or => old | value,
                        Op::Xor => old ^ value,
                        _ => old & value,
                    };
                    (value, szp(r.flags, value, width) & !(CF | OF))
                }
                Op::Shl | Op::Shr | Op::Sar => {
                    let count = (value & if width == 8 { 63 } else { 31 }) as usize;
                    if count == 0 {
                        // A 32-bit destination still zero-extends; a memory RMW
                        // still requires writable access even with zero count.
                        write(a, p, &mut next, old)?;
                        commit_scalar(r, &next);
                        return Ok(event);
                    }
                    if count >= width * 8 {
                        return Err(Error::UnsupportedProfile);
                    }
                    let carry = if matches!(i.op, Op::Shl) {
                        old >> (width * 8 - count) & 1
                    } else {
                        old >> (count - 1) & 1
                    };
                    let result = match i.op {
                        Op::Shl => old << count,
                        Op::Shr => old >> count,
                        _ => (signed(old, width) >> count) as u64,
                    } & mask(width);
                    let mut flags = szp(r.flags, result, width) & !CF;
                    flags |= carry;
                    if count == 1 {
                        flags &= !OF;
                        let overflow = match i.op {
                            Op::Shl => (result >> (width * 8 - 1)) ^ carry,
                            Op::Shr => old >> (width * 8 - 1),
                            _ => 0,
                        };
                        if overflow != 0 {
                            flags |= OF;
                        }
                    }
                    (result, flags)
                }
                Op::Imul => {
                    let (left, right) = if i.count == 3 {
                        (value, read(i.operands[2], p, r)?)
                    } else {
                        (old, value)
                    };
                    let product = signed(left, width) * signed(right, width);
                    let result = product as u64 & mask(width);
                    let f = if product != signed(result, width) {
                        CF | OF
                    } else {
                        0
                    };
                    (result, (r.flags & !(CF | OF)) | f)
                }
                _ => return Err(Error::UnsupportedInstruction),
            };
            if !matches!(i.op, Op::Cmp | Op::Test) {
                write(a, p, &mut next, result)?;
            }
            next.flags = flags;
        }
    }
    commit_scalar(r, &next);
    Ok(event)
}
