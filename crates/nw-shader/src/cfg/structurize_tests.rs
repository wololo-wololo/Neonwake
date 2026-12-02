// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! Structurizer tests: random reducible graphs are walked both directly and
//! through the region tree with the same branch decisions; the block traces
//! must match.

use super::graph::*;
use super::structurize::*;
use super::structurize::{LIMITS, Limits, cleanup, reference, run, structurize_impl};
use std::collections::HashMap;

/// Decision for the k-th evaluation of block b's condition.
fn decide(seed: u64, b: usize, k: u32) -> bool {
    let mut x = seed
        ^ (b as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (k as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    x ^= x >> 33;
    x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    x ^= x >> 29;
    x & 1 == 1
}

pub fn walk_cfg(cfg: &Cfg, seed: u64, limit: usize) -> Vec<usize> {
    let mut trace = Vec::new();
    let mut counts = HashMap::new();
    let mut at = cfg.entry;
    while trace.len() < limit {
        let o = cfg.blocks[at].origin;
        trace.push(o);
        match cfg.blocks[at].exit {
            Exit::Return => break,
            Exit::Branch(t) => at = t,
            Exit::Cond {
                taken, fallthrough, ..
            } => {
                let k = counts.entry(o).or_insert(0u32);
                let d = decide(seed, o, *k);
                *k += 1;
                at = if d { taken } else { fallthrough };
            }
        }
    }
    trace
}

enum Flow {
    Normal,
    Break,
    Continue,
    Return,
    Limit,
}

pub struct TreeWalk<'a> {
    pub cfg: &'a Cfg,
    pub seed: u64,
    pub trace: Vec<usize>,
    counts: HashMap<usize, u32>,
    flags: HashMap<FlagId, bool>,
    state: Option<u32>,
    pub limit: usize,
}

impl<'a> TreeWalk<'a> {
    pub fn new(cfg: &'a Cfg, seed: u64, limit: usize) -> Self {
        TreeWalk {
            cfg,
            seed,
            trace: Vec::new(),
            counts: HashMap::new(),
            flags: HashMap::new(),
            state: None,
            limit,
        }
    }

    fn eval(&mut self, c: &Cond) -> bool {
        match c {
            Cond::Branch { block, .. } => {
                let o = self.cfg.blocks[*block].origin;
                let k = self.counts.entry(o).or_insert(0);
                let d = decide(self.seed, o, *k);
                *k += 1;
                d
            }
            Cond::Flag(f) => *self.flags.get(f).expect("goto variable read before write"),
            Cond::State(b) => self.state.expect("dispatcher state read before write") == *b,
            Cond::Not(c) => !self.eval(c),
            Cond::Or(cs) => {
                let mut r = false;
                for c in cs {
                    r |= self.eval(c);
                }
                r
            }
        }
    }

    pub fn run_tree(&mut self, n: &Node) {
        let _ = self.run(n);
    }

    fn run(&mut self, n: &Node) -> Flow {
        if self.trace.len() >= self.limit {
            return Flow::Limit;
        }
        match n {
            Node::Code(b) => {
                self.trace.push(self.cfg.blocks[*b].origin);
                Flow::Normal
            }
            Node::Seq(v) => {
                for item in v {
                    match self.run(item) {
                        Flow::Normal => {}
                        other => return other,
                    }
                }
                Flow::Normal
            }
            Node::If {
                cond,
                then_branch,
                else_branch,
            } => {
                if self.eval(cond) {
                    self.run(then_branch)
                } else {
                    self.run(else_branch)
                }
            }
            Node::Loop(body) => loop {
                match self.run(body) {
                    Flow::Continue => continue,
                    Flow::Normal | Flow::Break => return Flow::Normal,
                    other => return other,
                }
            },
            Node::Break => Flow::Break,
            Node::Continue => Flow::Continue,
            Node::Return => Flow::Return,
            Node::SetFlag(f, v) => {
                self.flags.insert(*f, *v);
                Flow::Normal
            }
            Node::SetState(b) => {
                self.state = Some(*b);
                Flow::Normal
            }
        }
    }
}

fn rng(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn random_cfg(state: &mut u64, n: usize) -> Cfg {
    let mut blocks = Vec::new();
    for i in 0..n {
        let r = rng(state) % 10;
        let exit = if i == n - 1 || r == 0 {
            Exit::Return
        } else if r < 4 {
            Exit::Branch((rng(state) % n as u64) as usize)
        } else {
            let taken = (rng(state) % n as u64) as usize;
            let fallthrough = if r < 7 {
                i + 1
            } else {
                (rng(state) % n as u64) as usize
            };
            Exit::Cond {
                cond: BranchCond::Scc1,
                taken,
                fallthrough,
            }
        };
        blocks.push(BasicBlock {
            start_pc: i as u32 * 4,
            first: i,
            end: i + 1,
            exit,
            words: 8,
            origin: i,
        });
    }
    let mut cfg = Cfg { blocks, entry: 0 };
    cfg.prune_unreachable();
    for (i, b) in cfg.blocks.iter_mut().enumerate() {
        b.origin = i;
    }
    cfg
}

#[test]
fn random_graphs_match() {
    let mut state = 0x1234_5678_9ABC_DEF1u64;
    let mut tested = 0;
    let mut gotos = 0;
    let mut clones = 0;
    let mut dispatched = 0;
    for round in 0..8000 {
        let n = 2 + (round % 16);
        let cfg = random_cfg(&mut state, n);
        let s = structurize(&cfg).unwrap();
        assert_eq!(s.stats.dispatcher, cfg.check_reducible().is_err());
        dispatched += s.stats.dispatcher as u32;
        gotos += s.stats.goto_variables;
        clones += s.stats.cloned_blocks;
        for seed in 0..12u64 {
            let expected = walk_cfg(&cfg, seed, 300);
            let mut tw = TreeWalk::new(&s.cfg, seed, 300);
            tw.run_tree(&s.tree);
            assert_eq!(
                tw.trace, expected,
                "round {round} seed {seed}\ncfg:\n{cfg}\ntree:\n{}",
                s.tree
            );
        }
        tested += 1;
    }
    assert!(
        tested - dispatched > 1000,
        "only {} reducible graphs",
        tested - dispatched
    );
    assert!(dispatched > 100, "only {dispatched} irreducible graphs");
    eprintln!(
        "tested {tested} graphs ({dispatched} dispatched), {gotos} goto variables, {clones} cloned blocks"
    );
}

/// Block 3 runs after the inner loop (block 2), but is still in the outer one.
/// Block 4 is only reached through block 3, so it stays there too.
#[test]
fn inner_loop_exits_stay_in_the_outer_loop() {
    let s = structurize(&cfg_of(&[&[1], &[2], &[2, 3], &[1, 4], &[]])).unwrap();
    let mut loops = Vec::new();
    s.tree.walk(&mut |node| {
        if let Node::Loop(body) = node {
            let mut blocks = Vec::new();
            body.walk(&mut |n| {
                if let Node::Code(b) = n {
                    blocks.push(*b);
                }
            });
            blocks.sort_unstable();
            loops.push(blocks);
        }
    });
    loops.sort();
    assert_eq!(loops, [vec![1, 2, 3, 4], vec![2]], "{}", s.tree);
}

/// Compares `innermost_loops` with each natural loop's body, found by walking
/// back from its back edges.
#[test]
fn innermost_loops_match_the_natural_loop_bodies() {
    use crate::cfg::dom;
    let mut state = 0x0F1E_2D3C_4B5A_6978u64;
    let (mut inside, mut outside) = (0, 0);
    for round in 0..4000 {
        let cfg = random_cfg(&mut state, 2 + round % 24);
        if cfg.check_reducible().is_err() {
            continue;
        }
        let succs = cfg.successors();
        let preds = dom::predecessors(&succs);
        let rpo = dom::reverse_post_order(&succs, cfg.entry);
        let mut order = vec![dom::NONE; succs.len()];
        for (i, &b) in rpo.iter().enumerate() {
            order[b] = i;
        }
        let children = dom::dominator_children(&dom::dominators(&succs, cfg.entry));
        let innermost = dom::innermost_loops(&preds, &rpo, &order);
        for &h in &rpo {
            let mut work: Vec<usize> = preds[h]
                .iter()
                .copied()
                .filter(|&p| order[p] != dom::NONE && order[p] >= order[h])
                .collect();
            if work.is_empty() {
                continue;
            }
            let mut body = vec![false; succs.len()];
            body[h] = true;
            while let Some(b) = work.pop() {
                if !std::mem::replace(&mut body[b], true) {
                    work.extend(preds[b].iter().filter(|&&p| order[p] != dom::NONE));
                }
            }
            for &c in &children[h] {
                assert_eq!(innermost[c] == h, body[c], "{h} -> {c}\n{cfg}");
                if body[c] {
                    inside += 1;
                } else {
                    outside += 1;
                }
            }
        }
    }
    assert!(inside > 100 && outside > 100, "{inside} {outside}");
}

fn cfg_of(successors: &[&[usize]]) -> Cfg {
    let blocks = successors
        .iter()
        .enumerate()
        .map(|(b, s)| {
            let exit = match s {
                [] => Exit::Return,
                [t] => Exit::Branch(*t),
                [t, f] => Exit::Cond {
                    cond: BranchCond::Scc1,
                    taken: *t,
                    fallthrough: *f,
                },
                _ => unreachable!(),
            };
            BasicBlock {
                start_pc: b as u32 * 8,
                first: b,
                end: b + 1,
                exit,
                words: 2,
                origin: b,
            }
        })
        .collect();
    Cfg { blocks, entry: 0 }
}

fn assert_walks_match(cfg: &Cfg, seeds: u64) {
    let s = structurize(cfg).unwrap();
    for seed in 0..seeds {
        let expected = walk_cfg(cfg, seed, 300);
        let mut tw = TreeWalk::new(&s.cfg, seed, 300);
        tw.run_tree(&s.tree);
        assert_eq!(tw.trace, expected, "seed {seed}\ntree:\n{}", s.tree);
    }
}

/// A loop (1 -> 3 -> 4 -> 1) whose merge (5) is also reached from inside
/// a nested selection (1 -> 2 -> 5, 3 -> 5): the loop merge must not be
/// placed inside that selection (a structural dominance regression of
/// AnyPS5's structurizer).
#[test]
fn loop_merge_outside_a_nested_selection() {
    assert_walks_match(&cfg_of(&[&[1, 5], &[2, 3], &[5], &[5, 4], &[1], &[]]), 64);
}

/// A loop whose selection arms leave the iteration (to the latch) before
/// the join an enclosing selection shares (the shape of AnyPS5's
/// control-flow case; the blocks of its program).
#[test]
fn loop_selection_arms_leaving_the_iteration() {
    // 0 entry, 1 loop (cmp s8 == s2), 2 vcc, 3 +1/vcc, 4 arm, 5 join,
    // 6 branch latch, 7 away, 8 aside, 9 latch, 10 done.
    let successors: [&[usize]; 11] = [
        &[1],
        &[5, 2],
        &[4, 3],
        &[7, 4],
        &[8, 5],
        &[10, 6],
        &[9],
        &[9],
        &[9],
        &[1],
        &[],
    ];
    assert_walks_match(&cfg_of(&successors), 64);
}

#[test]
fn irreducible_dispatched() {
    let blocks = vec![
        BasicBlock {
            start_pc: 0,
            first: 0,
            end: 1,
            exit: Exit::Cond {
                cond: BranchCond::Scc1,
                taken: 1,
                fallthrough: 2,
            },
            words: 1,
            origin: 0,
        },
        BasicBlock {
            start_pc: 4,
            first: 1,
            end: 2,
            exit: Exit::Cond {
                cond: BranchCond::Scc1,
                taken: 2,
                fallthrough: 3,
            },
            words: 1,
            origin: 1,
        },
        BasicBlock {
            start_pc: 8,
            first: 2,
            end: 3,
            exit: Exit::Branch(1),
            words: 1,
            origin: 2,
        },
        BasicBlock {
            start_pc: 12,
            first: 3,
            end: 4,
            exit: Exit::Return,
            words: 1,
            origin: 3,
        },
    ];
    let cfg = Cfg { blocks, entry: 0 };
    assert!(matches!(
        cfg.check_reducible(),
        Err(CfgError::Irreducible { .. })
    ));
    let s = structurize(&cfg).unwrap();
    assert!(s.stats.dispatcher);
    for seed in 0..32u64 {
        let expected = walk_cfg(&cfg, seed, 300);
        let mut tw = TreeWalk::new(&s.cfg, seed, 300);
        tw.run_tree(&s.tree);
        assert_eq!(tw.trace, expected, "seed {seed}\ntree:\n{}", s.tree);
    }
}

#[test]
fn simple_loop_has_no_goto() {
    // 0 -> 1; 1 -> 1 | 2; 2 return
    let blocks = vec![
        BasicBlock {
            start_pc: 0,
            first: 0,
            end: 1,
            exit: Exit::Branch(1),
            words: 1,
            origin: 0,
        },
        BasicBlock {
            start_pc: 4,
            first: 1,
            end: 2,
            exit: Exit::Cond {
                cond: BranchCond::Execnz,
                taken: 1,
                fallthrough: 2,
            },
            words: 1,
            origin: 1,
        },
        BasicBlock {
            start_pc: 8,
            first: 2,
            end: 3,
            exit: Exit::Return,
            words: 1,
            origin: 2,
        },
    ];
    let cfg = Cfg { blocks, entry: 0 };
    let s = structurize(&cfg).unwrap();
    assert_eq!(s.stats.goto_variables, 0, "{}", s.tree);
    assert_eq!(s.stats.loops, 1);
}

/// Graphs from AnyPS5's tests, which its structurizer refused or structured invalidly
/// (2026-10 fixes: loop exits that leave the loop before they meet, a loop
/// selection whose arms meet within the iteration while one arm continues,
/// a single-block loop): every one structures and runs the original's paths.
#[test]
fn anyps5_regression_graphs() {
    let graphs: [&[&[usize]]; 7] = [
        &[&[1], &[2], &[3, 4], &[2, 5], &[], &[1]],
        &[&[1], &[2, 3], &[4, 5], &[], &[3, 6], &[1], &[2]],
        &[&[1, 3], &[2, 4], &[3, 1], &[4], &[]],
        &[&[1, 2], &[3, 2], &[4], &[4, 1], &[]],
        &[&[1, 2], &[4], &[3, 1], &[4, 2], &[]],
        &[&[1], &[2, 4], &[3, 4], &[4, 5], &[1, 6], &[1], &[]],
        &[&[1], &[1, 2], &[]],
    ];
    for (i, g) in graphs.iter().enumerate() {
        let cfg = cfg_of(g);
        let s = structurize(&cfg).unwrap_or_else(|e| panic!("graph {i}: {e:?}"));
        for seed in 0..64u64 {
            let expected = walk_cfg(&cfg, seed, 300);
            let mut tw = TreeWalk::new(&s.cfg, seed, 300);
            tw.run_tree(&s.tree);
            assert_eq!(
                tw.trace, expected,
                "graph {i} seed {seed}\ntree:\n{}",
                s.tree
            );
        }
    }
}

/// An arm whose return path branches again (an early return inside a nested
/// if/else, the tail shared across arms): it structures as selections, with
/// no goto variable, and runs the original's paths (reference regression
/// graph of a2f497a05).
#[test]
fn arm_returning_through_nested_branches() {
    let cfg = cfg_of(&[
        &[5, 1],
        &[3, 2],
        &[13],
        &[9, 4],
        &[13],
        &[10, 6],
        &[8, 7],
        &[13],
        &[13, 9],
        &[13],
        &[12, 11],
        &[12],
        &[13],
        &[],
    ]);
    assert_walks_match(&cfg, 64);
    let s = structurize(&cfg).unwrap();
    assert_eq!(s.stats.goto_variables, 0, "{}", s.tree);
}

/// `depth` nested loops around a chain of `escapes` conditional branches,
/// each to its own block after the loops, plus an early branch past the loops
/// so that the entry dominates every target. The targets run on to the end
/// or return, and `extra` adds random edges. Loops with many escapes give
/// long dispatches and guards.
fn loop_escape_cfg(state: &mut u64, depth: usize, escapes: usize, extra: usize) -> Cfg {
    let headers = 1..1 + depth;
    let chain = headers.end..headers.end + escapes;
    let latches = chain.end..chain.end + depth;
    let targets = latches.end..latches.end + escapes;
    let end = targets.end;
    let mut successors: Vec<Vec<usize>> = vec![Vec::new(); end + 1];
    successors[0] = vec![end, 1];
    for h in headers {
        successors[h] = vec![h + 1];
    }
    for (j, c) in chain.enumerate() {
        successors[c] = vec![targets.start + j, c + 1];
    }
    // Innermost latch first.
    for (i, l) in latches.enumerate() {
        successors[l] = vec![depth - i, l + 1];
    }
    for t in targets {
        if !rng(state).is_multiple_of(4) {
            successors[t] = vec![t + 1];
        }
    }
    for _ in 0..extra {
        let from = (rng(state) % end as u64) as usize;
        if successors[from].len() == 1 {
            successors[from].push((rng(state) % (end + 1) as u64) as usize);
        }
    }
    let successors: Vec<&[usize]> = successors.iter().map(Vec::as_slice).collect();
    let mut cfg = cfg_of(&successors);
    cfg.prune_unreachable();
    cfg
}

/// Small random graphs, and loop nests with many escapes.
fn varied_cfgs(count: usize, mut state: u64) -> impl Iterator<Item = Cfg> {
    (0..count).map(move |round| match round % 3 {
        0 | 1 => random_cfg(&mut state, 1 + round % 40),
        _ => {
            let depth = (rng(&mut state) % 6) as usize;
            let escapes = (rng(&mut state) % 10) as usize;
            let extra = (rng(&mut state) % 4) as usize;
            loop_escape_cfg(&mut state, depth, escapes, extra)
        }
    })
}

fn same_result(new: &Result<Structured, CfgError>, old: &Result<Structured, CfgError>) -> bool {
    match (new, old) {
        (Ok(new), Ok(old)) => {
            // The reference doesn't count lowered values.
            let (mut a, mut b) = (new.stats, old.stats);
            a.lowered_values = 0;
            b.lowered_values = 0;
            new.cfg == old.cfg && new.tree == old.tree && new.flag_count == old.flag_count && a == b
        }
        (Err(new), Err(old)) => new == old,
        _ => false,
    }
}

/// The budgeted lowering, and the clean-up that stops when a round changes
/// nothing, build the same trees as before.
#[test]
fn trees_match_the_reference_structurizer() {
    let (mut reducible, mut irreducible, mut gotos, mut dispatches) = (0, 0, 0, 0);
    for (round, cfg) in varied_cfgs(12_000, 0x2545_F491_4F6C_DD1D).enumerate() {
        let new = structurize(&cfg);
        let old = reference::structurize(&cfg);
        assert!(
            same_result(&new, &old),
            "round {round}\ncfg:\n{cfg}\nnew: {new:?}\nold: {old:?}"
        );
        let new = new.unwrap();
        if new.stats.dispatcher {
            irreducible += 1;
            continue;
        }
        reducible += 1;
        gotos += new.stats.goto_variables;
        let mut dispatch = false;
        new.tree.walk(&mut |n| {
            dispatch |= matches!(
                n,
                Node::If {
                    cond: Cond::Flag(_),
                    ..
                }
            );
        });
        dispatches += u32::from(dispatch);
        // Each plain run too, before the choice between runs.
        let new = run(cfg.clone(), LIMITS);
        let old = reference::run(cfg.clone());
        assert!(same_result(&new, &old), "round {round} run\ncfg:\n{cfg}");
    }
    assert!(
        reducible > 8000 && irreducible > 500,
        "{reducible} {irreducible}"
    );
    eprintln!(
        "{reducible} reducible, {irreducible} irreducible, {gotos} goto variables, {dispatches} with dispatches"
    );
    assert!(gotos > 4000 && dispatches > 2000, "{gotos} {dispatches}");
}

/// IR values the translator creates for `structured`, beyond those of a
/// program that just returns.
fn translated_values(structured: &Structured) -> usize {
    use crate::translate::{TranslateOptions, translate_structured};
    const S_NOP: u32 = 0xbf80_0000;
    const S_ENDPGM: u32 = 0xbf81_0000;
    let instructions = structured.cfg.blocks.iter().map(|b| b.end).max().unwrap();
    let mut words = vec![S_NOP; instructions];
    words.push(S_ENDPGM);
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let program = crate::program::decode_blob(&bytes, 0x1000).unwrap();
    let options = TranslateOptions::compute(32, 0);
    let count = |tree: Node| {
        let s = Structured {
            tree,
            ..structured.clone()
        };
        translate_structured(&program, &s, &options)
            .unwrap()
            .values
            .len()
    };
    count(structured.tree.clone()) - count(Node::Return)
}

/// Lowering counts only IR values that translation creates, so the budget
/// can't reject a tree that would translate within the IR budget.
#[test]
fn lowered_values_are_created_by_translation() {
    let (mut counted, mut created) = (0, 0);
    for (round, cfg) in varied_cfgs(6000, 0x9E37_79B9_7F4A_7C15).enumerate() {
        let s = structurize(&cfg).unwrap();
        let values = translated_values(&s);
        assert!(
            s.stats.lowered_values as usize <= values,
            "round {round}: {} > {values}\ncfg:\n{cfg}\ntree:\n{}",
            s.stats.lowered_values,
            s.tree
        );
        counted += s.stats.lowered_values as usize;
        created += values;
    }
    assert!(counted > 10_000, "{counted}");
    eprintln!("counted {counted} of {created} translated values");
}

/// With low limits, a run fails only when the tree it builds without them
/// passes them: on nesting only when that tree is nested deeper, and on the
/// budget only when it needs more values.
#[test]
fn lowering_limits_reject_only_trees_past_them() {
    let (mut deep, mut complex, mut passed) = (0, 0, 0);
    let mut state = 0x0BAD_5EED_1234_5678u64;
    for (round, cfg) in varied_cfgs(12_000, 0x5851_F42D_4C95_7F2D).enumerate() {
        if cfg.check_reducible().is_err() {
            continue;
        }
        let full = run(cfg.clone(), LIMITS).unwrap();
        let limits = Limits {
            nesting: (rng(&mut state) % 8) as usize,
            values: (rng(&mut state) % 40) as usize,
        };
        let context = || {
            format!(
                "round {round} {limits:?}\ncfg:\n{cfg}\ntree:\n{}",
                full.tree
            )
        };
        match run(cfg.clone(), limits) {
            Ok(s) => {
                assert!(s.tree == full.tree, "{}", context());
                assert!(full.stats.lowered_values as usize <= limits.values);
                passed += 1;
            }
            Err(CfgError::TooDeep) => {
                assert!(full.tree.nesting() > limits.nesting, "{}", context());
                deep += 1;
            }
            Err(CfgError::TooComplex) => {
                let values = full.stats.lowered_values as usize;
                assert!(values > limits.values, "{}", context());
                complex += 1;
            }
            Err(e) => panic!("{e:?}: {}", context()),
        }
    }
    eprintln!("{deep} too deep, {complex} too complex, {passed} passed");
    assert!(
        deep > 500 && complex > 500 && passed > 500,
        "{deep} {complex} {passed}"
    );
}

/// With low limits, the structurizer still returns the tree it chooses
/// without them whenever that tree is within them, even when the run it did
/// not choose fails them.
#[test]
fn limits_keep_every_tree_within_them() {
    let (mut kept, mut fallbacks) = (0, 0);
    let mut state = 0x7F4A_7C15_9E37_79B9u64;
    for (round, cfg) in varied_cfgs(20_000, 0x3C6E_F372_FE94_F82B).enumerate() {
        if cfg.check_reducible().is_err() {
            continue;
        }
        let full = structurize_impl(&cfg, LIMITS).unwrap();
        let limits = Limits {
            nesting: 1 + (rng(&mut state) % 8) as usize,
            values: (rng(&mut state) % 40) as usize,
        };
        if full.tree.nesting() > limits.nesting
            || full.stats.lowered_values as usize > limits.values
        {
            continue;
        }
        let limited = structurize_impl(&cfg, limits);
        assert!(
            same_result(&limited, &Ok(full.clone())),
            "round {round} {limits:?}\ncfg:\n{cfg}\nfull: {:?}\n{}\nlimited: {:?}",
            full.stats,
            full.tree,
            limited.as_ref().map(|s| (s.stats, s.tree.to_string()))
        );
        kept += 1;
        if full.stats.cloned_blocks > 0 && run(cfg.clone(), limits).is_err() {
            fallbacks += 1;
        }
    }
    eprintln!("kept {kept} trees, {fallbacks} after the plain run failed");
    assert!(kept > 2000 && fallbacks > 20, "{kept} {fallbacks}");
}

/// The values lowering counted, recounted from the finished tree: `2k` for a
/// guard on `k` goto variables, and for a dispatch selection one, plus one if
/// its arm sets the goto variable. Equal counts show that clean-up kept every
/// counted selection, and `lowered_values_are_created_by_translation` that
/// each counted value is created.
#[test]
fn lowered_values_match_the_finished_tree() {
    let mut total = 0;
    for (round, cfg) in varied_cfgs(12_000, 0xD1B5_4A32_D192_ED03).enumerate() {
        let s = structurize(&cfg).unwrap();
        let mut values = 0;
        s.tree.walk(&mut |n| match n {
            Node::If {
                cond: Cond::Not(c), ..
            } if matches!(**c, Cond::Or(_)) => {
                let Cond::Or(terms) = &**c else {
                    unreachable!()
                };
                values += 2 * terms.len();
            }
            Node::If {
                cond: Cond::Flag(_),
                then_branch,
                ..
            } => values += 1 + usize::from(**then_branch != Node::Continue),
            _ => {}
        });
        assert_eq!(
            values, s.stats.lowered_values as usize,
            "round {round}\ncfg:\n{cfg}\ntree:\n{}",
            s.tree
        );
        total += values;
    }
    assert!(total > 20_000, "{total}");
}

/// A random tree of the shapes clean-up sees: goto variables set and tested,
/// nested sequences, empty arms and terminators.
fn random_tree(state: &mut u64, depth: u32) -> Node {
    let flag = |state: &mut u64| (rng(state) % 6) as FlagId;
    let leaf = rng(state) % 8;
    if depth == 0 || leaf < 2 {
        return match rng(state) % 7 {
            0 => Node::Code((rng(state) % 4) as usize),
            1 => Node::Break,
            2 => Node::Continue,
            3 => Node::Return,
            4 => Node::Seq(Vec::new()),
            _ => Node::SetFlag(flag(state), rng(state).is_multiple_of(2)),
        };
    }
    match rng(state) % 4 {
        0 | 1 => {
            let len = rng(state) % 4;
            Node::Seq((0..len).map(|_| random_tree(state, depth - 1)).collect())
        }
        2 => {
            let cond = match rng(state) % 3 {
                0 => Cond::Flag(flag(state)),
                1 => Cond::Not(Box::new(Cond::Or(vec![
                    Cond::Flag(flag(state)),
                    Cond::Flag(flag(state)),
                ]))),
                _ => Cond::Branch {
                    block: 0,
                    cond: BranchCond::Scc1,
                },
            };
            Node::If {
                cond,
                then_branch: Box::new(random_tree(state, depth - 1)),
                else_branch: Box::new(random_tree(state, depth - 1)),
            }
        }
        _ => Node::Loop(Box::new(random_tree(state, depth - 1))),
    }
}

/// Clean-up that stops when a round reports no change gives the same trees as
/// comparing whole trees after each round. Random trees need several rounds,
/// where a goto variable is only set inside a selection that clean-up drops.
#[test]
fn cleanup_matches_the_reference() {
    let mut state = 0xA076_1D64_78BD_642Fu64;
    let mut changed = 0;
    for round in 0..50_000 {
        let tree = random_tree(&mut state, 1 + round % 7);
        let new = cleanup(tree.clone());
        assert_eq!(
            new,
            reference::cleanup(tree.clone()),
            "round {round}\n{tree}"
        );
        changed += u32::from(new != tree);
    }
    assert!(changed > 10_000, "{changed}");
}
