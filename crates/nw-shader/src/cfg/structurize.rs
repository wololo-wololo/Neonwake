// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! Structurizer: turns a reducible [`Cfg`] into a region tree whose
//! constructs map one-to-one onto SPIR-V structured control flow.
//!
//! 1. Analyses: reverse post-order, dominators, back edges, loop headers,
//!    merge nodes (two or more forward in-edges); irreducible graphs take
//!    the dispatcher form below instead.
//! 2. Translation over the dominator tree into nested labelled blocks,
//!    loops and multi-level branches: every merge node is placed after the
//!    code of its immediate dominator inside a labelled block, every other
//!    node is inlined at its single forward predecessor's branch, and loop
//!    headers open a loop (Ramsey, "Beyond Relooper", 2022).
//! 3. Lowering to SPIR-V shapes: a branch to the end of a labelled block in
//!    the same loop skips the rest of the sequences in between, which is
//!    expressed by moving the remaining code into the other arm of the `if`
//!    when that arm falls through (no variable), else by a goto variable set
//!    at the branch and tested by a guard selection. A branch out of a loop
//!    (to a block further out, or to an outer loop's continue) sets a goto
//!    variable, breaks, and is re-dispatched after the loop ("junction").
//!    Loops get a dedicated empty header and a continue block when emitted
//!    (canonical form), so a back edge from anywhere in the body is a
//!    `Continue`. The dispatches after loops and the guard selections are
//!    the only parts that can grow faster than the graph, so they are counted
//!    as they are built, and stop at [`MAX_LOWERED_VALUES`] and
//!    [`MAX_NESTING`].
//! 4. Clean-up: goto variables never tested are dropped with their
//!    assignments; empty selections disappear.
//!
//! Merge tails that only lead to the program end are cloned per predecessor
//! (under a SPIR-V word budget) when that removes goto variables.
//!
//! An irreducible graph is not restructured: it becomes a dispatcher, one
//! loop around a selection per block keyed by a state variable that holds
//! the next block to run. Each block sets the state to its successor and
//! continues the loop; a block ending the program returns.

use super::dom::{self, NONE};
use super::graph::{BasicBlock, BranchCond, Cfg, CfgError, Exit, MAX_BLOCKS};
use std::collections::{BTreeSet, HashMap};
use std::fmt;

/// Goto variable index.
pub type FlagId = u32;

/// A selection condition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cond {
    /// The branch condition of CFG block `block` (evaluated right after its
    /// code).
    Branch {
        block: usize,
        cond: BranchCond,
    },
    Flag(FlagId),
    /// The dispatcher state names CFG block `n`.
    State(u32),
    Not(Box<Cond>),
    Or(Vec<Cond>),
}

impl Cond {
    fn negate(self) -> Cond {
        match self {
            Cond::Not(c) => *c,
            c => Cond::Not(Box::new(c)),
        }
    }

    fn flags(&self, out: &mut BTreeSet<FlagId>) {
        match self {
            Cond::Branch { .. } | Cond::State(_) => {}
            Cond::Flag(f) => {
                out.insert(*f);
            }
            Cond::Not(c) => c.flags(out),
            Cond::Or(cs) => cs.iter().for_each(|c| c.flags(out)),
        }
    }
}

/// Region tree node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    /// The (non-branch) instructions of a CFG block.
    Code(usize),
    Seq(Vec<Node>),
    /// Selection; the merge follows it.
    If {
        cond: Cond,
        then_branch: Box<Node>,
        else_branch: Box<Node>,
    },
    /// Loop: the body repeats on `Continue`; falling off the body's end or
    /// `Break` leaves it.
    Loop(Box<Node>),
    /// Leave the innermost loop.
    Break,
    /// Next iteration of the innermost loop.
    Continue,
    /// End of program.
    Return,
    /// Assign a goto variable.
    SetFlag(FlagId, bool),
    /// Assign the dispatcher state (the next CFG block to run).
    SetState(u32),
}

impl Node {
    /// Deepest nesting of selections and loops. Takes linear time, and doesn't
    /// recurse.
    pub(super) fn nesting(&self) -> usize {
        let mut deepest = 0;
        let mut work = vec![(self, 0)];
        while let Some((node, depth)) = work.pop() {
            deepest = deepest.max(depth);
            match node {
                Node::Seq(items) => work.extend(items.iter().map(|item| (item, depth))),
                Node::If {
                    then_branch,
                    else_branch,
                    ..
                } => work.extend([(&**then_branch, depth + 1), (&**else_branch, depth + 1)]),
                Node::Loop(body) => work.push((body, depth + 1)),
                _ => {}
            }
        }
        deepest
    }

