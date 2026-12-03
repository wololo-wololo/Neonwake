// SPDX-License-Identifier: GPL-2.0-only

//! Pixel LDS as per-lane private slots (#8 WP4c).
//!
//! A pixel program may offload VGPRs to LDS with `ds_write_addtid_b32` /
//! `ds_read_addtid_b32`: lane `i` of the guest wave accesses the dword at
//! `K + 4i`, where `K` is `M0[15:0]` plus the instruction offset, so each
//! lane stores and reloads its own value. Under `QuadWave` a quad is its own
//! guest wave and has no workgroup memory to share with the other quads of
//! the guest wave, so each key becomes one private dword per invocation.
//!
//! That is exact only when no lane of the guest wave could read another
//! lane's dword: every LDS access of the function must be a one-dword
//! load or store at `K + 4 * LaneId` with a constant `K`, and two different
//! keys must be at least `4 * wave_size` bytes apart, so that the ranges the
//! whole guest wave touches never overlap. Every key must also be stored
//! somewhere: a slot starts at zero, which a key only loaded would read in
//! place of whatever the guest's LDS holds. That does not prove a store
//! precedes each load; the guest programs that use `addtid` store first.
//! Anything else is rejected with [`super::Error::LaneSlots`] and the reason.
//!
//! The 64 KiB bound is the address space. The pixel program's own LDS
//! allocation is not known here, so a key past a smaller allocation keeps
//! its values where the guest would drop the write.

use crate::hash::HashMap;
use crate::ssa::{Access, Function, Op, Value};

/// Bytes of LDS a guest workgroup can address.
const LDS_BYTES: u64 = 64 * 1024;

/// The private slot of each LDS access of a pixel function.
#[derive(Debug, Default)]
pub(super) struct LaneSlots {
    /// Slot index of each `LdsLoad` / `LdsStore`.
    pub(super) slot: HashMap<Value, usize>,
    /// Distinct keys (`K`), in slot order.
    pub(super) keys: Vec<u32>,
}

/// How many operations deep an address may be. Translated addresses are a
/// few operations deep; the bound keeps the recursion shallow.
const DEPTH: u32 = 16;

/// `(value, remaining depth)` to its affine form, so that a value shared by
/// several addresses, or twice by one, is walked once per depth.
type Memo = HashMap<(Value, u32), Option<(u32, u32)>>;

/// `value` as `constant + lanes * LaneId` (mod 2^32), when it is built from
/// constants and `LaneId` by additions, multiplications and left shifts by
/// constants, and ANDs of constants (an unoptimised `M0 & 0xFFFF`).
fn affine(f: &Function, value: Value, depth: u32, memo: &mut Memo) -> Option<(u32, u32)> {
    if depth == 0 {
        return None;
    }
    if let Some(c) = f.as_const(value) {
        return Some((c as u32, 0));
    }
    if let Some(&known) = memo.get(&(value, depth)) {
        return known;
    }
    let args = f.args(value);
    let mut next = |k: usize| affine(f, args[k], depth - 1, memo);
    let result = match f.op(value) {
        Op::LaneId => Some((0, 1)),
        Op::IAdd => next(0)
            .zip(next(1))
            .map(|((a, x), (b, y))| (a.wrapping_add(b), x.wrapping_add(y))),
        Op::IMul => next(0)
            .zip(next(1))
            .and_then(|((a, x), (b, y))| match (x, y) {
                (0, _) => Some((a.wrapping_mul(b), a.wrapping_mul(y))),
                (_, 0) => Some((a.wrapping_mul(b), x.wrapping_mul(b))),
                _ => None,
            }),
        Op::And => next(0)
            .zip(next(1))
            .and_then(|((a, x), (b, y))| (x == 0 && y == 0).then_some((a & b, 0))),
        Op::Shl => {
            let shift = f.as_const(args[1]).map(|s| s as u32);
            next(0)
                .zip(shift)
                .and_then(|((a, x), s)| (s < 32).then(|| (a << s, x << s)))
        }
        _ => None,
    };
    memo.insert((value, depth), result);
    result
}

