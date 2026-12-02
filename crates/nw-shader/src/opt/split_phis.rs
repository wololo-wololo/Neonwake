// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! SplitDescriptorPhis: an image read whose descriptor is a phi of
//! different static descriptors (chosen by control flow) is duplicated once
//! per distinct incoming descriptor, each copy reading through a descriptor
//! rematerialized at the access, and the results are selected by an
//! edge-selector phi. Every copy then has a statically resolvable
//! descriptor, so the resource plan can bind each one; the reads have no
//! side effects, so executing every copy is harmless.
//!
//! The pass is one forward scan. It adds no blocks or edges, so dominance
//! is computed once. A split never makes an instruction before the scan
//! point splittable, so the scan resumes at the split's own copies. Uses of
//! a split read are rewritten through use lists, every read split over the
//! same merge block edge partition shares its edge selectors, and the pass
//! stops before the function would pass [`MAX_IR_VALUES`].

use crate::cfg::dom::{self, NONE};
use crate::hash::{HashMap, HashSet};
use crate::ssa::build::block_successors;
use crate::ssa::*;
use crate::translate::MAX_IR_VALUES;

const DEPTH: u32 = 8;
/// The pass stops once it has made more splits than this.
const MAX_SPLITS: usize = 10_000;

#[cfg(test)]
#[path = "split_phis_tests.rs"]
mod tests;

#[cfg(test)]
thread_local! {
    /// Walk steps taken, and the count past which a test fails.
    static STEPS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, u64::MAX)) };
}

/// Count one walk step (tests bound the work by these counts).
fn step() {
    #[cfg(test)]
    STEPS.with(|s| {
        let (n, limit) = s.get();
        assert!(n < limit, "split_phis took more than {limit} steps");
        s.set((n + 1, limit));
    });
}

fn splittable(op: Op) -> bool {
    matches!(op, Op::Image(a) if matches!(a.op, ImageOp::Sample | ImageOp::Gather4 | ImageOp::GetLod | ImageOp::GetResinfo | ImageOp::Load))
}

/// Ops a descriptor expression may be rebuilt from.
fn rebuildable(op: Op) -> bool {
    (op.is_pure()
        && !matches!(
            op,
            Op::LaneId
                | Op::InverseBallot
                | Op::Shuffle
                | Op::InterpParam { .. }
                | Op::SystemValue(_)
        ))
        || matches!(op, Op::ScalarLoad { .. } | Op::ScalarBufferLoad { .. })
}

/// Append the phis `v` reaches within `depth` rebuildable steps to `out`, in
/// first-visit order. `seen` holds the most depth each value was walked
/// with, and a value is walked again only with more, so each is expanded at
/// most `DEPTH + 1` times: O(DEPTH * E) over the reached edges. The phis and
/// their order are those of a walk of the whole tree: a pruned walk has no
/// more depth than an earlier one, which already found all it could.
fn collect_phis(
    func: &Function,
    v: Value,
    depth: u32,
    seen: &mut HashMap<Value, u32>,
    out: &mut Vec<Value>,
) {
    step();
    let first = match seen.get(&v) {
        Some(&d) if d >= depth => return,
        prev => prev.is_none(),
    };
    seen.insert(v, depth);
    let d = func.value(v);
    if d.op == Op::Phi {
        if first {
            out.push(v);
        }
        return;
    }
    if depth == 0 || !rebuildable(d.op) {
        return;
    }
    for &a in &d.args {
        collect_phis(func, a, depth - 1, seen, out);
    }
}

/// The phis the descriptor operands of image read `v` reach.
fn image_phis(func: &Function, v: Value) -> Vec<Value> {
    let (mut seen, mut phis) = (HashMap::default(), Vec::new());
    for s in descriptor_slots(func, v) {
        collect_phis(func, func.args(v)[s], DEPTH, &mut seen, &mut phis);
    }
    phis
}

/// Whether [`collect_phis`] from a value with a depth finds one of `phis`,
/// memoized per (value, depth).
struct Reach {
    phis: HashSet<Value>,
    memo: HashMap<(Value, u32), bool>,
}

impl Reach {
    fn reaches(&mut self, func: &Function, v: Value, depth: u32) -> bool {
        step();
        let d = func.value(v);
        if d.op == Op::Phi {
            return self.phis.contains(&v);
        }
        if depth == 0 || !rebuildable(d.op) {
            return false;
        }
        if let Some(&r) = self.memo.get(&(v, depth)) {
            return r;
        }
        let r = d.args.iter().any(|&a| self.reaches(func, a, depth - 1));
        self.memo.insert((v, depth), r);
        r
    }
}

struct Ctx<'a> {
    dominance: &'a dom::Dominance,
    pass: &'a Pass,
    at_block: usize,
}

