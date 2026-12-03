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
//! whole guest wave touches never overlap. Anything else is rejected with
//! [`super::Error::LaneSlots`] and the reason.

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

/// `value` as `constant + lanes * LaneId` (mod 2^32), when it is built from
/// constants and `LaneId` by additions, multiplications and left shifts by
/// constants. Depth-bounded: translated addresses are a few operations deep.
fn affine(f: &Function, value: Value, depth: u32) -> Option<(u32, u32)> {
    if depth == 0 {
        return None;
    }
    if let Some(c) = f.as_const(value) {
        return Some((c as u32, 0));
    }
    let args = f.args(value);
    let next = |k: usize| affine(f, args[k], depth - 1);
    match f.op(value) {
        Op::LaneId => Some((0, 1)),
        Op::IAdd => {
            let ((a, x), (b, y)) = (next(0)?, next(1)?);
            Some((a.wrapping_add(b), x.wrapping_add(y)))
        }
        Op::IMul => {
            let ((a, x), (b, y)) = (next(0)?, next(1)?);
            match (x, y) {
                (0, _) => Some((a.wrapping_mul(b), a.wrapping_mul(y))),
                (_, 0) => Some((a.wrapping_mul(b), x.wrapping_mul(b))),
                _ => None,
            }
        }
        Op::Shl => {
            let (a, x) = next(0)?;
            let shift = f.as_const(args[1])? as u32;
            (shift < 32).then(|| (a << shift, x << shift))
        }
        _ => None,
    }
}

/// Plans the slots of every LDS access of `f`, a pixel function, in
/// O(v + k log k) for v values and k distinct keys.
pub(super) fn plan(f: &Function) -> Result<LaneSlots, &'static str> {
    let mut slots = LaneSlots::default();
    let mut index: HashMap<u32, usize> = HashMap::default();
    for &block in &f.order {
        for &v in &f.block(block).insts {
            match f.op(v) {
                Op::LdsLoad { access } | Op::LdsStore { access } => {
                    if access != Access::Dwords(1) {
                        return Err("a pixel LDS access other than one dword");
                    }
                    let (key, lanes) = affine(f, f.args(v)[0], 16)
                        .ok_or("a pixel LDS address that is not a constant plus a lane term")?;
                    if lanes != 4 {
                        return Err("a pixel LDS address that is not 4 bytes per lane");
                    }
                    let next = index.len();
                    let slot = *index.entry(key).or_insert(next);
                    if slot == next {
                        slots.keys.push(key);
                    }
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
    Ok(slots)
}