    fn empty() -> Node {
        Node::Seq(Vec::new())
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Node::Seq(v) if v.iter().all(Node::is_empty))
    }

    /// Visit every node.
    pub fn walk(&self, f: &mut impl FnMut(&Node)) {
        f(self);
        match self {
            Node::Seq(v) => v.iter().for_each(|n| n.walk(f)),
            Node::If {
                then_branch,
                else_branch,
                ..
            } => {
                then_branch.walk(f);
                else_branch.walk(f);
            }
            Node::Loop(b) => b.walk(f),
            _ => {}
        }
    }
}

/// Structurizer result.
#[derive(Clone, Debug)]
pub struct Structured {
    /// The graph the tree refers to (with cloned tails appended).
    pub cfg: Cfg,
    pub tree: Node,
    /// Goto variables `0..flag_count` (some may be unused).
    pub flag_count: u32,
    pub stats: StructureStats,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StructureStats {
    pub loops: u32,
    pub selections: u32,
    /// Goto variables remaining after clean-up.
    pub goto_variables: u32,
    pub cloned_blocks: u32,
    pub cloned_words: u32,
    /// The graph is irreducible and runs through a dispatcher loop.
    pub dispatcher: bool,
    /// IR values counted against [`MAX_LOWERED_VALUES`].
    pub lowered_values: u32,
}

/// Per-clone and total clone budgets in estimated SPIR-V words.
pub const CLONE_WORD_LIMIT: u32 = 1024;
pub const CLONE_WORD_FLOOR: u32 = 256;

/// Deepest nesting of selections and loops. Translating and dropping the tree
/// are recursive on the caller's stack, so deeper trees are rejected. A loop in
/// the program can take two levels. In debug builds with a 1 MiB stack, 198
/// levels worked and 298 overflowed, so this is about half of what worked.
pub const MAX_NESTING: usize = 512;

/// Most IR values that the lowered loop dispatches and guard selections may
/// need. Lowering counts only values that translating the cleaned-up tree is
/// certain to create (see `Lowerer::spend`), so a tree over this budget
/// would go over [`crate::translate::MAX_IR_VALUES`] anyway.
pub const MAX_LOWERED_VALUES: usize = crate::translate::MAX_IR_VALUES;

/// Limits of one structurizer run. Tests lower them.
#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    pub(super) nesting: usize,
    pub(super) values: usize,
}

pub(super) const LIMITS: Limits = Limits {
    nesting: MAX_NESTING,
    values: MAX_LOWERED_VALUES,
};

/// Structurize `cfg`: a reducible graph becomes nested structured
/// constructs, an irreducible one a dispatcher loop.
pub fn structurize(cfg: &Cfg) -> Result<Structured, CfgError> {
    if cfg.check_reducible().is_err() {
        return Ok(dispatcher(cfg));
    }
    crate::stack::with_large_stack(|| {
        let structured = structurize_impl(cfg, LIMITS)?;
        // A rejected tree is dropped here, on this large stack.
        if structured.tree.nesting() > MAX_NESTING {
            return Err(CfgError::TooDeep);
        }
        Ok(structured)
    })
    .map_err(|_| CfgError::NoLargeStack)?
}

pub(super) fn structurize_impl(cfg: &Cfg, limits: Limits) -> Result<Structured, CfgError> {
    let plain = run(cfg.clone(), limits);
    if plain.as_ref().is_ok_and(|p| p.stats.goto_variables == 0) {
        return plain;
    }
    // A plain run over a limit is still tried with clones, which could have
    // replaced it.
    let (cloned, blocks, words) = clone_terminal_tails(cfg);
    if blocks == 0 {
        return plain;
    }
    // Cloning is optional, so ignore a result that is nested too deeply.
    let Ok(mut with_clones) = run(cloned, limits) else {
        return plain;
    };
    if with_clones.tree.nesting() > limits.nesting {
        return plain;
    }
    with_clones.stats.cloned_blocks = blocks;
    with_clones.stats.cloned_words = words;
    match plain {
        Ok(plain) if plain.stats.goto_variables <= with_clones.stats.goto_variables => Ok(plain),
        // Past a limit, the plain tree would have been rejected after it was
        // chosen: it is too deep, or too big to translate.
        _ => Ok(with_clones),
    }
}