impl Ctx<'_> {
    fn dominates_use(&self, func: &Function, v: Value) -> bool {
        if matches!(func.op(v), Op::Const(_) | Op::Undef) {
            return true;
        }
        let b = self.pass.place.get(v.index()).copied().unwrap_or(NONE);
        if b == NONE || !self.pass.in_order[b] {
            return false;
        }
        if b == self.at_block {
            self.pass.scanned[v.index()]
        } else {
            self.dominance.dominates(b, self.at_block)
        }
    }
}

/// Plan of new instructions (op, type, args) emitted before the access;
/// returns the value (existing or index into `emitted` encoded as Err).
#[derive(Clone, Copy)]
enum Ref {
    Old(Value),
    New(usize),
}

/// One arm's new instructions. Each (value, depth) is planned once and its
/// result reused, so a plan takes O(DEPTH * E) and holds at most `limit`.
struct Plan {
    emitted: Vec<(Op, Type, Vec<Ref>)>,
    limit: usize,
    rematerialized: HashMap<(Value, u32), Option<Ref>>,
    substituted: HashMap<(Value, u32), Option<Ref>>,
}

impl Plan {
    fn new(limit: usize) -> Self {
        Plan {
            emitted: Vec::new(),
            limit,
            rematerialized: HashMap::default(),
            substituted: HashMap::default(),
        }
    }

    fn emit(&mut self, op: Op, ty: Type, args: Vec<Ref>) -> Option<Ref> {
        if self.emitted.len() >= self.limit {
            return None;
        }
        self.emitted.push((op, ty, args));
        Some(Ref::New(self.emitted.len() - 1))
    }
}

fn rematerialize(func: &Function, ctx: &Ctx, plan: &mut Plan, v: Value, depth: u32) -> Option<Ref> {
    step();
    if let Some(&r) = plan.rematerialized.get(&(v, depth)) {
        return r;
    }
    let d = func.value(v);
    let r = if ctx.dominates_use(func, v) {
        Some(Ref::Old(v))
    } else if depth == 0 || d.op == Op::Phi || !rebuildable(d.op) {
        None
    } else {
        d.args
            .iter()
            .map(|&a| rematerialize(func, ctx, plan, a, depth - 1))
            .collect::<Option<Vec<_>>>()
            .and_then(|args| plan.emit(d.op, d.ty, args))
    };
    plan.rematerialized.insert((v, depth), r);
    r
}

fn substitute(
    func: &Function,
    ctx: &Ctx,
    plan: &mut Plan,
    reach: &mut Reach,
    v: Value,
    pred_index: usize,
    depth: u32,
) -> Option<Ref> {
    step();
    if let Some(&r) = plan.substituted.get(&(v, depth)) {
        return r;
    }
    let d = func.value(v);
    let r = if reach.phis.contains(&v) {
        rematerialize(func, ctx, plan, d.args[pred_index], DEPTH)
    } else if !reach.reaches(func, v, depth) {
        Some(Ref::Old(v))
    } else if depth == 0 || !rebuildable(d.op) {
        None
    } else {
        d.args
            .iter()
            .map(|&a| substitute(func, ctx, plan, reach, a, pred_index, depth - 1))
            .collect::<Option<Vec<_>>>()
            .and_then(|args| plan.emit(d.op, d.ty, args))
    };
    plan.substituted.insert((v, depth), r);
    r
}

pub fn split_descriptor_phis(func: &mut Function) -> usize {
    split_within(func, MAX_IR_VALUES)
}

/// [`split_descriptor_phis`], stopping before a split would take the
/// function's values plus the edge selector operands added past
/// `max_values`.
fn split_within(func: &mut Function, max_values: usize) -> usize {
    let mut pass = Pass::new(func, max_values);
    let mut split = 0;
    let mut stop = false;
    for i in 0..func.order.len() {
        let b = func.order[i];
        // Scan the block from a stack: a split pushes its new instructions,
        // so its copies are scanned next.
        let mut pending = std::mem::take(&mut func.block_mut(b).insts);
        pending.reverse();
        let mut kept = Vec::with_capacity(pending.len());
        while let Some(x) = pending.pop() {
            step();
            if !stop
                && splittable(func.op(x))
                && let Some(p) = prepare(func, pass.dominance(func), image_phis(func, x))
            {
                match pass.split_one(func, x, p, b.index()) {
                    Some(new) => {
                        split += 1;
                        stop = split > MAX_SPLITS;
                        pending.extend(new.into_iter().rev());
                        continue;
                    }
                    None => stop = true,
                }
            }
            pass.scanned[x.index()] = true;
            kept.push(x);
        }
        func.block_mut(b).insts = kept;
    }
    // Each split's new edge selectors go first, the latest split's first.
    for (b, groups) in pass.heads.into_iter().enumerate() {
        if !groups.is_empty() {
            let insts = &mut func.blocks[b].insts;
            let mut head: Vec<Value> = groups.into_iter().rev().flatten().collect();
            head.append(insts);
            *insts = head;
        }
    }
    split
}

