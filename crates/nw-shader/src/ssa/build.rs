// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! SSA construction: turns the register-level IR (GetReg / SetReg) into SSA
//! with phis (Cytron et al. phi placement on iterated dominance frontiers,
//! semi-pruned to registers live across blocks, then renaming over the
//! dominator tree). Registers read before any write become `undef`.

use super::func::*;
use super::op::*;
use crate::cfg::dom;
use crate::hash::{HashMap, HashSet};

/// Successor lists indexed by block index (only blocks in `order`).
pub fn block_successors(func: &Function) -> Vec<Vec<usize>> {
    let mut succs = vec![Vec::new(); func.blocks.len()];
    for &b in &func.order {
        succs[b.index()] = func
            .block(b)
            .term
            .successors()
            .iter()
            .map(|s| s.index())
            .collect();
    }
    succs
}

/// The function would go over the limit given to [`construct_ssa_with`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge;

/// Construct SSA form. `preds` must be up to date; `initial` gives the value
/// of a register read before any write. Fails, leaving `func` unusable, if
/// its values and the operands of the new phis would add up to more than
/// `limit`.
pub fn construct_ssa_with(
    func: &mut Function,
    initial: &dyn Fn(&mut Function, Reg) -> Value,
    limit: usize,
) -> Result<(), TooLarge> {
    let n = func.blocks.len();
    let succs = block_successors(func);
    let entry = func.entry.index();
    let idom = dom::dominators(&succs, entry);
    let df = dom::dominance_frontiers(&succs, &idom);
    let children = dom::dominator_children(&idom);

    // Global registers and definition sites.
    let mut globals: HashSet<Reg> = HashSet::default();
    let mut def_blocks: HashMap<Reg, Vec<usize>> = HashMap::default();
    for &b in &func.order {
        let mut killed: HashSet<Reg> = HashSet::default();
        for &v in &func.block(b).insts {
            match func.op(v) {
                Op::GetReg(r) if !killed.contains(&r) => {
                    globals.insert(r);
                }
                Op::SetReg(r) => {
                    killed.insert(r);
                    let list = def_blocks.entry(r).or_default();
                    if list.last() != Some(&b.index()) {
                        list.push(b.index());
                    }
                }
                _ => {}
            }
        }
    }

    // Phi placement.
    let mut phi_reg: HashMap<Value, Reg> = HashMap::default();
    let mut block_phis: Vec<Vec<Value>> = vec![Vec::new(); n];
    let mut operands = 0;
    if func.values.len() > limit {
        return Err(TooLarge);
    }
    let mut regs: Vec<Reg> = globals.iter().copied().collect();
    regs.sort();
    for r in regs {
        let Some(defs) = def_blocks.get(&r) else {
            continue;
        };
        let mut has_phi = vec![false; n];
        let mut work: Vec<usize> = defs.clone();
        let mut in_work = vec![false; n];
        for &d in defs {
            in_work[d] = true;
        }
        while let Some(x) = work.pop() {
            for &y in &df[x] {
                if has_phi[y] {
                    continue;
                }
                has_phi[y] = true;
                let npreds = func.blocks[y].preds.len();
                operands += npreds;
                if func.values.len() + operands >= limit {
                    return Err(TooLarge);
                }
                let undef = func.undef(r.ty());
                let phi = func.new_value(Op::Phi, r.ty(), vec![undef; npreds]);
                func.values[phi.index()].block = Some(Block(y as u32));
                phi_reg.insert(phi, r);
                block_phis[y].push(phi);
                if !in_work[y] {
                    in_work[y] = true;
                    work.push(y);
                }
            }
        }
    }
    for (b, phis) in block_phis.iter().enumerate() {
        if !phis.is_empty() {
            let mut insts = phis.clone();
            insts.extend(func.blocks[b].insts.iter().copied());
            func.blocks[b].insts = insts;
        }
    }

    // Renaming.
    let mut stacks: HashMap<Reg, Vec<Value>> = HashMap::default();
    let mut replace: HashMap<Value, Value> = HashMap::default();
    let mut dead = vec![false; func.values.len()];
    enum Visit {
        Enter(usize),
        Exit(Vec<Reg>),
    }
    let mut work = vec![Visit::Enter(entry)];
    while let Some(item) = work.pop() {
        match item {
            Visit::Exit(pushed) => {
                for r in pushed {
                    stacks.get_mut(&r).unwrap().pop();
                }
            }
            Visit::Enter(b) => {
                let mut pushed = Vec::new();
                let insts = func.blocks[b].insts.clone();
                for v in insts {
                    match func.op(v) {
                        Op::Phi => {
                            if let Some(&r) = phi_reg.get(&v) {
                                stacks.entry(r).or_default().push(v);
                                pushed.push(r);
                            }
                        }
                        Op::GetReg(r) => {
                            let cur = match stacks.get(&r).and_then(|s| s.last()) {
                                Some(&c) => c,
                                None => initial(func, r),
                            };
                            replace.insert(v, cur);
                            dead[v.index()] = true;
                        }
                        Op::SetReg(r) => {
                            let mut a = func.args(v)[0];
                            while let Some(&n) = replace.get(&a) {
                                a = n;
                            }
                            stacks.entry(r).or_default().push(a);
                            pushed.push(r);
                            dead[v.index()] = true;
                        }
                        _ => {}
                    }
                }
                for s in succs[b].clone() {
                    let pred_index = func.blocks[s]
                        .preds
                        .iter()
                        .position(|p| p.index() == b)
                        .expect("pred list");
                    let phis = block_phis[s].clone();
                    for phi in phis {
                        let r = phi_reg[&phi];
                        let cur = match stacks.get(&r).and_then(|st| st.last()) {
                            Some(&c) => c,
                            None => initial(func, r),
                        };
                        func.values[phi.index()].args[pred_index] = cur;
                    }
                }
                work.push(Visit::Exit(pushed));
                for &c in children[b].iter().rev() {
                    work.push(Visit::Enter(c));
                }
            }
        }
    }
    dead.resize(func.values.len(), false);
    func.remove_values(&dead);
    func.replace_uses(&replace);
    remove_trivial_phis(func);
    Ok(())
}