/// Plans the slots of every LDS access of `f`, a pixel function, in
/// O(v + k log k) for v values and k distinct keys: each (value, depth) of
/// an address is walked once, for at most [`DEPTH`] depths.
pub(super) fn plan(f: &Function) -> Result<LaneSlots, &'static str> {
    let mut slots = LaneSlots::default();
    let mut index: HashMap<u32, usize> = HashMap::default();
    let mut memo = Memo::default();
    // Whether each slot is stored somewhere.
    let mut stored: Vec<bool> = Vec::new();
    for &block in &f.order {
        for &v in &f.block(block).insts {
            match f.op(v) {
                Op::LdsLoad { access } | Op::LdsStore { access } => {
                    if access != Access::Dwords(1) {
                        return Err("a pixel LDS access other than one dword");
                    }
                    let (key, lanes) = affine(f, f.args(v)[0], DEPTH, &mut memo)
                        .ok_or("a pixel LDS address that is not a constant plus a lane term")?;
                    if lanes != 4 {
                        return Err("a pixel LDS address that is not 4 bytes per lane");
                    }
                    let next = index.len();
                    let slot = *index.entry(key).or_insert(next);
                    if slot == next {
                        slots.keys.push(key);
                        stored.push(false);
                    }
                    stored[slot] |= matches!(f.op(v), Op::LdsStore { .. });
                    slots.slot.insert(v, slot);
                }
                Op::LdsAtomic { .. } | Op::LdsAppend { .. } | Op::Barrier => {
                    return Err("pixel LDS other than per-lane loads and stores");
                }
                _ => {}
            }
        }
    }
    let span = 4 * u64::from(f.wave_size);
    let mut sorted = slots.keys.clone();
    sorted.sort_unstable();
    if sorted.windows(2).any(|w| u64::from(w[1] - w[0]) < span) {
        return Err("pixel LDS keys closer than one wave of dwords");
    }
    if sorted
        .last()
        .is_some_and(|&k| u64::from(k) + span > LDS_BYTES)
    {
        return Err("pixel LDS slot past 64 KiB");
    }
    // A key only loaded reads LDS the program never wrote: undefined on the
    // guest (or data the hardware placed there), not this slot's zero.
    if stored.contains(&false) {
        return Err("a pixel LDS key loaded but never stored");
    }
    Ok(slots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssa::{Block, Stage, Type};

    /// A pixel function whose LDS address is `key_of(f)` plus `stride *
    /// LaneId`, stored to when `store`, then loaded.
    fn function(
        store: bool,
        stride: u32,
        key_of: impl Fn(&mut Function, Block) -> Value,
    ) -> Function {
        let mut f = Function::new(64, Stage::Pixel, 0);
        let entry = f.new_block();
        f.entry = entry;
        f.order = vec![entry];
        let key = key_of(&mut f, entry);
        let lane = f.append(entry, Op::LaneId, Type::U32, vec![]);
        let stride = f.const_u32(stride);
        let offset = f.append(entry, Op::IMul, Type::U32, vec![lane, stride]);
        let address = f.append(entry, Op::IAdd, Type::U32, vec![key, offset]);
        if store {
            let (data, exec) = (f.const_u32(7), f.constant(Type::BOOL, 1));
            let access = Access::Dwords(1);
            f.append(
                entry,
                Op::LdsStore { access },
                Type::VOID,
                vec![address, data, exec],
            );
        }
        let access = Access::Dwords(1);
        f.append(entry, Op::LdsLoad { access }, Type::U32, vec![address]);
        f
    }

    #[test]
    fn an_unoptimised_m0_mask_is_a_key() {
        let f = function(true, 4, |f, b| {
            let m0 = f.const_u32(0x1_0040);
            let mask = f.const_u32(0xFFFF);
            f.append(b, Op::And, Type::U32, vec![m0, mask])
        });
        assert_eq!(plan(&f).unwrap().keys, [0x40]);
    }

    #[test]
    fn other_lane_strides_are_rejected() {
        for stride in [0, 2, 8] {
            let f = function(true, stride, |f, _| f.const_u32(0x40));
            assert_eq!(
                plan(&f).unwrap_err(),
                "a pixel LDS address that is not 4 bytes per lane"
            );
        }
    }

    #[test]
    fn lds_atomics_and_barriers_are_rejected() {
        // Also refused earlier by the stage check; the plan does not rely on it.
        for op in [
            Op::LdsAtomic {
                op: crate::ssa::AtomicOp::Add,
            },
            Op::Barrier,
        ] {
            let mut f = function(true, 4, |f, _| f.const_u32(0x40));
            let entry = f.entry;
            let load = *f.block(entry).insts.last().unwrap();
            let address = f.args(load)[0];
            let args = match op {
                Op::Barrier => vec![],
                _ => {
                    let (data, exec) = (f.const_u32(1), f.constant(Type::BOOL, 1));
                    vec![address, data, exec]
                }
            };
            f.append(entry, op, Type::U32, args);
            assert_eq!(
                plan(&f).unwrap_err(),
                "pixel LDS other than per-lane loads and stores"
            );
        }
    }

    #[test]
    fn either_multiply_operand_may_be_the_lane() {
        let mut f = function(true, 4, |f, _| f.const_u32(0x40));
        let entry = f.entry;
        let multiply = f.block(entry).insts.iter().copied();
        let multiply = multiply
            .filter(|&v| f.op(v) == Op::IMul)
            .collect::<Vec<_>>();
        f.value_mut(multiply[0]).args.swap(0, 1);
        assert_eq!(plan(&f).unwrap().keys, [0x40]);
    }

    #[test]
    fn a_key_only_loaded_is_rejected() {
        let f = function(false, 4, |f, _| f.const_u32(0x40));
        assert_eq!(
            plan(&f).unwrap_err(),
            "a pixel LDS key loaded but never stored"
        );
    }

    #[test]
    fn shared_subexpressions_are_walked_once_per_depth() {
        // key = 1 << 13 built as x + x thirteen times: 2^13 paths through
        // the DAG, but at most one memo entry per (value, depth).
        let f = function(true, 4, |f, b| {
            let (one, zero) = (f.const_u32(1), f.const_u32(0));
            let mut x = f.append(b, Op::Shl, Type::U32, vec![one, zero]);
            for _ in 0..13 {
                x = f.append(b, Op::IAdd, Type::U32, vec![x, x]);
            }
            x
        });
        assert_eq!(plan(&f).unwrap().keys, [1 << 13]);
        let mut memo = Memo::default();
        let load = *f.block(f.entry).insts.last().unwrap();
        assert_eq!(
            affine(&f, f.args(load)[0], DEPTH, &mut memo),
            Some((1 << 13, 4))
        );
        assert!(
            memo.len() <= f.values.len() * DEPTH as usize,
            "{}",
            memo.len()
        );
    }
}