fn descriptor_slots(func: &Function, v: Value) -> Vec<usize> {
    match func.op(v) {
        Op::Image(a) if matches!(a.op, ImageOp::Sample | ImageOp::Gather4 | ImageOp::GetLod) => {
            vec![0, 1, 2]
        }
        _ => vec![0, 1],
    }
}

struct Prepared {
    phis: Vec<Value>,
    block: Block,
    arms: Vec<usize>,
    edge_arm: Vec<usize>,
}

/// The arms of a read whose descriptors reach `phis`: the first edge of each
/// distinct column of phi operands, in edge order.
/// A phi in a loop header is never split. A copy reads the operand from its
/// edge where the read is, and an operand from a later iteration may have
/// changed by then: after the loop, it holds the last iteration's value,
/// not the one the phi took. In any other block, the edge's predecessor
/// can't run again before the read without passing through the block, as
/// the block dominates the read.
fn prepare(func: &Function, dominance: &dom::Dominance, phis: Vec<Value>) -> Option<Prepared> {
    let block = func.value(*phis.first()?).block?;
    let preds = func.block(block).preds.len();
    let header = |b: Block| {
        let preds = &func.block(b).preds;
        preds
            .iter()
            .any(|p| dominance.dominates(b.index(), p.index()))
    };
    if preds < 2 || header(block) || phis.iter().any(|&p| func.value(p).block != Some(block)) {
        return None;
    }
    let mut arms: Vec<usize> = Vec::new();
    let mut first: HashMap<Vec<Value>, usize> = HashMap::default();
    let mut edge_arm = Vec::with_capacity(preds);
    for e in 0..preds {
        let incoming = phis.iter().map(|&p| func.args(p)[e]).collect();
        edge_arm.push(*first.entry(incoming).or_insert_with(|| {
            arms.push(e);
            arms.len() - 1
        }));
    }
    if arms.len() < 2 {
        return None;
    }
    Some(Prepared {
        phis,
        block,
        arms,
        edge_arm,
    })
}

/// What the scan keeps across splits.
struct Pass {
    /// Found once: the pass adds no blocks or edges.
    dominance: Option<dom::Dominance>,
    /// Block index of each value placed in a block (else NONE).
    place: Vec<usize>,
    in_order: Vec<bool>,
    /// Values before the scan point of their block.
    scanned: Vec<bool>,
    /// Placed values using each splittable read, and blocks branching on it.
    users: HashMap<Value, Vec<Value>>,
    conds: HashMap<Value, Vec<Block>>,
    /// Edge selectors (by arm) per merge block and edge partition.
    selectors: HashMap<(Block, Vec<usize>), Vec<Value>>,
    /// Per block, the groups of edge selectors to prepend, in creation order.
    heads: Vec<Vec<Vec<Value>>>,
    max_values: usize,
    /// Edge selector operands added.
    phi_args: usize,
}

impl Pass {
    fn new(func: &Function, max_values: usize) -> Self {
        let mut pass = Pass {
            dominance: None,
            place: vec![NONE; func.values.len()],
            in_order: vec![false; func.blocks.len()],
            scanned: vec![false; func.values.len()],
            users: HashMap::default(),
            conds: HashMap::default(),
            selectors: HashMap::default(),
            heads: vec![Vec::new(); func.blocks.len()],
            max_values,
            phi_args: 0,
        };
        for &b in &func.order {
            pass.in_order[b.index()] = true;
        }
        for (b, data) in func.blocks.iter().enumerate() {
            for &x in &data.insts {
                pass.place[x.index()] = b;
                pass.note_uses(func, x);
            }
            if let Terminator::CondBranch { cond, .. } = data.term
                && splittable(func.op(cond))
            {
                pass.conds.entry(cond).or_default().push(Block(b as u32));
            }
        }
        pass
    }

    fn note_uses(&mut self, func: &Function, u: Value) {
        for &a in func.args(u) {
            if splittable(func.op(a)) {
                self.users.entry(a).or_default().push(u);
            }
        }
    }

    fn place_new(&mut self, func: &Function, values: &[Value], block: Block, scanned: bool) {
        self.place.resize(func.values.len(), NONE);
        self.scanned.resize(func.values.len(), false);
        for &x in values {
            self.place[x.index()] = block.index();
            self.scanned[x.index()] = scanned;
            self.note_uses(func, x);
        }
    }