/// Replace phis whose operands (ignoring self references) are one value,
/// until none is left (a phi of only itself becomes undef). Only the
/// leading phis of the blocks in `order` are candidates. Returns the number
/// of phis removed.
///
/// A worklist (Braun et al. 2013): a removed phi joins its replacement's
/// class (union-find with path compression) and only phis that may have
/// become trivial are checked again. Each phi keeps a witness: `same`, and
/// `pos` such that its operands before `pos` are itself or in `same`'s
/// class. Classes only grow, so the witness stays valid and `pos` only
/// moves forward: each operand is passed once. A merge can make a phi
/// trivial only if the phi has operands in both classes, or is the class
/// that grows, so the phis of the smaller users list are checked again
/// (and the lists merged small into large): O(F log F) for F operands.
pub fn remove_trivial_phis(func: &mut Function) -> usize {
    let mut phis: Vec<Value> = Vec::new();
    for &b in &func.order {
        let insts = &func.block(b).insts;
        phis.extend(insts.iter().take_while(|&&v| func.op(v) == Op::Phi));
    }
    if phis.is_empty() {
        return 0;
    }
    let n = func.values.len();
    let mut parent: Vec<Value> = (0..n as u32).map(Value).collect();
    let mut users: Vec<Vec<Value>> = vec![Vec::new(); n];
    let mut live = vec![false; n];
    let mut same: Vec<Option<Value>> = vec![None; n];
    let mut pos = vec![0usize; n];
    for &p in &phis {
        live[p.index()] = true;
        for &a in func.args(p) {
            users[a.index()].push(p);
        }
    }
    fn find(parent: &mut [Value], v: Value) -> Value {
        let mut root = v;
        while parent[root.index()] != root {
            root = parent[root.index()];
        }
        let mut v = v;
        while v != root {
            v = std::mem::replace(&mut parent[v.index()], root);
        }
        root
    }
    let mut removed = Vec::new();
    let mut work: Vec<Value> = phis.iter().rev().copied().collect();
    while let Some(p) = work.pop() {
        #[cfg(test)]
        tests::STEPS.set(tests::STEPS.get() + 1);
        if !live[p.index()] {
            continue;
        }
        let args = &func.values[p.index()].args;
        let (mut s, mut i) = (same[p.index()], pos[p.index()]);
        while i < args.len() {
            #[cfg(test)]
            tests::STEPS.set(tests::STEPS.get() + 1);
            let a = find(&mut parent, args[i]);
            if a != p {
                match s.map(|x| find(&mut parent, x)) {
                    Some(x) if x != p && x != a => break,
                    Some(x) if x == a => {}
                    _ => s = Some(a),
                }
            }
            i += 1;
        }
        (same[p.index()], pos[p.index()]) = (s, i);
        if i < args.len() {
            continue;
        }
        let r = match s.map(|x| find(&mut parent, x)) {
            Some(x) if x != p => x,
            _ => {
                let u = func.undef(func.ty(p));
                if u.index() >= parent.len() {
                    parent.push(u);
                    users.push(Vec::new());
                    live.push(false);
                }
                u
            }
        };
        live[p.index()] = false;
        parent[p.index()] = r;
        removed.push(p);
        let mut moved = std::mem::take(&mut users[p.index()]);
        let into = &mut users[r.index()];
        if moved.len() > into.len() {
            std::mem::swap(&mut moved, into);
        }
        work.extend(moved.iter().copied().filter(|u| live[u.index()]));
        into.append(&mut moved);
        if live[r.index()] {
            work.push(r);
        }
    }
    if removed.is_empty() {
        return 0;
    }
    let mut dead = vec![false; func.values.len()];
    let mut replace: HashMap<Value, Value> = HashMap::default();
    for &p in &removed {
        dead[p.index()] = true;
        replace.insert(p, find(&mut parent, p));
    }
    func.remove_values(&dead);
    func.replace_uses(&replace);
    removed.len()
}