pub(super) fn run(cfg: Cfg, limits: Limits) -> Result<Structured, CfgError> {
    let analysis = Analysis::new(&cfg);
    let w = analysis.do_tree(cfg.entry);
    // Lowering and clean-up keep every loop, and can take quadratic time on
    // deep nests, so reject those first.
    let loops = w.loop_nesting();
    if loops > limits.nesting {
        return Err(CfgError::TooDeep);
    }
    let mut lowerer = Lowerer {
        frames: Vec::new(),
        open: HashMap::new(),
        loops: Vec::new(),
        flags: HashMap::new(),
        exit_of: Vec::new(),
        values: 0,
        limits,
    };
    let (tree, _) = lowerer.lower(&w)?;
    let flag_count = lowerer.exit_of.len() as u32;
    let lowered_values = lowerer.values as u32;
    let tree = cleanup(tree);
    debug_assert!(loops <= tree.nesting());
    let mut stats = StructureStats::default();
    let mut used = BTreeSet::new();
    tree.walk(&mut |n| match n {
        Node::Loop(_) => stats.loops += 1,
        Node::If { cond, .. } => {
            stats.selections += 1;
            cond.flags(&mut used);
        }
        _ => {}
    });
    stats.goto_variables = used.len() as u32;
    stats.lowered_values = lowered_values;
    Ok(Structured {
        cfg,
        tree,
        flag_count,
        stats,
    })
}

/// Dispatcher form of an irreducible graph:
///
/// ```text
/// state = entry
/// loop {
///     if state == b { code(b); state = successor(b); continue }   // per block
///     ...
///     break
/// }
/// ```
///
/// A block ending the program returns from inside the loop.
pub fn dispatcher(cfg: &Cfg) -> Structured {
    let goto = |t: usize| Node::Seq(vec![Node::SetState(t as u32), Node::Continue]);
    let mut cases = Vec::with_capacity(cfg.blocks.len() + 1);
    for (b, block) in cfg.blocks.iter().enumerate() {
        let next = match block.exit {
            Exit::Return => Node::Return,
            Exit::Branch(t) => goto(t),
            Exit::Cond {
                cond,
                taken,
                fallthrough,
            } => Node::If {
                cond: Cond::Branch { block: b, cond },
                then_branch: Box::new(goto(taken)),
                else_branch: Box::new(goto(fallthrough)),
            },
        };
        cases.push(Node::If {
            cond: Cond::State(b as u32),
            then_branch: Box::new(Node::Seq(vec![Node::Code(b), next])),
            else_branch: Box::new(Node::empty()),
        });
    }
    // No block matched: the state is always a block, so this is not reached.
    cases.push(Node::Break);
    let tree = Node::Seq(vec![
        Node::SetState(cfg.entry as u32),
        Node::Loop(Box::new(Node::Seq(cases))),
    ]);
    let stats = StructureStats {
        loops: 1,
        selections: cfg.blocks.len() as u32,
        dispatcher: true,
        ..Default::default()
    };
    Structured {
        cfg: cfg.clone(),
        tree,
        flag_count: 0,
        stats,
    }
}

