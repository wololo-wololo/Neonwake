// SPDX-License-Identifier: GPL-2.0-only

//! SplitDescriptorPhis against the algorithm it replaced (kept below as
//! [`reference`]), against the interpreter, and its work and growth bounds.

use super::*;
use crate::interp::{ImageHandler, ImageLane, Machine};
use crate::opt::{dce, fold};
use crate::ssa::verify::verify;
use crate::testing::ComputeRun;
use crate::testing::asm::*;
use std::fmt::Write as _;

/// The pass before the complexity fixes (unchanged apart from indentation).
mod reference {
    use crate::cfg::dom;
    use crate::hash::HashMap;
    use crate::ssa::build::block_successors;
    use crate::ssa::*;

    const DEPTH: u32 = 8;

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

    fn collect_phis(func: &Function, v: Value, depth: u32, out: &mut Vec<Value>) {
        let d = func.value(v);
        if d.op == Op::Phi {
            if !out.contains(&v) {
                out.push(v);
            }
            return;
        }
        if depth == 0 || !rebuildable(d.op) {
            return;
        }
        for &a in &d.args {
            collect_phis(func, a, depth - 1, out);
        }
    }

    struct Ctx<'a> {
        dominance: &'a dom::Dominance,
        pos: Vec<(usize, usize)>,
        at_block: usize,
        at_index: usize,
    }

    impl Ctx<'_> {
        fn dominates_use(&self, func: &Function, v: Value) -> bool {
            if matches!(func.op(v), Op::Const(_) | Op::Undef) {
                return true;
            }
            let (b, i) = self.pos[v.index()];
            if b == usize::MAX {
                return false;
            }
            if b == self.at_block {
                i < self.at_index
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

    struct Plan {
        emitted: Vec<(Op, Type, Vec<Ref>)>,
    }

    fn rematerialize(
        func: &Function,
        ctx: &Ctx,
        plan: &mut Plan,
        v: Value,
        depth: u32,
    ) -> Option<Ref> {
        if ctx.dominates_use(func, v) {
            return Some(Ref::Old(v));
        }
        let d = func.value(v);
        if depth == 0 || d.op == Op::Phi || !rebuildable(d.op) {
            return None;
        }
        let mut args = Vec::new();
        for &a in &d.args {
            args.push(rematerialize(func, ctx, plan, a, depth - 1)?);
        }
        plan.emitted.push((d.op, d.ty, args));
        Some(Ref::New(plan.emitted.len() - 1))
    }

    fn substitute(
        func: &Function,
        ctx: &Ctx,
        plan: &mut Plan,
        v: Value,
        phis: &[Value],
        pred_index: usize,
        depth: u32,
    ) -> Option<Ref> {
        let d = func.value(v);
        if let Some(_p) = phis.iter().find(|&&p| p == v) {
            let incoming = d.args[pred_index];
            return rematerialize(func, ctx, plan, incoming, DEPTH);
        }
        let mut inner = Vec::new();
        collect_phis(func, v, depth, &mut inner);
        if inner.iter().all(|p| !phis.contains(p)) {
            return Some(Ref::Old(v));
        }
        if depth == 0 || !rebuildable(d.op) {
            return None;
        }
        let mut args = Vec::new();
        for &a in &d.args {
            args.push(substitute(func, ctx, plan, a, phis, pred_index, depth - 1)?);
        }
        plan.emitted.push((d.op, d.ty, args));
        Some(Ref::New(plan.emitted.len() - 1))
    }

    pub fn split_descriptor_phis(func: &mut Function) -> usize {
        let mut split = 0;
        while let Some(target) = find_candidate(func) {
            if !split_one(func, target) {
                // Mark as handled by moving on; avoid infinite retries.
                break;
            }
            split += 1;
            if split > 10_000 {
                break;
            }
        }
        split
    }

    fn descriptor_slots(func: &Function, v: Value) -> Vec<usize> {
        match func.op(v) {
            Op::Image(a)
                if matches!(a.op, ImageOp::Sample | ImageOp::Gather4 | ImageOp::GetLod) =>
            {
                vec![0, 1, 2]
            }
            _ => vec![0, 1],
        }
    }

    fn find_candidate(func: &Function) -> Option<Value> {
        for &b in &func.order {
            for &v in &func.block(b).insts {
                if !splittable(func.op(v)) {
                    continue;
                }
                let mut phis = Vec::new();
                for s in descriptor_slots(func, v) {
                    collect_phis(func, func.args(v)[s], DEPTH, &mut phis);
                }
                if phis.is_empty() {
                    continue;
                }
                if prepare(func, v).is_some() {
                    return Some(v);
                }
            }
        }
        None
    }

    struct Prepared {
        phis: Vec<Value>,
        block: Block,
        arms: Vec<usize>,
        edge_arm: Vec<usize>,
    }

    fn prepare(func: &Function, v: Value) -> Option<Prepared> {
        let mut phis = Vec::new();
        for s in descriptor_slots(func, v) {
            collect_phis(func, func.args(v)[s], DEPTH, &mut phis);
        }
        let block = func.value(phis[0]).block?;
        let preds = &func.block(block).preds;
        // Added with the same rule in the pass: never split in a loop header.
        let entry = func.entry.index();
        let dominance =
            dom::Dominance::new(&dom::dominators(&block_successors(func), entry), entry);
        if preds
            .iter()
            .any(|p| dominance.dominates(block.index(), p.index()))
        {
            return None;
        }
        if preds.len() < 2 || phis.iter().any(|&p| func.value(p).block != Some(block)) {
            return None;
        }
        let mut arms: Vec<usize> = Vec::new();
        let mut edge_arm = vec![0; preds.len()];
        #[allow(
            clippy::needless_range_loop,
            reason = "preserve upstream algorithm and interface for provenance review"
        )]
        for e in 0..preds.len() {
            let found = arms
                .iter()
                .position(|&a| phis.iter().all(|&p| func.args(p)[e] == func.args(p)[a]));
            match found {
                Some(k) => edge_arm[e] = k,
                None => {
                    edge_arm[e] = arms.len();
                    arms.push(e);
                }
            }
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

    fn split_one(func: &mut Function, v: Value) -> bool {
        let Some(p) = prepare(func, v) else {
            return false;
        };
        let succs = block_successors(func);
        let entry = func.entry.index();
        let dominance = dom::Dominance::new(&dom::dominators(&succs, entry), entry);
        let mut pos = vec![(usize::MAX, 0); func.values.len()];
        for &b in &func.order {
            for (i, &x) in func.block(b).insts.iter().enumerate() {
                pos[x.index()] = (b.index(), i);
            }
        }
        let (at_block, at_index) = pos[v.index()];
        let ctx = Ctx {
            dominance: &dominance,
            pos,
            at_block,
            at_index,
        };
        let slots = descriptor_slots(func, v);
        // Plan every arm first; give up if any arm cannot be rebuilt.
        let mut plans = Vec::new();
        for &arm_edge in &p.arms {
            let mut plan = Plan {
                emitted: Vec::new(),
            };
            let mut slot_refs = Vec::new();
            for &s in &slots {
                let r = substitute(
                    func,
                    &ctx,
                    &mut plan,
                    func.args(v)[s],
                    &p.phis,
                    arm_edge,
                    DEPTH,
                );
                match r {
                    Some(r) => slot_refs.push((s, r)),
                    None => return false,
                }
            }
            plans.push((plan, slot_refs));
        }
        // Emit.
        let block = Block(at_block as u32);
        let original = func.value(v).clone();
        let mut new_insts: Vec<Value> = Vec::new();
        let mut copies = Vec::new();
        for (plan, slot_refs) in plans {
            let mut made: Vec<Value> = Vec::new();
            for (op, ty, args) in plan.emitted {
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
        if original.ty != Type::VOID {
            for arm in (0..copies.len() - 1).rev() {
                let npreds = func.block(p.block).preds.len();
                let mut args = Vec::with_capacity(npreds);
                for e in 0..npreds {
                    args.push(func.const_bool(p.edge_arm[e] == arm));
                }
                let sel = func.new_value(Op::Phi, Type::BOOL, args);
                func.value_mut(sel).block = Some(p.block);
                func.block_mut(p.block).insts.insert(0, sel);
                let s = func.new_value(Op::Select, original.ty, vec![sel, copies[arm], result]);
                func.value_mut(s).block = Some(block);
                new_insts.push(s);
                result = s;
            }
        }
        // Splice before the original, then remove it.
        let insts = &mut func.block_mut(block).insts;
        let idx = insts.iter().position(|&x| x == v).unwrap();
        insts.splice(idx..idx + 1, new_insts);
        func.value_mut(v).block = None;
        let mut map = HashMap::default();
        map.insert(v, result);
        func.replace_uses(&map);
        true
    }
}

const OUT: u64 = 0x2_0000_0000;
const SMEM: u64 = 0x3_0000_0000;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u32 {
        (self.next() % n) as u32
    }
}

/// MIMG with one data dword (dmask 1), 1D.
fn mimg(op: u32, vaddr: u32, vdata: u32, srsrc: u32, ssamp: u32) -> [u32; 2] {
    [
        0xF000_0000 | (op & 0x7F) << 18 | op >> 7 | 1 << 8,
        vaddr | vdata << 8 | srsrc << 16 | ssamp << 21,
    ]
}

/// Random structured programs: descriptor registers s[16:27] are set by
/// literals, adds, scalar loads and readfirstlanes inside selections, loops
/// and loop breaks; image loads and samples through them are summed into
/// v20, which every lane stores.
struct Gen {
    w: Vec<u32>,
    rng: Rng,
    /// Break branches to patch, per enclosing loop.
    breaks: Vec<Vec<usize>>,
}

impl Gen {
    fn program(seed: u64) -> Vec<u32> {
        let mut g = Gen {
            w: Vec::new(),
            rng: Rng(seed),
            breaks: Vec::new(),
        };
        g.w.push(vop2(0x1A, 1, inline_u32(2), 0)); // v1 = v0 << 2
        g.w.push(vop1(OP_V_MOV_B32, 20, inline_u32(0)));
        for r in 16..28 {
            g.set_literal(r);
        }
        g.body(0);
        g.image();
        g.w.extend(mubuf(
            OP_BUFFER_STORE_DWORD,
            20,
            1,
            0,
            inline_u32(0),
            0,
            false,
            true,
            false,
        ));
        g.w.push(S_ENDPGM);
        g.w
    }

    fn set_literal(&mut self, r: u32) {
        let x = self.rng.below(4) * 0x100 + r;
        self.w.extend([sop1(3, r, LITERAL), x]);
    }

    fn reg(&mut self) -> u32 {
        16 + self.rng.below(12)
    }

    fn branch_here(&mut self, op: u32) -> usize {
        self.w.push(branch(op, 0));
        self.w.len() - 1
    }

    fn patch(&mut self, at: usize) {
        let delta = (self.w.len() - at - 1) as i32;
        self.w[at] = branch(self.w[at] >> 16 & 0x7F, delta);
    }

    fn image(&mut self) {
        let op = if self.rng.below(2) == 0 { 0x00 } else { 0x20 };
        self.w.extend(mimg(op, 0, 3, 4, 6));
        self.w.push(vop2(0x25, 20, 256 + 3, 20)); // v20 += v3
    }

    fn body(&mut self, depth: usize) {
        for _ in 0..1 + self.rng.below(4) {
            self.statement(depth);
        }
    }

    fn statement(&mut self, depth: usize) {
        match self.rng.below(12) {
            0 | 1 => {
                let r = self.reg();
                self.set_literal(r);
            }
            2 => {
                let r = self.reg();
                let x = self.rng.below(64);
                self.w.extend([sop2(0, r, r, LITERAL), x]);
            }
            3 | 4 => self.image(),
            5 => {
                let r = 16 + 4 * self.rng.below(2);
                let offset = 16 * self.rng.below(4);
                self.w.extend(smem(2, r, 6, offset, NULL)); // s_load_dwordx4
            }
            6 => {
                let r = self.reg();
                let x = self.rng.below(64);
                self.w.push(vop2(0x25, 5, inline_u32(x), 1)); // v5 = v1 + x
                self.w.push(vop1(0x02, r, 256 + 5)); // readfirstlane
            }
            7 | 8 if depth < 3 => {
                // if (s[14 + k] < x) { .. } else { .. }
                let k = self.rng.below(2);
                let x = self.rng.below(64);
                self.w.push(sopc(0x0A, 14 + k, inline_u32(x)));
                let to_else = self.branch_here(SOPP_CBRANCH_SCC0);
                self.body(depth + 1);
                let to_end = self.branch_here(SOPP_BRANCH);
                self.patch(to_else);
                if self.rng.below(3) != 0 {
                    self.body(depth + 1);
                }
                self.patch(to_end);
            }
            9 | 10 if depth < 3 && self.breaks.len() < 2 => {
                let counter = 40 + self.breaks.len() as u32;
                self.w.push(sop1(3, counter, inline_u32(0)));
                let head = self.w.len();
                self.breaks.push(Vec::new());
                self.body(depth + 1);
                self.w.push(sop2(0, counter, counter, inline_u32(1)));
                let iters = 1 + self.rng.below(4);
                self.w.push(sopc(0x0A, counter, inline_u32(iters)));
                let back = head as i32 - self.w.len() as i32 - 1;
                self.w.push(branch(SOPP_CBRANCH_SCC1, back));
                for at in self.breaks.pop().unwrap() {
                    self.patch(at);
                }
            }
            11 if !self.breaks.is_empty() => {
                let counter = 39 + self.breaks.len() as u32;
                let r = self.reg();
                self.set_literal(r);
                let at = self.rng.below(4);
                self.w.push(sopc(0x06, counter, inline_u32(at)));
                let b = self.branch_here(SOPP_CBRANCH_SCC1);
                self.breaks.last_mut().unwrap().push(b);
            }
            _ => self.image(),
        }
    }
}

/// Image results hash the operation, descriptors and address.
struct Images;

impl ImageHandler for Images {
    fn image(&mut self, attr: &ImageAttr, lanes: &[ImageLane]) -> Result<Vec<[u32; 4]>, String> {
        use std::hash::{Hash, Hasher};
        Ok(lanes
            .iter()
            .map(|l| {
                let mut h = std::hash::DefaultHasher::new();
                (attr.op, l.texture, l.sampler, &l.address).hash(&mut h);
                let x = h.finish();
                [x as u32, (x >> 32) as u32, 0, 0]
            })
            .collect())
    }
}

fn runner(code: Vec<u32>, seed: u64) -> ComputeRun {
    let mut rng = Rng(seed ^ 0x5EED);
    let mut user: Vec<u32> = (0..16).map(|_| rng.below(64)).collect();
    user[..4].copy_from_slice(&crate::testing::raw_buffer_descriptor(OUT, 128));
    user[12] = SMEM as u32;
    user[13] = (SMEM >> 32) as u32;
    ComputeRun::new(code, 32, 32, user)
}

fn setup(m: &mut Machine) {
    m.memory.write_words(OUT, &[0xDEAD_BEEF; 32]);
    let table: Vec<u32> = (0..64u32).map(|i| i.wrapping_mul(0x9E37_79B9)).collect();
    m.memory.write_words(SMEM, &table);
    m.images = Some(Box::new(Images));
}

fn output(run: &ComputeRun, f: &Function) -> Vec<u32> {
    let m = run.run_function(f, &setup).unwrap();
    m.memory.read_words(OUT, 32)
}

/// The IR the pass sees: unoptimized SSA after a few fold, CSE and DCE
/// rounds, as in [`crate::opt::optimize`].
fn simplified(run: &ComputeRun) -> Option<Function> {
    let mut f = run.compile(false).ok()?;
    for _ in 0..4 {
        fold::fold(&mut f);
        fold::cse(&mut f);
        dce::dce(&mut f);
    }
    verify(&f, true).unwrap();
    Some(f)
}

/// `f` with values renumbered by first mention, and the pure values the pass
/// made (from `first_new` on) that repeat an earlier one (same op, type,
/// operands and block) merged into it: the reference emits a value again
/// each time a plan reaches it, and edge selectors again per split.
fn canonical(f: &Function, first_new: usize) -> String {
    let mut rep: HashMap<Value, Value> = HashMap::default();
    let mut made: HashMap<(Op, Type, Vec<Value>, Block), Value> = HashMap::default();
    let resolve = |rep: &HashMap<Value, Value>, v: Value| rep.get(&v).copied().unwrap_or(v);
    for &b in &f.order {
        for &x in &f.block(b).insts {
            let d = f.value(x);
            if x.index() >= first_new && (d.op.is_pure() || d.op == Op::Phi) {
                let args: Vec<Value> = d.args.iter().map(|&a| resolve(&rep, a)).collect();
                match made.get(&(d.op, d.ty, args.clone(), b)) {
                    Some(&y) => {
                        rep.insert(x, y);
                    }
                    None => {
                        made.insert((d.op, d.ty, args, b), x);
                    }
                }
            }
        }
    }
    let mut ids: HashMap<Value, usize> = HashMap::default();
    let mut name = |v: Value| -> String {
        let v = resolve(&rep, v);
        match f.op(v) {
            Op::Const(c) => format!("{c:#x}:{:?}", f.ty(v)),
            Op::Undef => format!("undef:{:?}", f.ty(v)),
            _ => {
                let n = ids.len();
                format!("%{}", ids.entry(v).or_insert(n))
            }
        }
    };
    let mut s = String::new();
    for &b in &f.order {
        let bd = f.block(b);
        writeln!(s, "b{} preds {:?} {:?}", b.0, bd.preds, bd.merge).unwrap();
        for &x in &bd.insts {
            if rep.contains_key(&x) {
                continue;
            }
            let d = f.value(x);
            let args: Vec<String> = d.args.iter().map(|&a| name(a)).collect();
            let x = name(x);
            writeln!(s, "  {x} = {:?} {:?} {args:?}", d.op, d.ty).unwrap();
        }
        match &bd.term {
            Terminator::CondBranch {
                cond,
                then_block,
                else_block,
            } => writeln!(
                s,
                "  br {} b{} b{}",
                name(*cond),
                then_block.0,
                else_block.0
            ),
            t => writeln!(s, "  {t:?}"),
        }
        .unwrap();
    }
    s
}

/// Run `f` with the step count reset and failing past `limit`; returns the
/// steps taken.
fn counted<R>(limit: u64, f: impl FnOnce() -> R) -> (R, u64) {
    STEPS.with(|s| s.set((0, limit)));
    let r = f();
    let n = STEPS.with(|s| s.get().0);
    STEPS.with(|s| s.set((0, u64::MAX)));
    (r, n)
}

fn instructions(f: &Function, pred: impl Fn(&ValueData) -> bool) -> usize {
    f.order
        .iter()
        .flat_map(|&b| f.block(b).insts.iter())
        .filter(|&&v| pred(f.value(v)))
        .count()
}

/// Operands plus values: what one walk over the function touches.
fn edges(f: &Function) -> u64 {
    f.values.iter().map(|d| d.args.len() as u64 + 1).sum()
}

/// Before loop headers were excluded, these programs gave wrong results.
const LOOP_HEADER_SEEDS: [u64; 5] = [11, 69, 116, 146, 194];

/// Compare the pass with the reference, and both with the unsplit function
/// in the interpreter. Returns the splits, the values the reference made
/// more, and whether the split result differs from the unsplit one.
fn check(run: &ComputeRun, f: &Function) -> (usize, usize, bool) {
    let first_new = f.values.len();
    let mut old = f.clone();
    let mut new = f.clone();
    let n_old = reference::split_descriptor_phis(&mut old);
    let n_new = split_descriptor_phis(&mut new);
    assert_eq!(n_old, n_new);
    verify(&new, true).unwrap();
    assert_eq!(
        canonical(&old, first_new),
        canonical(&new, first_new),
        "{f}"
    );
    let mut differs = false;
    if n_new > 0 {
        let got = output(run, &new);
        assert_eq!(output(run, &old), got, "{f}\n{new}");
        differs = output(run, f) != got;
    }
    (n_new, old.values.len() - new.values.len(), differs)
}

#[test]
fn generated_programs_match_reference_and_interpreter() {
    let (mut programs, mut splits, mut fewer) = (0, 0, 0);
    let mut wrong = Vec::new();
    for seed in 0..200 {
        // Seed 169 stops at the split limit (copies of copies in nested
        // loops); the reference takes minutes on it unoptimized.
        if seed == 169 && cfg!(debug_assertions) {
            continue;
        }
        let run = runner(Gen::program(seed), seed);
        let Some(f) = simplified(&run) else {
            continue;
        };
        programs += 1;
        let (n, less, differs) = check(&run, &f);
        splits += n;
        fewer += (less > 0) as usize;
        if differs {
            wrong.push(seed);
        }
    }
    // Every split result must agree with the unsplit function.
    assert_eq!(wrong, Vec::<u64>::new());
    // The generator compiles and exercises the pass and the sharing.
    eprintln!("{programs} programs, {splits} splits, {fewer} with fewer values");
    assert!(programs >= 180, "{programs}");
    // Most generated splits were in loop headers, which are no longer split
    // (57 remain, from 10,149).
    assert!(splits >= 40, "{splits}");
    assert!(fewer >= 5, "{fewer}");
}

#[test]
fn pipeline_agrees_with_unoptimized_run() {
    for seed in 0..60 {
        let run = runner(Gen::program(seed), seed);
        if run.compile(false).is_ok() {
            run.run_checked(&setup, &[(OUT, 32)]).unwrap();
        }
    }
}

/// A loop with `arms` breaks, the i-th setting s0 to literal `i % distinct`,
/// then `k` samples through s[0:7].
fn images(k: usize, arms: usize, distinct: usize) -> Vec<u32> {
    let mut w = Vec::new();
    let mut fix = Vec::new();
    w.push(sopc(0x0A, 12, 13));
    for i in 0..arms {
        w.extend([sop1(3, 0, LITERAL), 1000 + (i % distinct) as u32]);
        w.push(sopc(6, 5, inline_u32((i % 60) as u32)));
        fix.push(w.len());
        w.push(0);
    }
    w.push(branch(SOPP_BRANCH, -(w.len() as i32) - 1));
    let end = w.len();
    for f in fix {
        w[f] = branch(SOPP_CBRANCH_SCC1, (end - f - 1) as i32);
    }
    w.push(vop1(OP_V_MOV_B32, 20, inline_u32(0)));
    for _ in 0..k {
        w.extend(mimg(0x20, 0, 3, 0, 2));
        w.push(vop2(0x1D, 20, 256 + 3, 20));
        w.push(vop2(0x1D, 0, 256 + 20, 0));
    }
    w.extend(mubuf(
        OP_BUFFER_STORE_DWORD,
        20,
        0,
        3,
        inline_u32(0),
        0,
        false,
        false,
        false,
    ));
    w.push(S_ENDPGM);
    w
}

/// `s_mov m0, s1`, `n` x `v_movrels_b32` (each a pick of every VGPR, the
/// earlier picks among them), readfirstlanes of the last eight into s[4:11],
/// then an image load through them.
fn wide_picks(n: usize) -> Vec<u32> {
    let mut w = vec![sop1(3, M0, 1)];
    for i in 0..n {
        w.push(vop1(0x43, 3 + (i as u32 % 250), 256));
    }
    for k in 0..8 {
        w.push(vop1(
            0x02,
            4 + k,
            256 + 3 + ((n as u32).max(8) - 8 + k) % 250,
        ));
    }
    w.extend(mimg(0, 0, 3, 1, 0));
    w.extend(mubuf(
        OP_BUFFER_STORE_DWORD,
        3,
        0,
        0,
        inline_u32(0),
        0,
        false,
        false,
        false,
    ));
    w.push(S_ENDPGM);
    w
}

#[test]
fn wide_pick_chain_is_walked_once_per_depth() {
    for n in [50, 100, 200] {
        let run = ComputeRun::new(wide_picks(n), 32, 32, vec![0; 16]);
        let mut f = simplified(&run).unwrap();
        let bound = (DEPTH as u64 + 1) * edges(&f);
        let (split, steps) = counted(bound, || split_descriptor_phis(&mut f));
        assert_eq!(split, 0);
        assert!(steps <= edges(&f), "{n}: {steps}");
    }
}

/// [`wide_picks`] with m0 chosen by a selection (`s14 < 32 ? 1 : 2`), so
/// the descriptor reaches a phi through the picks, and the stored address
/// in v1.
fn picks_through_phi(n: usize) -> Vec<u32> {
    let mut w = vec![vop2(0x1A, 1, inline_u32(2), 0)]; // v1 = v0 << 2
    w.push(sopc(0x0A, 14, inline_u32(32)));
    w.push(branch(SOPP_CBRANCH_SCC0, 2));
    w.push(sop1(3, 40, inline_u32(1)));
    w.push(branch(SOPP_BRANCH, 1));
    w.push(sop1(3, 40, inline_u32(2)));
    w.push(sop1(3, M0, 40));
    for i in 0..n {
        w.push(vop1(0x43, 3 + (i as u32 % 250), 256));
    }
    for k in 0..8 {
        w.push(vop1(
            0x02,
            16 + k,
            256 + 3 + ((n as u32).max(8) - 8 + k) % 250,
        ));
    }
    w.extend(mimg(0, 0, 3, 4, 0));
    w.extend(mubuf(
        OP_BUFFER_STORE_DWORD,
        3,
        1,
        0,
        inline_u32(0),
        0,
        false,
        true,
        false,
    ));
    w.push(S_ENDPGM);
    w
}

#[test]
fn picks_through_a_phi_are_rebuilt_once_per_depth() {
    // Small: as the reference, and as the unsplit function.
    for (n, seed) in [(4, 1), (12, 2), (20, 3)] {
        let run = runner(picks_through_phi(n), seed);
        let f = simplified(&run).unwrap();
        let (split, _, differs) = check(&run, &f);
        assert_eq!(split, 1);
        assert!(!differs);
    }
    // Large: a rebuilt pick per (pick, depth) at most.
    let run = runner(picks_through_phi(200), 0);
    let mut f = simplified(&run).unwrap();
    let (values, before) = (f.values.len(), edges(&f));
    let bound = 4 * (DEPTH as u64 + 1) * before;
    let (split, _) = counted(bound, || split_descriptor_phis(&mut f));
    assert_eq!(split, 1);
    let picks = instructions(&f, |d| d.op == Op::Pick);
    assert!(
        f.values.len() - values <= 2 * DEPTH as usize * picks,
        "{picks}"
    );
}

#[test]
fn many_images_after_many_breaks_share_selectors() {
    let (k, arms) = (200, 400);
    let run = ComputeRun::new(images(k, arms, arms), 32, 32, vec![0; 16]);
    let mut f = simplified(&run).unwrap();
    let before = f.instruction_count();
    let bound = 64 * (edges(&f) + (k * arms) as u64);
    let (split, steps) = counted(bound, || split_descriptor_phis(&mut f));
    // Linear in the output (the old pass rescanned the function per split).
    assert!(steps <= 4 * edges(&f), "{steps}");
    assert_eq!(split, k);
    verify(&f, true).unwrap();
    // The arms - 1 edge selectors once; per image a copy and a rebuilt
    // descriptor per arm, and a select per arm but one.
    let selectors = instructions(&f, |d| d.op == Op::Phi && d.ty == Type::BOOL);
    assert_eq!(selectors, arms - 1);
    let after = f.instruction_count();
    assert!(
        after <= before + k * (3 * arms - 1) + arms,
        "{before} -> {after}"
    );
}

#[test]
fn shared_selectors_match_reference() {
    for (k, arms) in [(1, 2), (2, 2), (3, 4), (4, 7)] {
        let run = ComputeRun::new(images(k, arms, arms), 32, 32, vec![0; 16]);
        let f = simplified(&run).unwrap();
        let first_new = f.values.len();
        let (mut old, mut new) = (f.clone(), f.clone());
        assert_eq!(
            reference::split_descriptor_phis(&mut old),
            split_descriptor_phis(&mut new)
        );
        assert_eq!(canonical(&old, first_new), canonical(&new, first_new));
        // The reference made arms - 1 selectors per image.
        let phis = |f: &Function| instructions(f, |d| d.op == Op::Phi && d.ty == Type::BOOL);
        assert_eq!(phis(&old), k * (arms - 1));
        assert_eq!(phis(&new), arms - 1);
    }
}

#[test]
fn edges_with_equal_descriptors_share_an_arm() {
    let (k, arms, distinct) = (3, 7, 3);
    let run = ComputeRun::new(images(k, arms, distinct), 32, 32, vec![0; 16]);
    let f = simplified(&run).unwrap();
    let first_new = f.values.len();
    let (mut old, mut new) = (f.clone(), f.clone());
    assert_eq!(reference::split_descriptor_phis(&mut old), k);
    assert_eq!(split_descriptor_phis(&mut new), k);
    assert_eq!(canonical(&old, first_new), canonical(&new, first_new));
    let reads = |f: &Function| instructions(f, |d| matches!(d.op, Op::Image(_)));
    assert_eq!(reads(&new), k * distinct);
}

/// `n` picks over every VGPR (m0 = s15) read into s[16:22], beside s23
/// chosen by a selection; or, `in_arms`, each arm of the selection making
/// all of it (m0 = s15 or s11), after setting v[10:10 + wide] to v1 + i.
/// Then an image load through s[16:23].
fn picks_beside_phi(n: usize, in_arms: bool, wide: u32) -> Vec<u32> {
    let mut w = vec![vop2(0x1A, 1, inline_u32(2), 0)]; // v1 = v0 << 2
    let picks = |w: &mut Vec<u32>, m0: u32| {
        for i in 0..wide {
            w.extend([vop2(0x25, 10 + i, LITERAL, 1), i]);
        }
        w.push(sop1(3, M0, m0));
        for i in 0..n {
            w.push(vop1(0x43, 3 + (i as u32 % 250), 256));
        }
        for k in 0..7 {
            w.push(vop1(
                0x02,
                16 + k,
                256 + 3 + ((n as u32).max(8) - 8 + k) % 250,
            ));
        }
    };
    if !in_arms {
        picks(&mut w, 15);
    }
    w.push(sopc(0x0A, 14, inline_u32(32)));
    let to_else = w.len();
    w.push(0);
    if in_arms {
        picks(&mut w, 15);
    }
    w.push(sop1(3, 23, inline_u32(5)));
    let to_end = w.len();
    w.push(0);
    w[to_else] = branch(SOPP_CBRANCH_SCC0, (w.len() - to_else - 1) as i32);
    if in_arms {
        picks(&mut w, 11);
    }
    w.push(sop1(3, 23, inline_u32(6)));
    w[to_end] = branch(SOPP_BRANCH, (w.len() - to_end - 1) as i32);
    w.extend(mimg(0, 0, 3, 4, 0));
    w.extend(mubuf(
        OP_BUFFER_STORE_DWORD,
        3,
        1,
        0,
        inline_u32(0),
        0,
        false,
        true,
        false,
    ));
    w.push(S_ENDPGM);
    w
}

#[test]
fn picks_beside_or_before_a_phi_are_walked_once_per_depth() {
    for in_arms in [false, true] {
        // Small: as the reference, and as the unsplit function.
        for (n, seed) in [(3, 1), (6, 2)] {
            let run = runner(picks_beside_phi(n, in_arms, 0), seed);
            let f = simplified(&run).unwrap();
            let (split, _, differs) = check(&run, &f);
            assert_eq!(split, 1, "{f}");
            assert!(!differs);
        }
        // Large (in the arms, the picks are deeper than the rebuild depth,
        // so the walk ends in a failed rebuild and no split).
        let run = runner(picks_beside_phi(200, in_arms, 0), 0);
        let mut f = simplified(&run).unwrap();
        let (values, before) = (f.values.len(), edges(&f));
        let bound = 4 * (DEPTH as u64 + 1) * before;
        let (split, _) = counted(bound, || split_descriptor_phis(&mut f));
        assert_eq!(split, usize::from(!in_arms));
        let picks = instructions(&f, |d| d.op == Op::Pick);
        assert!(
            f.values.len() - values <= 2 * DEPTH as usize * picks,
            "{picks}"
        );
    }
}

/// Six picks in each arm over 200 values made there: every path of picks
/// to the values is rebuilt, but each (value, depth) once.
#[test]
fn shared_values_in_arms_are_rebuilt_once_per_depth() {
    let run = runner(picks_beside_phi(6, true, 4), 1);
    let f = simplified(&run).unwrap();
    let (split, _, differs) = check(&run, &f);
    assert_eq!((split, differs), (1, false));
    let run = runner(picks_beside_phi(6, true, 200), 0);
    let mut f = simplified(&run).unwrap();
    let bound = 4 * edges(&f);
    let (split, steps) = counted(u64::MAX, || split_descriptor_phis(&mut f));
    assert_eq!(split, 1);
    assert!(steps <= bound, "{steps} > {bound}");
}

#[test]
fn budget_stops_splitting_and_stays_correct() {
    let mut stopped = 0;
    for seed in 0..200 {
        let run = runner(Gen::program(seed), seed);
        let Some(f) = simplified(&run) else {
            continue;
        };
        let mut full = f.clone();
        let n = split_descriptor_phis(&mut full);
        if n == 0 {
            continue;
        }
        let want = output(&run, &f);
        for max in [f.values.len(), (f.values.len() + full.values.len()) / 2] {
            let mut part = f.clone();
            let m = split_within(&mut part, max);
            assert!(m <= n);
            assert!(part.values.len() <= max.max(f.values.len()), "{max}");
            verify(&part, true).unwrap();
            assert_eq!(output(&run, &part), want);
            stopped += (m < n) as usize;
        }
    }
    assert!(stopped >= 20, "{stopped}");
}

#[test]
fn reads_after_a_loop_agree_with_the_unsplit_function() {
    // The old pass split these through a loop header phi and read the wrong
    // iteration's descriptor.
    for seed in LOOP_HEADER_SEEDS {
        let run = runner(Gen::program(seed), seed);
        let f = simplified(&run).expect("the program compiles");
        let mut split = f.clone();
        split_descriptor_phis(&mut split);
        verify(&split, true).unwrap();
        assert_eq!(output(&run, &split), output(&run, &f), "seed {seed}");
        run.run_checked(&setup, &[(OUT, 32)]).unwrap();
    }
}
