// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! The structurizer's lowering and clean-up as they were before the lowering
//! budget, kept unchanged so tests can compare their trees with the current
//! ones. Analysis, dispatcher and tail cloning are shared.

use super::{
    Analysis, CfgError, Cond, FlagId, MAX_NESTING, Node, StructureStats, Structured, Target, W,
    clone_terminal_tails, dispatcher,
};
use crate::cfg::graph::Cfg;
use std::collections::{BTreeSet, HashMap};

pub(crate) fn structurize(cfg: &Cfg) -> Result<Structured, CfgError> {
    if cfg.check_reducible().is_err() {
        return Ok(dispatcher(cfg));
    }
    crate::stack::with_large_stack(|| {
        let structured = structurize_impl(cfg)?;
        // A rejected tree is dropped here, on this large stack.
        if structured.tree.nesting() > MAX_NESTING {
            return Err(CfgError::TooDeep);
        }
        Ok(structured)
    })
    .map_err(|_| CfgError::NoLargeStack)?
}

fn structurize_impl(cfg: &Cfg) -> Result<Structured, CfgError> {
    let plain = run(cfg.clone())?;
    if plain.stats.goto_variables == 0 {
        return Ok(plain);
    }
    let (cloned, blocks, words) = clone_terminal_tails(cfg);
    if blocks == 0 {
        return Ok(plain);
    }
    // Cloning is optional, so ignore a result that is nested too deeply.
    let Ok(mut with_clones) = run(cloned) else {
        return Ok(plain);
    };
    if with_clones.tree.nesting() > MAX_NESTING {
        return Ok(plain);
    }
    with_clones.stats.cloned_blocks = blocks;
    with_clones.stats.cloned_words = words;
    if with_clones.stats.goto_variables < plain.stats.goto_variables {
        Ok(with_clones)
    } else {
        Ok(plain)
    }
}

pub(crate) fn run(cfg: Cfg) -> Result<Structured, CfgError> {
    let analysis = Analysis::new(&cfg);
    let w = analysis.do_tree(cfg.entry);
    // Lowering and clean-up keep every loop, and can take quadratic time on
    // deep nests, so reject those first.
    let loops = w.loop_nesting();
    if loops > MAX_NESTING {
        return Err(CfgError::TooDeep);
    }
    let mut lowerer = Lowerer {
        frames: Vec::new(),
        flags: HashMap::new(),
        next_flag: 0,
    };
    let (tree, _) = lowerer.lower(&w);
    let flag_count = lowerer.next_flag;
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
    Ok(Structured {
        cfg,
        tree,
        flag_count,
        stats,
    })
}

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

    fn join(&self, other: &Sum) -> Sum {
        Sum {
            falls_through: self.falls_through || other.falls_through,
            exits: self.exits.union(&other.exits).copied().collect(),
        }
    }
}

enum Frame {
    Block(usize),
    Loop {
        header: usize,
        escapes: BTreeSet<Target>,
    },
}

struct Lowerer {
    frames: Vec<Frame>,
    flags: HashMap<Target, FlagId>,
    next_flag: FlagId,
}

impl Lowerer {
    fn flag(&mut self, t: Target) -> FlagId {
        if let Some(&f) = self.flags.get(&t) {
            return f;
        }
        let f = self.next_flag;
        self.next_flag += 1;
        self.flags.insert(t, f);
        f
    }

