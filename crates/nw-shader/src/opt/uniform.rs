// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! Uniformity: values equal in every invocation of the wave. Control flow
//! is always uniform in this IR, so a phi of uniform values is uniform.

use crate::ssa::*;

/// A source of a value that differs per invocation, whatever its operands.
fn source_varying(op: Op) -> bool {
    match op {
        Op::LaneId | Op::Shuffle | Op::InverseBallot | Op::InterpParam { .. } => true,
        Op::SystemValue(s) => match s {
            SystemValue::WorkgroupId(_)
            | SystemValue::SubgroupId
            | SystemValue::Custom(_)
            | SystemValue::GsTgInfo
            | SystemValue::MergedWaveInfo => false,
            // An SGPR is the wave's; a VGPR the lane's.
            SystemValue::Unprovided(reg) => reg >= 256,
            _ => true,
        },
        Op::BufferLoad { .. }
        | Op::BufferAtomic { .. }
        | Op::GlobalLoad { .. }
        | Op::GlobalAtomic { .. }
        | Op::ScratchLoad { .. }
        | Op::LdsLoad { .. }
        | Op::LdsAtomic { .. }
        | Op::Image(_) => true,
        // A hardware traversal's candidates differ per invocation (its
        // lookup is the wave's).
        Op::RtQuery(r) => matches!(r, RtOp::Get { .. }),
        _ => false,
    }
}

/// A value the same in every invocation, whatever its operands.
fn always_uniform(op: Op) -> bool {
    matches!(
        op,
        Op::Ballot | Op::ReadLane | Op::LdsAppend { .. } | Op::GdsAppend { .. }
    )
}

/// Per value: true when the value is the same in every invocation.
///
/// The greatest fixed point: every value starts uniform, and a placed value
/// that is varying makes its users varying through a worklist (as
/// `denorm::never_denormal` does), so each use is followed once. Values that
/// are always uniform stay uniform, whatever their operands.
pub fn uniform_values(func: &Function) -> Vec<bool> {
    let n = func.values.len();
    let mut uniform = vec![true; n];
    let users = super::placed_users(func);
    let mut work = Vec::new();
    for &b in &func.order {
        for &v in &func.block(b).insts {
            if source_varying(func.op(v)) {
                work.push(v);
            }
        }
    }
    while let Some(v) = work.pop() {
        #[cfg(test)]
        tests::STEPS.set(tests::STEPS.get() + 1);
        if !always_uniform(func.op(v)) && std::mem::replace(&mut uniform[v.index()], false) {
            work.extend(users[v.index()].iter().filter(|u| uniform[u.index()]));
        }
    }
    uniform
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// Values [`uniform_values`] has taken from its worklist.
        pub(super) static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// The pass-per-round `uniform_values` this module had before the
    /// worklist: the reference the tests compare against.
    fn uniform_values_rounds(func: &Function) -> Vec<bool> {
        let mut uniform = vec![true; func.values.len()];
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &func.order {
                for &v in &func.block(b).insts {
                    if !uniform[v.index()] {
                        continue;
                    }
                    let d = func.value(v);
                    let u = if always_uniform(d.op) {
                        true
                    } else if source_varying(d.op) {
                        false
                    } else {
                        d.args.iter().all(|a| uniform[a.index()])
                    };
                    if !u {
                        uniform[v.index()] = false;
                        changed = true;
                    }
                }
            }
        }
        uniform
    }

    /// Random blocks (some outside `order`) of sources, uniform
    /// operations, ballots and phis whose operands are any values,
    /// before or after them: cycles, shared operands and chains.
    fn random_function(seed: u64) -> Function {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % m.max(1)
        };
        let mut f = Function::new(64, Stage::Compute, 0);
        let blocks: Vec<Block> = (0..1 + next(6)).map(|_| f.new_block()).collect();
        f.entry = blocks[0];
        f.order = blocks.iter().copied().filter(|_| next(8) != 0).collect();
        let mut values = vec![f.const_u32(1), f.undef(Type::U32)];
        let mut fill = Vec::new();
        for &b in &blocks {
            for _ in 0..next(12) {
                let op = match next(12) {
                    0 => Op::LaneId,
                    1 => Op::UserData(0),
                    2 => Op::Ballot,
                    3 => Op::ReadLane,
                    4 => Op::SystemValue(SystemValue::SubgroupId),
                    5..=7 => Op::Phi,
                    _ => Op::IAdd,
                };
                let v = f.append(b, op, Type::U32, Vec::new());
                values.push(v);
                fill.push((v, next(4) as usize));
            }
        }
        for (v, arity) in fill {
            f.values[v.index()].args = (0..arity)
                .map(|_| values[next(values.len() as u64) as usize])
                .collect();
        }
        f
    }

    #[test]
    fn worklist_matches_rounds() {
        let (mut uniform, mut varying) = (0, 0);
        for seed in 0..20_000 {
            let f = random_function(seed);
            let u = uniform_values(&f);
            assert_eq!(u, uniform_values_rounds(&f), "seed {seed}");
            varying += u.iter().filter(|&&u| !u).count();
            uniform += u.iter().filter(|&&u| u).count();
        }
        assert!(uniform > 50_000 && varying > 50_000, "{uniform} {varying}");
        assert!(uniform_values(&Function::new(64, Stage::Compute, 0)).is_empty());
    }

    /// A chain of n phis where phi i takes phi i+1, against block order,
    /// and the last takes the lane id: the rounds took a pass per phi.
    #[test]
    fn chain_against_order_is_linear() {
        let n = 20_000;
        let mut f = Function::new(64, Stage::Compute, 0);
        let blocks: Vec<Block> = (0..n + 1).map(|_| f.new_block()).collect();
        f.entry = blocks[0];
        f.order = blocks.clone();
        let phis: Vec<Value> = blocks[..n]
            .iter()
            .map(|&b| f.append(b, Op::Phi, Type::U32, Vec::new()))
            .collect();
        let lane = f.append(blocks[n], Op::LaneId, Type::U32, Vec::new());
        for i in 0..n {
            let next = phis.get(i + 1).copied().unwrap_or(lane);
            f.values[phis[i].index()].args = vec![phis[i], next];
        }
        STEPS.set(0);
        let u = uniform_values(&f);
        assert!(phis.iter().all(|p| !u[p.index()]));
        // The rounds made n + 1 passes over the n + 1 values.
        let steps = STEPS.get();
        assert!(steps <= 3 * (n + 1), "{steps} steps");
    }
}