/// The pass-per-round `remove_trivial_phis` this module had before the
/// worklist: the reference the tests compare against.
#[cfg(test)]
fn remove_trivial_phis_rounds(func: &mut Function) -> usize {
    let mut removed = 0;
    loop {
        let mut replace: HashMap<Value, Value> = HashMap::default();
        let mut dead = vec![false; func.values.len()];
        for &b in &func.order {
            for &v in &func.block(b).insts {
                if func.op(v) != Op::Phi {
                    break;
                }
                let mut same: Option<Value> = None;
                let mut trivial = true;
                for &a in func.args(v) {
                    let a = resolve(&replace, a);
                    if a == v || Some(a) == same {
                        continue;
                    }
                    if same.is_some() {
                        trivial = false;
                        break;
                    }
                    same = Some(a);
                }
                if trivial {
                    // A phi of only itself: replaced by undef below.
                    replace.insert(v, same.unwrap_or(v));
                    dead[v.index()] = true;
                }
            }
        }
        let self_only: Vec<Value> = replace
            .iter()
            .filter(|(k, v)| k == v)
            .map(|(k, _)| *k)
            .collect();
        for v in self_only {
            let u = func.undef(func.ty(v));
            replace.insert(v, u);
        }
        if replace.is_empty() {
            return removed;
        }
        removed += replace.len();
        dead.resize(func.values.len(), false);
        func.remove_values(&dead);
        func.replace_uses(&replace);
    }
}