    fn lower(&mut self, w: &W) -> (Node, Sum) {
        match w {
            W::Code(b) => (Node::Code(*b), Sum::normal()),
            W::Return => (Node::Return, Sum::terminal()),
            W::Seq(items) => self.lower_seq(items),
            W::If(c, a, b) => {
                let (na, sa) = self.lower(a);
                let (nb, sb) = self.lower(b);
                let sum = sa.join(&sb);
                (
                    Node::If {
                        cond: c.clone(),
                        then_branch: Box::new(na),
                        else_branch: Box::new(nb),
                    },
                    sum,
                )
            }
            W::Block(y, body) => {
                self.frames.push(Frame::Block(*y));
                let (n, mut sum) = self.lower(body);
                self.frames.pop();
                if sum.exits.remove(y) {
                    sum.falls_through = true;
                }
                let node = match self.flags.get(&Target::Exit(*y)) {
                    Some(&f) => Node::Seq(vec![Node::SetFlag(f, false), n]),
                    None => n,
                };
                (node, sum)
            }
            W::Loop(h, body) => {
                self.frames.push(Frame::Loop {
                    header: *h,
                    escapes: BTreeSet::new(),
                });
                let (n, sum) = self.lower(body);
                let Some(Frame::Loop { escapes, .. }) = self.frames.pop() else {
                    unreachable!()
                };
                debug_assert!(sum.exits.is_empty(), "loop body leaks block exits");
                let body = match self.flags.get(&Target::Continue(*h)) {
                    Some(&f) => Node::Seq(vec![Node::SetFlag(f, false), n]),
                    None => n,
                };
                let mut out = vec![Node::Loop(Box::new(body))];
                // Dispatch after the loop.
                let targets: Vec<Target> = escapes.into_iter().collect();
                let mut arms: Vec<(Target, Node, Sum)> = Vec::new();
                for &t in &targets {
                    let (n, s) = self.lower_branch(t);
                    arms.push((t, n, s));
                }
                let mut sum = if sum.falls_through {
                    Sum::normal()
                } else {
                    Sum::terminal()
                };
                if arms.is_empty() {
                    return (Node::Seq(out), sum);
                }
                // Exhaustive chain unless the body can also fall off.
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
                            let joined = s.join(&rs);
                            (
                                Node::If {
                                    cond: Cond::Flag(f),
                                    then_branch: Box::new(n),
                                    else_branch: Box::new(rest),
                                },
                                joined,
                            )
                        }
                    });
                }
                let (dispatch, ds) = chain.unwrap();
                out.push(dispatch);
                sum = ds;
                (Node::Seq(out), sum)
            }
            W::Br(t) => self.lower_branch(*t),
        }
    }

    fn lower_branch(&mut self, t: Target) -> (Node, Sum) {
        // Innermost loop between here and the target frame, if any.
        let mut crossed_loop: Option<usize> = None;
        for i in (0..self.frames.len()).rev() {
            match (&self.frames[i], t) {
                (Frame::Block(y), Target::Exit(z)) if *y == z => {
                    return match crossed_loop {
                        None => {
                            let f = self.flag(t);
                            (
                                Node::SetFlag(f, true),
                                Sum {
                                    falls_through: false,
                                    exits: [z].into_iter().collect(),
                                },
                            )
                        }
                        Some(l) => self.escape(l, t),
                    };
                }
                (Frame::Loop { header, .. }, Target::Continue(h)) if *header == h => {
                    return match crossed_loop {
                        None => (Node::Continue, Sum::terminal()),
                        Some(l) => self.escape(l, t),
                    };
                }
                (Frame::Loop { .. }, _) if crossed_loop.is_none() => {
                    crossed_loop = Some(i);
                }
                _ => {}
            }
        }
        panic!("branch target {t:?} has no enclosing frame");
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

    fn lower_seq(&mut self, items: &[W]) -> (Node, Sum) {
        let mut out: Vec<Node> = Vec::new();
        let mut exits: BTreeSet<usize> = BTreeSet::new();
        for (i, item) in items.iter().enumerate() {
            let (node, sum) = self.lower(item);
            let rest = &items[i + 1..];
            if !sum.falls_through {
                // Nothing after this point runs: every path branches away or
                // exits to an enclosing block.
                out.push(node);
                exits.extend(sum.exits);
                return (
                    Node::Seq(out),
                    Sum {
                        falls_through: false,
                        exits,
                    },
                );
            }
            if sum.exits.is_empty() || rest.is_empty() {
                out.push(node);
                exits.extend(sum.exits);
                continue;
            }
            // The statement may exit to an enclosing block: the rest runs
            // only when it completed normally.
            let (rest_node, rest_sum) = self.lower_seq(rest);
            exits.extend(sum.exits.iter().copied());
            let all_exits: BTreeSet<usize> = rest_sum.exits.union(&exits).copied().collect();
            match node {
                Node::If {
                    cond,
                    then_branch,
                    else_branch,
                } if self.definite_exit_arm(&then_branch, &else_branch).is_some() => {
                    let then_exits =
                        self.definite_exit_arm(&then_branch, &else_branch) == Some(true);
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
                node => {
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
            return (
                Node::Seq(out),
                Sum {
                    falls_through: rest_sum.falls_through,
                    exits: all_exits,
                },
            );
        }
        (
            Node::Seq(out),
            Sum {
                falls_through: true,
                exits,
            },
        )
    }

    /// For an `if` whose one arm never completes normally and whose other arm
    /// completes normally without pending exits: `Some(true)` if the then arm
    /// is the exiting one.
    fn definite_exit_arm(&self, then_branch: &Node, else_branch: &Node) -> Option<bool> {
        let (t, e) = (
            summarize(then_branch, &self.flags),
            summarize(else_branch, &self.flags),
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
/// (goto variables of block exits set as the last action).
fn summarize(n: &Node, flags: &HashMap<Target, FlagId>) -> Sum {
    let exit_of: HashMap<FlagId, usize> = flags
        .iter()
        .filter_map(|(t, &f)| match t {
            Target::Exit(y) => Some((f, *y)),
            _ => None,
        })
        .collect();
    fn go(n: &Node, exit_of: &HashMap<FlagId, usize>) -> Sum {
        match n {
            Node::Code(_) => Sum::normal(),
            Node::SetFlag(f, true) => match exit_of.get(f) {
                Some(&y) => Sum {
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
            } => go(then_branch, exit_of).join(&go(else_branch, exit_of)),
            Node::Seq(v) => {
                let mut exits = BTreeSet::new();
                for item in v {
                    let s = go(item, exit_of);
                    exits.extend(s.exits);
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
    go(n, &exit_of)
}

// ---------------------------------------------------------------------------
// Step 4: clean-up
// ---------------------------------------------------------------------------

pub(crate) fn cleanup(mut tree: Node) -> Node {
    loop {
        let mut used = BTreeSet::new();
        tree.walk(&mut |n| {
            if let Node::If { cond, .. } = n {
                cond.flags(&mut used);
            }
        });
        let before = tree.clone();
        tree = simplify(tree, &used);
        if tree == before {
            return tree;
        }
    }
}

fn simplify(n: Node, used: &BTreeSet<FlagId>) -> Node {
    match n {
        Node::SetFlag(f, _) if !used.contains(&f) => Node::empty(),
        Node::Seq(items) => {
            let mut out = Vec::new();
            for item in items {
                let s = simplify(item, used);
                let terminal = matches!(s, Node::Break | Node::Continue | Node::Return);
                match s {
                    Node::Seq(inner) => out.extend(inner),
                    s => out.push(s),
                }
                if terminal {
                    break;
                }
            }
            out.retain(|n| !n.is_empty());
            if out.len() == 1 {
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
            let t = simplify(*then_branch, used);
            let e = simplify(*else_branch, used);
            match (t.is_empty(), e.is_empty()) {
                (true, true) => Node::empty(),
                (true, false) => Node::If {
                    cond: cond.negate(),
                    then_branch: Box::new(e),
                    else_branch: Box::new(Node::empty()),
                },
                _ => Node::If {
                    cond,
                    then_branch: Box::new(t),
                    else_branch: Box::new(e),
                },
            }
        }
        Node::Loop(b) => Node::Loop(Box::new(simplify(*b, used))),
        other => other,
    }
}