/// Clone linear tails ending the program (no successors at the end) that
/// have several predecessors, within the word budget.
fn clone_terminal_tails(cfg: &Cfg) -> (Cfg, u32, u32) {
    let mut cfg = cfg.clone();
    let total: u32 = cfg.blocks.iter().map(|b| b.words).sum();
    let per_clone = CLONE_WORD_LIMIT.min(CLONE_WORD_FLOOR.max(total / 8));
    let mut budget = CLONE_WORD_FLOOR.max(total / 4);
    let (mut cloned_blocks, mut cloned_words) = (0, 0);
    let original = cfg.blocks.len();
    // Kept up to date below, including for clones.
    let mut preds = dom::predecessors(&cfg.successors());
    for m in 0..original {
        if preds[m].len() < 2 || m == cfg.entry {
            continue;
        }
        // Linear chain m -> ... -> return, each later node with one pred.
        let mut chain = vec![m];
        let mut ok = true;
        let mut at = m;
        loop {
            match cfg.blocks[at].exit {
                Exit::Return => break,
                // This can't loop: that would give a block in the chain
                // another predecessor, and `m` already has two.
                Exit::Branch(t) if preds[t].len() == 1 => {
                    chain.push(t);
                    at = t;
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        let words: u32 = chain.iter().map(|&b| cfg.blocks[b].words.max(1)).sum();
        if words > per_clone {
            continue;
        }
        for p in preds[m].split_off(1) {
            if words > budget || cfg.blocks.len() + chain.len() > MAX_BLOCKS {
                preds[m].push(p);
                continue;
            }
            budget -= words;
            let base = cfg.blocks.len();
            for (k, &b) in chain.iter().enumerate() {
                let mut copy: BasicBlock = cfg.blocks[b].clone();
                copy.origin = cfg.blocks[b].origin;
                if let Exit::Branch(_) = copy.exit {
                    copy.exit = Exit::Branch(base + k + 1);
                }
                cfg.blocks.push(copy);
                preds.push(vec![if k == 0 { p } else { base + k - 1 }]);
            }
            cfg.blocks[p].exit.retarget(m, base);
            cloned_blocks += chain.len() as u32;
            cloned_words += words;
        }
    }
    (cfg, cloned_blocks, cloned_words)
}

// ---------------------------------------------------------------------------
// Step 2: labelled-block tree
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Target {
    /// End of the labelled block followed by node `y`.
    Exit(usize),
    /// Restart of the loop headed by `h`.
    Continue(usize),
}

#[derive(Clone, Debug)]
enum W {
    Code(usize),
    Seq(Vec<W>),
    If(Cond, Box<W>, Box<W>),
    Block(usize, Box<W>),
    Loop(usize, Box<W>),
    Br(Target),
    Return,
}

impl W {
    /// Deepest nesting of loops. Takes linear time, and doesn't recurse.
    fn loop_nesting(&self) -> usize {
        let mut deepest = 0;
        let mut work = vec![(self, 0)];
        while let Some((w, depth)) = work.pop() {
            deepest = deepest.max(depth);
            match w {
                W::Seq(items) => work.extend(items.iter().map(|item| (item, depth))),
                W::If(_, a, b) => work.extend([(&**a, depth), (&**b, depth)]),
                W::Block(_, body) => work.push((body, depth)),
                W::Loop(_, body) => work.push((body, depth + 1)),
                W::Code(_) | W::Br(_) | W::Return => {}
            }
        }
        deepest
    }
}

struct Analysis<'a> {
    cfg: &'a Cfg,
    rpo_index: Vec<usize>,
    children: Vec<Vec<usize>>,
    merge: Vec<bool>,
    loop_header: Vec<bool>,
    exit_child: Vec<bool>,
}

impl<'a> Analysis<'a> {
    fn new(cfg: &'a Cfg) -> Self {
        let succs = cfg.successors();
        let rpo = dom::reverse_post_order(&succs, cfg.entry);
        let mut rpo_index = vec![NONE; succs.len()];
        for (i, &b) in rpo.iter().enumerate() {
            rpo_index[b] = i;
        }
        let idom = dom::dominators(&succs, cfg.entry);
        let children = dom::dominator_children(&idom);
        let mut forward_in = vec![0u32; succs.len()];
        let mut loop_header = vec![false; succs.len()];
        for &b in &rpo {
            for &s in &succs[b] {
                if rpo_index[s] > rpo_index[b] {
                    forward_in[s] += 1;
                } else {
                    loop_header[s] = true;
                }
            }
        }
        let mut merge: Vec<bool> = forward_in.iter().map(|&n| n >= 2).collect();
        // A header's dominator-tree children outside its loop are loop exits;
        // they are placed after the loop, like merge nodes, instead of inside
        // it. A child inside the loop can't be in another loop within it: that
        // loop's header would come between the two in the dominator tree.
        let innermost = dom::innermost_loops(&dom::predecessors(&succs), &rpo, &rpo_index);
        let mut exit_child = vec![false; succs.len()];
        for &h in rpo.iter().filter(|&&h| loop_header[h]) {
            for &c in &children[h] {
                if innermost[c] != h {
                    exit_child[c] = true;
                    merge[c] = true;
                }
            }
        }
        Analysis {
            cfg,
            rpo_index,
            children,
            merge,
            loop_header,
            exit_child,
        }
    }

    fn do_tree(&self, x: usize) -> W {
        let by_rpo_desc = |mut v: Vec<usize>| {
            v.sort_by_key(|&y| std::cmp::Reverse(self.rpo_index[y]));
            v
        };
        if self.loop_header[x] {
            let inside = by_rpo_desc(
                self.children[x]
                    .iter()
                    .copied()
                    .filter(|&c| self.merge[c] && !self.exit_child[c])
                    .collect(),
            );
            let outside = by_rpo_desc(
                self.children[x]
                    .iter()
                    .copied()
                    .filter(|&c| self.exit_child[c])
                    .collect(),
            );
            let looped = W::Loop(x, Box::new(self.node_within(x, &inside)));
            self.wrap_followers(looped, &outside)
        } else {
            let ys = by_rpo_desc(
                self.children[x]
                    .iter()
                    .copied()
                    .filter(|&c| self.merge[c])
                    .collect(),
            );
            self.node_within(x, &ys)
        }
    }

    /// `inner` wrapped in labelled blocks followed by `ys` (highest RPO
    /// outermost).
    fn wrap_followers(&self, inner: W, ys: &[usize]) -> W {
        match ys.split_first() {
            Some((&y, rest)) => W::Seq(vec![
                W::Block(y, Box::new(self.wrap_followers(inner, rest))),
                self.do_tree(y),
            ]),
            None => inner,
        }
    }

    fn node_within(&self, x: usize, ys: &[usize]) -> W {
        match ys.split_first() {
            Some((&y, rest)) => W::Seq(vec![
                W::Block(y, Box::new(self.node_within(x, rest))),
                self.do_tree(y),
            ]),
            None => {
                let tail = match self.cfg.blocks[x].exit {
                    Exit::Return => W::Return,
                    Exit::Branch(t) => self.do_branch(x, t),
                    Exit::Cond {
                        cond,
                        taken,
                        fallthrough,
                    } => W::If(
                        Cond::Branch { block: x, cond },
                        Box::new(self.do_branch(x, taken)),
                        Box::new(self.do_branch(x, fallthrough)),
                    ),
                };
                W::Seq(vec![W::Code(x), tail])
            }
        }
    }

    fn do_branch(&self, from: usize, to: usize) -> W {
        if self.rpo_index[to] <= self.rpo_index[from] {
            W::Br(Target::Continue(to))
        } else if self.merge[to] {
            W::Br(Target::Exit(to))
        } else {
            self.do_tree(to)
        }
    }
}

// ---------------------------------------------------------------------------
// Step 3: lowering
// ---------------------------------------------------------------------------

/// Control summary of a lowered statement.
#[derive(Clone, Debug, Default)]
struct Sum {
    /// May complete normally.
    falls_through: bool,
    /// Labelled blocks (in the same loop) it may exit to by a pending
    /// goto variable.
    exits: BTreeSet<usize>,
}

impl Sum {
    fn normal() -> Sum {
        Sum {
            falls_through: true,
            exits: BTreeSet::new(),
        }
    }

    fn terminal() -> Sum {
        Sum {
            falls_through: false,
            exits: BTreeSet::new(),
        }
    }

    fn join(mut self, other: Sum) -> Sum {
        self.falls_through |= other.falls_through;
        merge_exits(&mut self.exits, other.exits);
        self
    }
}

/// Adds `from` to `into`, moving the smaller set into the larger one.
fn merge_exits(into: &mut BTreeSet<usize>, mut from: BTreeSet<usize>) {
    if into.len() < from.len() {
        std::mem::swap(into, &mut from);
    }
    into.extend(from);
}

enum Frame {
    Block(usize),
    Loop {
        header: usize,
        escapes: BTreeSet<Target>,
    },
}

impl Frame {
    /// The branch target that ends this frame.
    fn target(&self) -> Target {
        match self {
            Frame::Block(y) => Target::Exit(*y),
            Frame::Loop { header, .. } => Target::Continue(*header),
        }
    }
}

struct Lowerer {
    frames: Vec<Frame>,
    /// Index in `frames` of each open target. Each block is placed once, so
    /// a target has at most one frame.
    open: HashMap<Target, usize>,
    /// Indices of the loop frames, innermost last.
    loops: Vec<usize>,
    flags: HashMap<Target, FlagId>,
    /// For each goto variable, the labelled block it exits to (`None` for a
    /// loop continue).
    exit_of: Vec<Option<usize>>,
    /// IR values counted so far, see [`Lowerer::spend`].
    values: usize,
    limits: Limits,
}

impl Lowerer {
    fn flag(&mut self, t: Target) -> FlagId {
        if let Some(&f) = self.flags.get(&t) {
            return f;
        }
        let f = self.exit_of.len() as FlagId;
        self.exit_of.push(match t {
            Target::Exit(y) => Some(y),
            Target::Continue(_) => None,
        });
        self.flags.insert(t, f);
        f
    }

    fn push(&mut self, frame: Frame) {
        let at = self.frames.len();
        if let Frame::Loop { .. } = frame {
            self.loops.push(at);
        }
        let earlier = self.open.insert(frame.target(), at);
        debug_assert!(earlier.is_none(), "{:?} placed twice", frame.target());
        self.frames.push(frame);
    }

    fn pop(&mut self) -> Frame {
        let frame = self.frames.pop().expect("an open frame");
        if let Frame::Loop { .. } = frame {
            self.loops.pop();
        }
        self.open.remove(&frame.target());
        frame
    }

    /// Counts `values` IR values for the selections about to be built, and
    /// fails once the total passes the limit. Only values that translating
    /// the tree after clean-up is certain to create are counted:
    ///
    /// - A guard on `k` pending exits reads `k` goto variables, joins them
    ///   with `k - 1` ors and negates the result: `2k` values. It guards the
    ///   rest of a sequence, which starts with a block's code, so clean-up
    ///   keeps it.
    /// - Each selection of a loop's dispatch reads its goto variable: one
    ///   value. Its arm continues, breaks, or sets that same goto variable
    ///   (one more value). Because the selection tests the variable its arm
    ///   sets, clean-up keeps both.
    ///
    /// Everything else lowering builds is a few nodes for each node of the
    /// labelled-block tree, whose size is linear in the graph.
    fn spend(&mut self, values: usize) -> Result<(), CfgError> {
        self.values += values;
        if self.values > self.limits.values {
            return Err(CfgError::TooComplex);
        }
        Ok(())
    }

    fn lower(&mut self, w: &W) -> Result<(Node, Sum), CfgError> {
        Ok(match w {
            W::Code(b) => (Node::Code(*b), Sum::normal()),
            W::Return => (Node::Return, Sum::terminal()),
            W::Seq(items) => self.lower_seq(items)?,
            W::If(c, a, b) => {
                let (na, sa) = self.lower(a)?;
                let (nb, sb) = self.lower(b)?;
                (
                    Node::If {
                        cond: c.clone(),
                        then_branch: Box::new(na),
                        else_branch: Box::new(nb),
                    },
                    sa.join(sb),
                )
            }
            W::Block(y, body) => {
                self.push(Frame::Block(*y));
                let (n, mut sum) = self.lower(body)?;
                self.pop();
                if sum.exits.remove(y) {
                    sum.falls_through = true;
                }
                let node = match self.flags.get(&Target::Exit(*y)) {
                    Some(&f) => Node::Seq(vec![Node::SetFlag(f, false), n]),
                    None => n,
                };
                (node, sum)
            }
            W::Loop(h, body) => self.lower_loop(*h, body)?,
            W::Br(t) => self.lower_branch(*t),
        })
    }

    fn lower_loop(&mut self, h: usize, body: &W) -> Result<(Node, Sum), CfgError> {
        self.push(Frame::Loop {
            header: h,
            escapes: BTreeSet::new(),
        });
        let (n, sum) = self.lower(body)?;
        let Frame::Loop { escapes, .. } = self.pop() else {
            unreachable!()
        };
        debug_assert!(sum.exits.is_empty(), "loop body leaks block exits");
        let body = match self.flags.get(&Target::Continue(h)) {
            Some(&f) => Node::Seq(vec![Node::SetFlag(f, false), n]),
            None => n,
        };
        let mut out = vec![Node::Loop(Box::new(body))];
        let sum = if sum.falls_through {
            Sum::normal()
        } else {
            Sum::terminal()
        };
        if escapes.is_empty() {
            return Ok((Node::Seq(out), sum));
        }
        // Dispatch after the loop: a chain of selections, each in the
        // previous one's else arm. It is exhaustive (the last arm needs no
        // selection) unless the body can also fall off. Clean-up keeps every
        // selection (see `spend`) and every enclosing loop, so check the
        // nesting the chain is certain to reach before building it.
        let selections = escapes.len() - usize::from(!sum.falls_through);
        if self.loops.len() + selections > self.limits.nesting {
            return Err(CfgError::TooDeep);
        }
        let arms: Vec<(Target, Node, Sum)> = escapes
            .into_iter()
            .map(|t| {
                let (n, s) = self.lower_branch(t);
                (t, n, s)
            })
            .collect();
        // The chain is built from the end, so the bare arm is the last one.
        let values = arms[..selections]
            .iter()
            .map(|(_, n, _)| 1 + usize::from(!matches!(n, Node::Continue)))
            .sum();
        self.spend(values)?;
        let mut chain: Option<(Node, Sum)> = if sum.falls_through {
            Some((Node::empty(), Sum::normal()))
        } else {
            None
        };
        for (t, n, s) in arms.into_iter().rev() {
            chain = Some(match chain {
                None => (n, s),
                Some((rest, rs)) => {
                    let f = self.flag(t);
                    (
                        Node::If {
                            cond: Cond::Flag(f),
                            then_branch: Box::new(n),
                            else_branch: Box::new(rest),
                        },
                        s.join(rs),
                    )
                }
            });
        }
        let (dispatch, sum) = chain.unwrap();
        out.push(dispatch);
        Ok((Node::Seq(out), sum))
    }

    fn lower_branch(&mut self, t: Target) -> (Node, Sum) {
        let Some(&at) = self.open.get(&t) else {
            panic!("branch target {t:?} has no enclosing frame");
        };
        // Innermost loop between here and the target frame, if any.
        match self.loops.last() {
            Some(&l) if l > at => self.escape(l, t),
            _ => match t {
                Target::Exit(z) => {
                    let f = self.flag(t);
                    (
                        Node::SetFlag(f, true),
                        Sum {
                            falls_through: false,
                            exits: [z].into_iter().collect(),
                        },
                    )
                }
                Target::Continue(_) => (Node::Continue, Sum::terminal()),
            },
        }
    }

    fn escape(&mut self, loop_frame: usize, t: Target) -> (Node, Sum) {
        if let Frame::Loop { escapes, .. } = &mut self.frames[loop_frame] {
            escapes.insert(t);
        }
        let f = self.flag(t);
        (
            Node::Seq(vec![Node::SetFlag(f, true), Node::Break]),
            Sum::terminal(),
        )
    }

    fn lower_seq(&mut self, items: &[W]) -> Result<(Node, Sum), CfgError> {
        let mut out: Vec<Node> = Vec::new();
        let mut exits: BTreeSet<usize> = BTreeSet::new();
        for (i, item) in items.iter().enumerate() {
            let (node, sum) = self.lower(item)?;
            let rest = &items[i + 1..];
            if !sum.falls_through {
                // Nothing after this point runs: every path branches away or
                // exits to an enclosing block.
                out.push(node);
                merge_exits(&mut exits, sum.exits);
                return Ok((
                    Node::Seq(out),
                    Sum {
                        falls_through: false,
                        exits,
                    },
                ));
            }
            if sum.exits.is_empty() || rest.is_empty() {
                out.push(node);
                merge_exits(&mut exits, sum.exits);
                continue;
            }
            // The statement may exit to an enclosing block: the rest runs
            // only when it completed normally.
            let (rest_node, rest_sum) = self.lower_seq(rest)?;
            let definite = match &node {
                Node::If {
                    then_branch,
                    else_branch,
                    ..
                } => self.definite_exit_arm(then_branch, else_branch),
                _ => None,
            };
            match (node, definite) {
                (
                    Node::If {
                        cond,
                        then_branch,
                        else_branch,
                    },
                    Some(then_exits),
                ) => {
                    let (t, e) = if then_exits {
                        (*then_branch, Node::Seq(vec![*else_branch, rest_node]))
                    } else {
                        (Node::Seq(vec![*then_branch, rest_node]), *else_branch)
                    };
                    out.push(Node::If {
                        cond,
                        then_branch: Box::new(t),
                        else_branch: Box::new(e),
                    });
                }
                (node, _) => {
                    self.spend(2 * sum.exits.len())?;
                    out.push(node);
                    let guard = Cond::Or(
                        sum.exits
                            .iter()
                            .map(|&y| Cond::Flag(self.flags[&Target::Exit(y)]))
                            .collect(),
                    );
                    out.push(Node::If {
                        cond: guard.negate(),
                        then_branch: Box::new(rest_node),
                        else_branch: Box::new(Node::empty()),
                    });
                }
            }
            merge_exits(&mut exits, sum.exits);
            merge_exits(&mut exits, rest_sum.exits);
            return Ok((
                Node::Seq(out),
                Sum {
                    falls_through: rest_sum.falls_through,
                    exits,
                },
            ));
        }
        Ok((
            Node::Seq(out),
            Sum {
                falls_through: true,
                exits,
            },
        ))
    }

    /// For an `if` whose one arm never completes normally and whose other arm
    /// completes normally without pending exits: `Some(true)` if the then arm
    /// is the exiting one.
    fn definite_exit_arm(&self, then_branch: &Node, else_branch: &Node) -> Option<bool> {
        let (t, e) = (
            summarize(then_branch, &self.exit_of),
            summarize(else_branch, &self.exit_of),
        );
        if !t.falls_through && e.exits.is_empty() && e.falls_through {
            Some(true)
        } else if !e.falls_through && t.exits.is_empty() && t.falls_through {
            Some(false)
        } else {
            None
        }
    }
}

/// Summary of an already lowered node: completes normally? pending exits
/// (goto variables of block exits set as the last action). `exit_of` is
/// [`Lowerer::exit_of`].
fn summarize(n: &Node, exit_of: &[Option<usize>]) -> Sum {
    match n {
        Node::Code(_) => Sum::normal(),
        Node::SetFlag(f, true) => match exit_of[*f as usize] {
            Some(y) => Sum {
                falls_through: false,
                exits: [y].into_iter().collect(),
            },
            None => Sum::normal(),
        },
        Node::SetFlag(..) | Node::SetState(_) => Sum::normal(),
        Node::Break | Node::Continue | Node::Return => Sum::terminal(),
        Node::Loop(_) => Sum::normal(),
        Node::If {
            then_branch,
            else_branch,
            ..
        } => summarize(then_branch, exit_of).join(summarize(else_branch, exit_of)),
        Node::Seq(v) => {
            let mut exits = BTreeSet::new();
            for item in v {
                let s = summarize(item, exit_of);
                merge_exits(&mut exits, s.exits);
                if !s.falls_through {
                    return Sum {
                        falls_through: false,
                        exits,
                    };
                }
            }
            Sum {
                falls_through: true,
                exits,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Step 4: clean-up
// ---------------------------------------------------------------------------

/// Simplifies until a round changes nothing. Each round is linear in the
/// tree.
pub(super) fn cleanup(mut tree: Node) -> Node {
    loop {
        let mut used = BTreeSet::new();
        tree.walk(&mut |n| {
            if let Node::If { cond, .. } = n {
                cond.flags(&mut used);
            }
        });
        let mut changed = false;
        tree = simplify(tree, &used, &mut changed);
        if !changed {
            return tree;
        }
    }
}

/// One clean-up round. Sets `changed` when the result differs from `n`, and
/// only then.
fn simplify(n: Node, used: &BTreeSet<FlagId>, changed: &mut bool) -> Node {
    match n {
        Node::SetFlag(f, _) if !used.contains(&f) => {
            *changed = true;
            Node::empty()
        }
        Node::Seq(items) => {
            let count = items.len();
            let mut out = Vec::new();
            for (i, item) in items.into_iter().enumerate() {
                let s = simplify(item, used, changed);
                let terminal = matches!(s, Node::Break | Node::Continue | Node::Return);
                match s {
                    // Flattening a sequence always changes this one.
                    Node::Seq(inner) => {
                        *changed = true;
                        out.extend(inner);
                    }
                    s => out.push(s),
                }
                if terminal {
                    *changed |= i + 1 < count;
                    break;
                }
            }
            // Only sequences are empty, and they were flattened.
            debug_assert!(!out.iter().any(Node::is_empty));
            if out.len() == 1 {
                *changed = true;
                out.pop().unwrap()
            } else {
                Node::Seq(out)
            }
        }
        Node::If {
            cond,
            then_branch,
            else_branch,
        } => {
            let t = simplify(*then_branch, used, changed);
            let e = simplify(*else_branch, used, changed);
            match (t.is_empty(), e.is_empty()) {
                (true, true) => {
                    *changed = true;
                    Node::empty()
                }
                (true, false) => {
                    *changed = true;
                    Node::If {
                        cond: cond.negate(),
                        then_branch: Box::new(e),
                        else_branch: Box::new(Node::empty()),
                    }
                }
                _ => Node::If {
                    cond,
                    then_branch: Box::new(t),
                    else_branch: Box::new(e),
                },
            }
        }
        Node::Loop(b) => Node::Loop(Box::new(simplify(*b, used, changed))),
        other => other,
    }
}

impl fmt::Display for Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn go(n: &Node, depth: usize, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let pad = "  ".repeat(depth);
            match n {
                Node::Code(b) => writeln!(f, "{pad}B{b}"),
                Node::Seq(v) => v.iter().try_for_each(|n| go(n, depth, f)),
                Node::If {
                    cond,
                    then_branch,
                    else_branch,
                } => {
                    writeln!(f, "{pad}if {cond:?} {{")?;
                    go(then_branch, depth + 1, f)?;
                    if !else_branch.is_empty() {
                        writeln!(f, "{pad}}} else {{")?;
                        go(else_branch, depth + 1, f)?;
                    }
                    writeln!(f, "{pad}}}")
                }
                Node::Loop(b) => {
                    writeln!(f, "{pad}loop {{")?;
                    go(b, depth + 1, f)?;
                    writeln!(f, "{pad}}}")
                }
                Node::Break => writeln!(f, "{pad}break"),
                Node::Continue => writeln!(f, "{pad}continue"),
                Node::Return => writeln!(f, "{pad}return"),
                Node::SetFlag(id, v) => writeln!(f, "{pad}goto{id} = {v}"),
                Node::SetState(b) => writeln!(f, "{pad}state = B{b}"),
            }
        }
        go(self, 0, f)
    }
}

/// The lowering and clean-up from before their budget, for comparisons.
#[cfg(test)]
#[path = "structurize_reference.rs"]
pub(super) mod reference;
