// SPDX-License-Identifier: GPL-2.0-only

//! Exact binary32 RTE arithmetic (add, subtract, multiply and fused
//! multiply-add) using integer bits. Written from the binary32
//! representation and Khronos integer instruction semantics, with no imported
//! arithmetic implementation. Host float flushing and contraction cannot affect
//! these operations. Every helper emits a fixed number of instructions (O(1)).

use super::{Emitter, Error, Op, Type, glsl, op};

impl Emitter<'_> {
    /// Shift right, retaining a sticky low bit for every discarded nonzero bit.
    /// The actual shift is always below the width, even on a discarded select
    /// arm: SPIR-V otherwise produces poison. `distance` is an unsigned u32.
    fn right_jam(&mut self, t: Type, x: u32, distance: u32) -> Result<u32, Error> {
        let width = if t == Type::U64 { 64 } else { 32 };
        let limit = self.u32(width - 1)?;
        let large = self.icmp(op::U_GREATER_THAN, distance, limit)?;
        let safe = self.select(Type::U32, large, limit, distance)?;
        let zero = self.constant(t, 0)?;
        let one = self.constant(t, 1)?;
        let all = self.constant(
            t,
            if t == Type::U64 {
                u64::MAX
            } else {
                u64::from(u32::MAX)
            },
        )?;
        let mask = self.emit(op::SHIFT_LEFT_LOGICAL, t, &[all, safe])?;
        let mask = self.emit(op::NOT, t, &[mask])?;
        let lost = self.emit(op::BITWISE_AND, t, &[x, mask])?;
        let lost = self.icmp(op::I_NOT_EQUAL, lost, zero)?;
        let sticky = self.select(t, lost, one, zero)?;
        let shifted = self.emit(op::SHIFT_RIGHT_LOGICAL, t, &[x, safe])?;
        let result = self.emit(op::BITWISE_OR, t, &[shifted, sticky])?;
        let nonzero = self.icmp(op::I_NOT_EQUAL, x, zero)?;
        let any = self.select(t, nonzero, one, zero)?;
        self.select(t, large, any, result)
    }

    /// Unbiased-significand input: value = sig * 2^(exp-150), with exp >= 1.
    fn float_parts(&mut self, bits: u32) -> Result<(u32, u32), Error> {
        let exp = self.field(bits, 23, 8)?;
        let zero = self.u32(0)?;
        let one = self.u32(1)?;
        let denormal = self.icmp(op::I_EQUAL, exp, zero)?;
        let hidden = self.u32(0x80_0000)?;
        let hidden = self.select(Type::U32, denormal, zero, hidden)?;
        let fraction = self.iop_imm(op::BITWISE_AND, bits, 0x7F_FFFF)?;
        let sig = self.iop(op::BITWISE_OR, fraction, hidden)?;
        let exp = self.select(Type::U32, denormal, one, exp)?;
        Ok((sig, exp))
    }

    /// Most significant bit, defining zero's index as zero. FindUMsb itself
    /// returns all ones for zero, which must not reach a shift instruction.
    fn msb32(&mut self, x: u32) -> Result<u32, Error> {
        let msb = self.emit(op::EXT_INST, Type::U32, &[self.glsl, glsl::FIND_U_MSB, x])?;
        let zero = self.u32(0)?;
        let empty = self.icmp(op::I_EQUAL, x, zero)?;
        self.select(Type::U32, empty, zero, msb)
    }

    /// Pack a magnitude with its leading bit at 26 and three rounding bits.
    /// `exp` is a signed two's-complement u32 (bounded here to -171..384).
    /// Underflow is jammed before a *single* rounding, avoiding double rounding.
    fn round_float(&mut self, sig: u32, exp: u32, sign: u32) -> Result<u32, Error> {
        let zero = self.u32(0)?;
        let one = self.u32(1)?;
        let tiny = self.icmp(op::S_LESS_THAN, exp, one)?;
        let distance = self.iop(op::I_SUB, one, exp)?;
        let distance = self.select(Type::U32, tiny, distance, zero)?;
        let sig = self.right_jam(Type::U32, sig, distance)?;
        let exp = self.select(Type::U32, tiny, one, exp)?;
        let tail = self.iop_imm(op::BITWISE_AND, sig, 7)?;
        let main = self.iop_imm(op::SHIFT_RIGHT_LOGICAL, sig, 3)?;
        let four = self.u32(4)?;
        let above = self.icmp(op::U_GREATER_THAN, tail, four)?;
        let halfway = self.icmp(op::I_EQUAL, tail, four)?;
        let odd = self.iop_imm(op::BITWISE_AND, main, 1)?;
        let odd = self.icmp(op::I_NOT_EQUAL, odd, zero)?;
        let tie_up = self.and(halfway, odd)?;
        let up = self.emit(op::LOGICAL_OR, Type::BOOL, &[above, tie_up])?;
        let increment = self.select(Type::U32, up, one, zero)?;
        let rounded = self.iop(op::I_ADD, main, increment)?;
        let carry = self.iop_imm(op::SHIFT_RIGHT_LOGICAL, rounded, 24)?;
        let has_carry = self.icmp(op::I_NOT_EQUAL, carry, zero)?;
        let half = self.iop_imm(op::SHIFT_RIGHT_LOGICAL, rounded, 1)?;
        let rounded = self.select(Type::U32, has_carry, half, rounded)?;
        let exp = self.iop(op::I_ADD, exp, carry)?;
        let hidden = self.u32(0x80_0000)?;
        let normal = self.icmp(op::U_GREATER_THAN_EQUAL, rounded, hidden)?;
        let packed_exp = self.select(Type::U32, normal, exp, zero)?;
        let packed_exp = self.iop_imm(op::SHIFT_LEFT_LOGICAL, packed_exp, 23)?;
        let fraction = self.iop_imm(op::BITWISE_AND, rounded, 0x7F_FFFF)?;
        let bits = self.iop(op::BITWISE_OR, packed_exp, fraction)?;
        let limit = self.u32(255)?;
        let overflow = self.icmp(op::S_GREATER_THAN_EQUAL, exp, limit)?;
        let infinity = self.u32(0x7F80_0000)?;
        let bits = self.select(Type::U32, overflow, infinity, bits)?;
        self.iop(op::BITWISE_OR, bits, sign)
    }

    fn add_float_bits(&mut self, a: u32, b: u32) -> Result<u32, Error> {
        let am = self.iop_imm(op::BITWISE_AND, a, 0x7FFF_FFFF)?;
        let bm = self.iop_imm(op::BITWISE_AND, b, 0x7FFF_FFFF)?;
        let a_big = self.icmp(op::U_GREATER_THAN_EQUAL, am, bm)?;
        let big = self.select(Type::U32, a_big, a, b)?;
        let small = self.select(Type::U32, a_big, b, a)?;
        let (large_sig, large_exp) = self.float_parts(big)?;
        let (small_sig, small_exp) = self.float_parts(small)?;
        let distance = self.iop(op::I_SUB, large_exp, small_exp)?;
        let large_sig = self.iop_imm(op::SHIFT_LEFT_LOGICAL, large_sig, 3)?;
        let small_sig = self.iop_imm(op::SHIFT_LEFT_LOGICAL, small_sig, 3)?;
        let small_sig = self.right_jam(Type::U32, small_sig, distance)?;
        // Deep cancellation requires exponent distance <= 1, for which the
        // alignment is exact (the three appended bits are zero). With a larger
        // distance, cancellation can shift left at most one place: guard/round/
        // sticky still distinguish a tie from either side after subtraction.
        let different = self.iop(op::BITWISE_XOR, a, b)?;
        let different = self.iop_imm(op::SHIFT_RIGHT_LOGICAL, different, 31)?;
        let zero = self.u32(0)?;
        let opposite = self.icmp(op::I_NOT_EQUAL, different, zero)?;
        let sum = self.iop(op::I_ADD, large_sig, small_sig)?;
        let difference = self.iop(op::I_SUB, large_sig, small_sig)?;
        let sig = self.select(Type::U32, opposite, difference, sum)?;
        let msb = self.msb32(sig)?;
        let target = self.u32(26)?;
        let right = self.icmp(op::U_GREATER_THAN, msb, target)?;
        let rshift = self.iop(op::I_SUB, msb, target)?;
        let rshift = self.select(Type::U32, right, rshift, zero)?;
        let lshift = self.iop(op::I_SUB, target, msb)?;
        let lshift = self.select(Type::U32, right, zero, lshift)?;
        let shifted_right = self.right_jam(Type::U32, sig, rshift)?;
        let shifted_left = self.iop(op::SHIFT_LEFT_LOGICAL, sig, lshift)?;
        let sig = self.select(Type::U32, right, shifted_right, shifted_left)?;
        let exp = self.iop(op::I_ADD, large_exp, msb)?;
        let exp = self.iop(op::I_SUB, exp, target)?;
        let sign = self.iop_imm(op::BITWISE_AND, big, 0x8000_0000)?;
        let nonzero = self.icmp(op::I_NOT_EQUAL, sig, zero)?;
        // Exact opposite-sign cancellation is +0; -0 + -0 remains -0.
        let same_sign = self.emit(op::LOGICAL_NOT, Type::BOOL, &[opposite])?;
        let keep_sign = self.emit(op::LOGICAL_OR, Type::BOOL, &[nonzero, same_sign])?;
        let sign = self.select(Type::U32, keep_sign, sign, zero)?;
        self.round_float(sig, exp, sign)
    }

    fn mul_float_bits(&mut self, a: u32, b: u32) -> Result<u32, Error> {
        let (sa, ea) = self.float_parts(a)?;
        let (sb, eb) = self.float_parts(b)?;
        let sa = self.emit(op::U_CONVERT, Type::U64, &[sa])?;
        let sb = self.emit(op::U_CONVERT, Type::U64, &[sb])?;
        let product = self.emit(op::I_MUL, Type::U64, &[sa, sb])?;
        let msb = self.msb64(product)?;
        let target = self.u32(26)?;
        let shift = self.iop(op::I_SUB, target, msb)?;
        let sig = self.scale_jam(product, shift)?;
        let sig = self.emit(op::U_CONVERT, Type::U32, &[sig])?;
        let exp = self.iop(op::I_ADD, ea, eb)?;
        let exp = self.iop(op::I_ADD, exp, msb)?;
        let exp = self.iop_imm(op::I_SUB, exp, 127 + 46)?;
        let sign = self.iop(op::BITWISE_XOR, a, b)?;
        let sign = self.iop_imm(op::BITWISE_AND, sign, 0x8000_0000)?;
        self.round_float(sig, exp, sign)
    }

    /// Most significant bit of a u64, zero's index being zero.
    fn msb64(&mut self, x: u32) -> Result<u32, Error> {
        let shift32 = self.u32(32)?;
        let high = self.emit(op::SHIFT_RIGHT_LOGICAL, Type::U64, &[x, shift32])?;
        let high = self.emit(op::U_CONVERT, Type::U32, &[high])?;
        let low = self.emit(op::U_CONVERT, Type::U32, &[x])?;
        let high_msb = self.msb32(high)?;
        let high_msb = self.iop_imm(op::I_ADD, high_msb, 32)?;
        let low_msb = self.msb32(low)?;
        let zero = self.u32(0)?;
        let has_high = self.icmp(op::I_NOT_EQUAL, high, zero)?;
        self.select(Type::U32, has_high, high_msb, low_msb)
    }

    /// `x` (u64) scaled by 2^`distance` (a signed u32): a left shift, or a
    /// right shift that jams the bits it drops. The caller bounds a left
    /// shift of a nonzero `x` so that no bit leaves the word; a zero may get
    /// any distance, and the shift is clamped below the width, which SPIR-V
    /// requires even on a discarded select arm.
    fn scale_jam(&mut self, x: u32, distance: u32) -> Result<u32, Error> {
        let zero = self.u32(0)?;
        let left = self.icmp(op::S_GREATER_THAN_EQUAL, distance, zero)?;
        let limit = self.u32(63)?;
        let far = self.icmp(op::S_GREATER_THAN, distance, limit)?;
        let distance_left = self.select(Type::U32, far, limit, distance)?;
        let shift_left = self.select(Type::U32, left, distance_left, zero)?;
        let shifted = self.emit(op::SHIFT_LEFT_LOGICAL, Type::U64, &[x, shift_left])?;
        let right = self.emit(op::S_NEGATE, Type::U32, &[distance])?;
        let right = self.select(Type::U32, left, zero, right)?;
        let jammed = self.right_jam(Type::U64, x, right)?;
        self.select(Type::U64, left, shifted, jammed)
    }

    /// The f32 `a * b + c` on the bits, rounded once to nearest even. The
    /// exact 48-bit product and the addend are placed in a 64-bit word with
    /// the larger magnitude's leading bit at 62; the smaller is jammed only
    /// when it lies below bit 47, where the sum keeps its leading bit within
    /// one place of 62, so the sticky bit stays below the rounding bits.
    pub(super) fn fma_float_bits(&mut self, a: u32, b: u32, c: u32) -> Result<u32, Error> {
        let u = Type::U32;
        let zero = self.u32(0)?;
        let (sa, ea) = self.float_parts(a)?;
        let (sb, eb) = self.float_parts(b)?;
        let (sc, ec) = self.float_parts(c)?;
        let sa = self.emit(op::U_CONVERT, Type::U64, &[sa])?;
        let sb = self.emit(op::U_CONVERT, Type::U64, &[sb])?;
        let product = self.emit(op::I_MUL, Type::U64, &[sa, sb])?;
        let addend = self.emit(op::U_CONVERT, Type::U64, &[sc])?;
        // The product is product * 2^(pe-150) and the addend sc * 2^(ec-150).
        let pe = self.iop(op::I_ADD, ea, eb)?;
        let pe = self.iop_imm(op::I_SUB, pe, 150)?;
        let zero64 = self.constant(Type::U64, 0)?;
        let product_zero = self.icmp(op::I_EQUAL, product, zero64)?;
        let addend_zero = self.icmp(op::I_EQUAL, sc, zero)?;
        // Each operand's leading-bit exponent; the larger is the window's.
        let product_msb = self.msb64(product)?;
        let product_top = self.iop(op::I_ADD, pe, product_msb)?;
        let addend_msb = self.msb32(sc)?;
        let addend_top = self.iop(op::I_ADD, ec, addend_msb)?;
        let product_above = self.icmp(op::S_GREATER_THAN, product_top, addend_top)?;
        let product_leads = self.emit(op::LOGICAL_OR, Type::BOOL, &[product_above, addend_zero])?;
        let not_zero = self.emit(op::LOGICAL_NOT, Type::BOOL, &[product_zero])?;
        let product_leads = self.and(product_leads, not_zero)?;
        let top = self.select(u, product_leads, product_top, addend_top)?;
        // Scale each so that weight 2^(top-150) is bit 62.
        let base = self.iop_imm(op::I_SUB, top, 62)?;
        let product_shift = self.iop(op::I_SUB, pe, base)?;
        let x = self.scale_jam(product, product_shift)?;
        let addend_shift = self.iop(op::I_SUB, ec, base)?;
        let y = self.scale_jam(addend, addend_shift)?;
        let sign_p = self.iop(op::BITWISE_XOR, a, b)?;
        let sign_p = self.iop_imm(op::BITWISE_AND, sign_p, 0x8000_0000)?;
        let sign_c = self.iop_imm(op::BITWISE_AND, c, 0x8000_0000)?;
        let opposite = self.icmp(op::I_NOT_EQUAL, sign_p, sign_c)?;
        let sum = self.emit(op::I_ADD, Type::U64, &[x, y])?;
        let x_larger = self.icmp(op::U_GREATER_THAN_EQUAL, x, y)?;
        let x_minus = self.emit(op::I_SUB, Type::U64, &[x, y])?;
        let y_minus = self.emit(op::I_SUB, Type::U64, &[y, x])?;
        let difference = self.select(Type::U64, x_larger, x_minus, y_minus)?;
        let z = self.select(Type::U64, opposite, difference, sum)?;
        let larger_sign = self.select(u, x_larger, sign_p, sign_c)?;
        let sign = self.select(u, opposite, larger_sign, sign_p)?;
        // Leading bit to 26, as round_float takes it: z * 2^(top-212) is
        // sig * 2^(e-153) with e = msb + top - 85.
        let msb = self.msb64(z)?;
        let shift = self.u32(26)?;
        let shift = self.iop(op::I_SUB, shift, msb)?;
        let sig = self.scale_jam(z, shift)?;
        let sig = self.emit(op::U_CONVERT, u, &[sig])?;
        let exp = self.iop(op::I_ADD, msb, top)?;
        let exp = self.iop_imm(op::I_SUB, exp, 85)?;
        let rounded = self.round_float(sig, exp, sign)?;
        // An exact zero: -0 only for two negative zeros, else +0.
        let z_zero = self.icmp(op::I_EQUAL, z, zero64)?;
        let both_zero = self.and(product_zero, addend_zero)?;
        let zero_sign = self.iop(op::BITWISE_AND, sign_p, sign_c)?;
        let zero_sign = self.select(u, both_zero, zero_sign, zero)?;
        let finite = self.select(u, z_zero, zero_sign, rounded)?;
        // Infinities: an infinite product (or addend) wins; infinity times
        // zero, or infinities of opposite signs, are invalid.
        let inf = self.u32(0x7F80_0000)?;
        let magnitude = |e: &mut Self, x: u32| e.iop_imm(op::BITWISE_AND, x, 0x7FFF_FFFF);
        let (am, bm, cm) = (
            magnitude(self, a)?,
            magnitude(self, b)?,
            magnitude(self, c)?,
        );
        let a_inf = self.icmp(op::I_EQUAL, am, inf)?;
        let b_inf = self.icmp(op::I_EQUAL, bm, inf)?;
        let c_inf = self.icmp(op::I_EQUAL, cm, inf)?;
        let product_inf = self.emit(op::LOGICAL_OR, Type::BOOL, &[a_inf, b_inf])?;
        let a_zero = self.icmp(op::I_EQUAL, am, zero)?;
        let b_zero = self.icmp(op::I_EQUAL, bm, zero)?;
        let inf_zero_a = self.and(a_inf, b_zero)?;
        let inf_zero_b = self.and(b_inf, a_zero)?;
        let inf_times_zero = self.emit(op::LOGICAL_OR, Type::BOOL, &[inf_zero_a, inf_zero_b])?;
        let both_inf = self.and(product_inf, c_inf)?;
        let cancel = self.and(both_inf, opposite)?;
        let invalid = self.emit(op::LOGICAL_OR, Type::BOOL, &[inf_times_zero, cancel])?;
        let product_infinity = self.iop(op::BITWISE_OR, inf, sign_p)?;
        let bits = self.select(u, c_inf, c, finite)?;
        let bits = self.select(u, product_inf, product_infinity, bits)?;
        let canonical = self.u32(0xFFC0_0000)?;
        let bits = self.select(u, invalid, canonical, bits)?;
        // A NaN operand, quieted: a's, then b's, then c's.
        let mut bits = bits;
        for x in [c, b, a] {
            let nan = self.is_nan(x)?;
            let quiet = self.quiet(x)?;
            bits = self.select(u, nan, quiet, bits)?;
        }
        Ok(bits)
    }

    pub(super) fn float_arithmetic(
        &mut self,
        id: u32,
        operation: Op,
        a: u32,
        b: u32,
    ) -> Result<(), Error> {
        let a = self.emit(op::BITCAST, Type::U32, &[a])?;
        let b = self.emit(op::BITCAST, Type::U32, &[b])?;
        let bits = self.float_arithmetic_bits(operation, a, b)?;
        let ty = self.ty(Type::F32)?;
        self.emit_to(op::BITCAST, ty, id, &[bits]);
        Ok(())
    }

    /// [`Self::float_arithmetic`] of the f32 bits `a` and `b` (u32 ids), as
    /// bits.
    pub(super) fn float_arithmetic_bits(
        &mut self,
        operation: Op,
        a: u32,
        mut b: u32,
    ) -> Result<u32, Error> {
        if operation == Op::FSub {
            b = self.iop_imm(op::BITWISE_XOR, b, 0x8000_0000)?;
        }
        let am = self.iop_imm(op::BITWISE_AND, a, 0x7FFF_FFFF)?;
        let bm = self.iop_imm(op::BITWISE_AND, b, 0x7FFF_FFFF)?;
        let inf = self.u32(0x7F80_0000)?;
        let a_inf = self.icmp(op::I_EQUAL, am, inf)?;
        let b_inf = self.icmp(op::I_EQUAL, bm, inf)?;
        let either_inf = self.emit(op::LOGICAL_OR, Type::BOOL, &[a_inf, b_inf])?;
        let signs = self.iop(op::BITWISE_XOR, a, b)?;
        let sign = self.iop_imm(op::BITWISE_AND, signs, 0x8000_0000)?;
        let zero = self.u32(0)?;
        let (finite, infinity, invalid) = if operation == Op::FMul {
            let finite = self.mul_float_bits(a, b)?;
            let infinity = self.iop(op::BITWISE_OR, inf, sign)?;
            let az = self.icmp(op::I_EQUAL, am, zero)?;
            let bz = self.icmp(op::I_EQUAL, bm, zero)?;
            let first = self.and(a_inf, bz)?;
            let second = self.and(b_inf, az)?;
            let invalid = self.emit(op::LOGICAL_OR, Type::BOOL, &[first, second])?;
            (finite, infinity, invalid)
        } else {
            let finite = self.add_float_bits(a, b)?;
            let infinity = self.select(Type::U32, a_inf, a, b)?;
            let both_inf = self.and(a_inf, b_inf)?;
            let opposite = self.icmp(op::I_NOT_EQUAL, sign, zero)?;
            let invalid = self.and(both_inf, opposite)?;
            (finite, infinity, invalid)
        };
        let bits = self.select(Type::U32, either_inf, infinity, finite)?;
        let nan = self.u32(0xFFC0_0000)?;
        let bits = self.select(Type::U32, invalid, nan, bits)?;
        // Raw SSA requires a NaN result for a NaN input. Guest payload order and
        // IEEE_MODE quieting are explicitly selected by the translator afterward.
        let a_nan = self.is_nan(a)?;
        let b_nan = self.is_nan(b)?;
        let aq = self.quiet(a)?;
        let bq = self.quiet(b)?;
        let bits = self.select(Type::U32, b_nan, bq, bits)?;
        self.select(Type::U32, a_nan, aq, bits)
    }
}