    /// Split `v`, the scan point of block `at_block`: the instructions that
    /// replace it, or None when it can't be split or the split would pass
    /// the IR budget (the pass then splits nothing more).
    fn dominance(&mut self, func: &Function) -> &dom::Dominance {
        self.dominance.get_or_insert_with(|| {
            let entry = func.entry.index();
            dom::Dominance::new(&dom::dominators(&block_successors(func), entry), entry)
        })
    }

    fn split_one(
        &mut self,
        func: &mut Function,
        v: Value,
        p: Prepared,
        at_block: usize,
    ) -> Option<Vec<Value>> {
        let n = p.arms.len();
        let npreds = func.block(p.block).preds.len();
        let typed = func.ty(v) != Type::VOID;
        let key = (p.block, p.edge_arm);
        let shared = self.selectors.get(&key).cloned();
        // Copies, selects, new edge selectors with their operands and the two
        // bool constants; the rebuilt descriptors get what is left.
        let mut fixed = n + 2;
        if typed {
            fixed += n - 1;
            if shared.is_none() {
                fixed += (n - 1) * (1 + npreds);
            }
        }
        let mut room = self
            .max_values
            .checked_sub(func.values.len() + self.phi_args + fixed)?;
        let ctx = Ctx {
            dominance: self.dominance.as_ref().unwrap(),
            pass: self,
            at_block,
        };
        let slots = descriptor_slots(func, v);
        let mut reach = Reach {
            phis: p.phis.iter().copied().collect(),
            memo: HashMap::default(),
        };
        // Plan every arm first; give up if any arm cannot be rebuilt.
        let mut plans = Vec::with_capacity(n);
        for &arm_edge in &p.arms {
            let mut plan = Plan::new(room);
            let mut slot_refs = Vec::new();
            for &s in &slots {
                let a = func.args(v)[s];
                let r = substitute(func, &ctx, &mut plan, &mut reach, a, arm_edge, DEPTH)?;
                slot_refs.push((s, r));
            }
            room -= plan.emitted.len();
            plans.push((plan.emitted, slot_refs));
        }
        // Emit.
        let block = Block(at_block as u32);
        let original = func.value(v).clone();
        let mut new_insts: Vec<Value> = Vec::new();
        let mut copies = Vec::new();
        for (emitted, slot_refs) in plans {
            let mut made: Vec<Value> = Vec::new();
            for (op, ty, args) in emitted {
                let args: Vec<Value> = args
                    .into_iter()
                    .map(|r| match r {
                        Ref::Old(x) => x,
                        Ref::New(i) => made[i],
                    })
                    .collect();
                let x = func.new_value(op, ty, args);
                func.value_mut(x).block = Some(block);
                new_insts.push(x);
                made.push(x);
            }
            let mut args = original.args.clone();
            for (s, r) in slot_refs {
                args[s] = match r {
                    Ref::Old(x) => x,
                    Ref::New(i) => made[i],
                };
            }
            let copy = func.new_value(original.op, original.ty, args);
            func.value_mut(copy).block = Some(block);
            new_insts.push(copy);
            copies.push(copy);
        }
        // Edge selectors and result selects.
        let mut result = *copies.last().unwrap();
        if typed {
            let mut made = Vec::new();
            for arm in (0..n - 1).rev() {
                let sel = match &shared {
                    Some(sels) => sels[arm],
                    None => {
                        let mut args = Vec::with_capacity(npreds);
                        for e in 0..npreds {
                            args.push(func.const_bool(key.1[e] == arm));
                        }
                        let sel = func.new_value(Op::Phi, Type::BOOL, args);
                        func.value_mut(sel).block = Some(p.block);
                        made.push(sel);
                        sel
                    }
                };
                let s = func.new_value(Op::Select, original.ty, vec![sel, copies[arm], result]);
                func.value_mut(s).block = Some(block);
                new_insts.push(s);
                result = s;
            }
            if shared.is_none() {
                made.reverse();
                self.place_new(func, &made, p.block, true);
                self.phi_args += made.len() * npreds;
                self.heads[p.block.index()].push(made.clone());
                self.selectors.insert(key, made);
            }
        }
        self.place_new(func, &new_insts, block, false);
        // Remove the original and rewrite its uses.
        func.value_mut(v).block = None;
        self.place[v.index()] = NONE;
        for u in self.users.remove(&v).unwrap_or_default() {
            step();
            if self.place[u.index()] == NONE {
                continue;
            }
            for a in &mut func.value_mut(u).args {
                if *a == v {
                    *a = result;
                }
            }
            if splittable(func.op(result)) {
                self.users.entry(result).or_default().push(u);
            }
        }
        for b in self.conds.remove(&v).unwrap_or_default() {
            if let Terminator::CondBranch { cond, .. } = &mut func.block_mut(b).term
                && *cond == v
            {
                *cond = result;
                if splittable(func.op(result)) {
                    self.conds.entry(result).or_default().push(b);
                }
            }
        }
        Some(new_insts)
    }
}
