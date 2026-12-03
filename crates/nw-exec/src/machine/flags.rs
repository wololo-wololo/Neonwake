pub(super) const CF: u64 = 1;
pub(super) const PF: u64 = 1 << 2;
pub(super) const AF: u64 = 1 << 4;
pub(super) const ZF: u64 = 1 << 6;
pub(super) const SF: u64 = 1 << 7;
pub(super) const OF: u64 = 1 << 11;

pub(super) fn signed(n: u64, width: usize) -> i128 {
    ((n << (64 - width * 8)) as i64 >> (64 - width * 8)) as i128
}
pub(super) fn arithmetic(
    old: u64,
    a: u64,
    b: u64,
    carry: bool,
    width: usize,
    subtract: bool,
) -> (u64, u64) {
    let mask = super::ir::mask(width);
    let a = a & mask;
    let b = b & mask;
    let c = u64::from(carry);
    let result = if subtract {
        a.wrapping_sub(b).wrapping_sub(c)
    } else {
        a.wrapping_add(b).wrapping_add(c)
    } & mask;
    let carry = if subtract {
        (a as u128) < b as u128 + c as u128
    } else {
        a as u128 + b as u128 + c as u128 > mask as u128
    };
    let exact = if subtract {
        signed(a, width) - signed(b, width) - c as i128
    } else {
        signed(a, width) + signed(b, width) + c as i128
    };
    let overflow = exact != signed(result, width);
    let mut flags = szp(old, result, width) & !(CF | OF | AF);
    if carry {
        flags |= CF;
    }
    if overflow {
        flags |= OF;
    }
    if (a ^ b ^ result) & 16 != 0 {
        flags |= AF;
    }
    (result, flags)
}
pub(super) fn szp(old: u64, result: u64, width: usize) -> u64 {
    let result = result & super::ir::mask(width);
    let mut flags = old & !(SF | ZF | PF);
    if result == 0 {
        flags |= ZF;
    }
    if result & (1 << (width * 8 - 1)) != 0 {
        flags |= SF;
    }
    if (result as u8).count_ones().is_multiple_of(2) {
        flags |= PF;
    }
    flags | 2
}
pub(super) fn condition(code: u8, f: u64) -> bool {
    let (c, p, z, s, o) = (
        f & CF != 0,
        f & PF != 0,
        f & ZF != 0,
        f & SF != 0,
        f & OF != 0,
    );
    match code {
        1 => o,
        2 => !o,
        3 => c,
        4 => !c,
        5 => z,
        6 => !z,
        7 => c || z,
        8 => !c && !z,
        9 => s,
        10 => !s,
        11 => p,
        12 => !p,
        13 => s != o,
        14 => s == o,
        15 => z || s != o,
        16 => !z && s == o,
        _ => false,
    }
}