#[cfg(test)]
fn resolve(map: &HashMap<Value, Value>, mut v: Value) -> Value {
    while let Some(&n) = map.get(&v) {
        if n == v {
            break;
        }
        v = n;
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssa::{Stage, Type};

    thread_local! {
        /// Worklist entries and operands [`remove_trivial_phis`] has looked at.
        pub(super) static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn steps(f: &mut Function) -> (usize, usize) {
        STEPS.set(0);
        let removed = remove_trivial_phis(f);
        (removed, STEPS.get())
    }

    /// Everything the pass can change, with the undefs it may create named
    /// by their type (their numbers depend on when they were created).
    fn canon(f: &Function) -> impl PartialEq + std::fmt::Debug {
        let c = |v: Value| (if f.is_undef(v) { u32::MAX } else { v.0 }, f.ty(v));
        let blocks: Vec<_> = f
            .blocks
            .iter()
            .map(|b| {
                let insts: Vec<_> = b
                    .insts
                    .iter()
                    .map(|&v| (v, f.args(v).iter().map(|&a| c(a)).collect::<Vec<_>>()))
                    .collect();
                let cond = match b.term {
                    Terminator::CondBranch { cond, .. } => Some(c(cond)),
                    _ => None,
                };
                (insts, cond)
            })
            .collect();
        let placed: Vec<_> = f.values.iter().map(|d| d.block).collect();
        (blocks, placed, f.values.len())
    }

    /// Random blocks of phis (some outside `order`, some after an ordinary
    /// instruction) whose operands are mostly phis, often themselves, so
    /// that chains and cycles of trivial phis appear.
    fn random_function(seed: u64) -> Function {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % m.max(1)
        };
        let mut f = Function::new(64, Stage::Compute, 0);
        let blocks: Vec<Block> = (0..1 + next(8)).map(|_| f.new_block()).collect();
        f.entry = blocks[0];
        f.order = blocks.iter().copied().filter(|_| next(10) != 0).collect();
        // Operands have the phi's type: one family of values per type.
        const TYPES: [Type; 2] = [Type::U32, Type::F32];
        let mut phis = Vec::new();
        let mut leaves: [Vec<Value>; 2] = TYPES.map(|t| vec![f.constant(t, 7), f.constant(t, 9)]);
        for (t, l) in TYPES.iter().zip(&mut leaves) {
            if next(3) == 0 {
                l.push(f.undef(*t));
            }
        }
        for (k, &b) in blocks.iter().enumerate() {
            for _ in 0..next(7) {
                let t = (next(4) == 0) as usize;
                let phi = f.append(b, Op::Phi, TYPES[t], Vec::new());
                phis.push((phi, t, 1 + next(4) as usize));
            }
            if next(2) == 0 {
                let t = next(2) as usize;
                let v = f.append(b, Op::UserData(k as u32), TYPES[t], Vec::new());
                leaves[t].push(v);
            }
            if next(5) == 0 {
                // Not a candidate: after an ordinary instruction.
                let phi = f.append(b, Op::Phi, Type::U32, Vec::new());
                phis.push((phi, 0, 2));
            }
        }
        let of =
            |t: usize| -> Vec<Value> { phis.iter().filter(|p| p.1 == t).map(|p| p.0).collect() };
        let family = [of(0), of(1)];
        for &(phi, t, arity) in &phis {
            let (same, leaves) = (&family[t], &leaves[t]);
            let args = (0..arity)
                .map(|_| match next(10) {
                    0..=2 => phi,
                    3..=7 => same[next(same.len() as u64) as usize],
                    _ => leaves[next(leaves.len() as u64) as usize],
                })
                .collect();
            f.values[phi.index()].args = args;
        }
        // Ordinary users of phis and conditions that are phis.
        let all: Vec<Value> = phis.iter().map(|p| p.0).collect();
        for &b in &blocks {
            if !all.is_empty() && next(2) == 0 {
                let a = all[next(all.len() as u64) as usize];
                f.append(b, Op::Bitcast, Type::F32, vec![a]);
            }
            f.block_mut(b).term = if !all.is_empty() && next(2) == 0 {
                Terminator::CondBranch {
                    cond: all[next(all.len() as u64) as usize],
                    then_block: b,
                    else_block: b,
                }
            } else {
                Terminator::Return
            };
        }
        f
    }

    /// The worklist reaches the fixed point of the pass-per-round version.
    #[test]
    fn worklist_matches_rounds() {
        let (mut removed_any, mut kept_any) = (0, 0);
        for seed in 0..20_000 {
            let f = random_function(seed);
            let (mut a, mut b) = (f.clone(), f);
            let removed = remove_trivial_phis(&mut a);
            assert_eq!(removed, remove_trivial_phis_rounds(&mut b), "seed {seed}");
            assert_eq!(canon(&a), canon(&b), "seed {seed}");
            removed_any += removed;
            kept_any += a
                .values
                .iter()
                .filter(|d| d.op == Op::Phi && d.block.is_some())
                .count();
        }
        assert!(
            removed_any > 20_000 && kept_any > 20_000,
            "{removed_any} {kept_any}"
        );
        assert_eq!(
            remove_trivial_phis(&mut Function::new(64, Stage::Compute, 0)),
            0
        );
    }

    /// One block per phi in `order`; `args(i)` gives phi `i`'s operands
    /// from the phis (by index) and `x`.
    fn phis(n: usize, args: impl Fn(usize, &[Value], Value) -> Vec<Value>) -> Function {
        let mut f = Function::new(64, Stage::Compute, 0);
        let entry = f.new_block();
        f.entry = entry;
        f.order.push(entry);
        let x = f.append(entry, Op::UserData(0), Type::U32, Vec::new());
        let mut all = Vec::new();
        for _ in 0..n {
            let b = f.new_block();
            f.order.push(b);
            all.push(f.append(b, Op::Phi, Type::U32, Vec::new()));
        }
        for (i, &p) in all.iter().enumerate() {
            f.values[p.index()].args = args(i, &all, x);
        }
        for &p in &all {
            let b = f.values[p.index()].block.unwrap();
            f.append(b, Op::Bitcast, Type::F32, vec![p]);
        }
        f
    }

    /// Phi `i` is (x, phi i+1) and the last is (x, x): each phi becomes
    /// trivial after the next one, against block order. The rounds took a
    /// pass per phi; the worklist looks at each operand about once.
    #[test]
    fn phi_chain_is_linear() {
        let n = 20_000;
        let mut f = phis(n, |i, all, x| vec![x, all.get(i + 1).copied().unwrap_or(x)]);
        let (removed, steps) = steps(&mut f);
        assert_eq!(removed, n);
        assert!(steps <= 4 * (n + 2 * n), "{steps} steps");
        let x = Value(0);
        assert!(
            f.order[1..]
                .iter()
                .all(|&b| f.args(f.block(b).insts[0]) == [x])
        );
    }

    /// A phi of n phis that become trivial one at a time: each check of
    /// the wide phi goes on where the last one stopped.
    #[test]
    fn wide_phi_is_linear() {
        let n = 20_000;
        let mut f = phis(n + 1, |i, all, x| {
            if i == 0 {
                all[1..].to_vec()
            } else {
                vec![x, all[i]]
            }
        });
        let (removed, steps) = steps(&mut f);
        assert_eq!(removed, n + 1);
        assert!(steps <= 4 * ((n + 1) + 3 * n), "{steps} steps");
    }

    /// Phi `i < n` is (phi i+1, phi i), phi n is (x, phi n), and n more
    /// are (phi 0, a distinct other phi, themselves): the chain carries
    /// the many users of phi 0 along; merging the smaller users list into
    /// the larger one checks them once, not once per link.
    #[test]
    fn shared_users_move_once() {
        let n = 10_000;
        let mut f = phis(2 * n + 1, |i, all, x| match i {
            _ if i < n => vec![all[i + 1], all[i]],
            _ if i == n => vec![x, all[i]],
            _ => vec![all[0], all[i - 1], all[i]],
        });
        let (removed, steps) = steps(&mut f);
        assert_eq!(removed, 2 * n + 1);
        assert!(steps <= 4 * ((2 * n + 1) + 5 * n + 2), "{steps} steps");
    }
}
