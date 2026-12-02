// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! Generic graph analyses over adjacency lists: reverse post-order,
//! dominators (Lengauer and Tarjan), dominance frontiers, innermost loops,
//! back edges and reducibility.

/// Sentinel for "no node".
pub const NONE: usize = usize::MAX;

/// Reverse post-order of the nodes reachable from `entry` (iterative DFS,
/// successors visited in list order).
pub fn reverse_post_order(succs: &[Vec<usize>], entry: usize) -> Vec<usize> {
    let n = succs.len();
    let mut visited = vec![false; n];
    let mut post = Vec::with_capacity(n);
    let mut stack: Vec<(usize, usize)> = vec![(entry, 0)];
    visited[entry] = true;
    while let Some(&mut (node, ref mut next)) = stack.last_mut() {
        if *next < succs[node].len() {
            let s = succs[node][*next];
            *next += 1;
            if !visited[s] {
                visited[s] = true;
                stack.push((s, 0));
            }
        } else {
            post.push(node);
            stack.pop();
        }
    }
    post.reverse();
    post
}

/// Predecessor lists from successor lists.
pub fn predecessors(succs: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut preds = vec![Vec::new(); succs.len()];
    for (b, ss) in succs.iter().enumerate() {
        for &s in ss {
            // A repeated edge from `b` can only follow its first one.
            if preds[s].last() != Some(&b) {
                preds[s].push(b);
            }
        }
    }
    preds
}

/// Immediate dominators; `idom[entry] == entry`, unreachable nodes `NONE`.
///
/// Lengauer and Tarjan, "A Fast Algorithm for Finding Dominators in a
/// Flowgraph" (1979), with their simple linking: O(m log n) time for n nodes
/// and m edges. Nodes are handled by their number in a depth-first walk.
pub fn dominators(succs: &[Vec<usize>], entry: usize) -> Vec<usize> {
    let mut number = vec![NONE; succs.len()];
    let (mut nodes, mut parent) = (vec![entry], vec![0]);
    number[entry] = 0;
    let mut stack = vec![(entry, 0)];
    while let Some(&mut (node, ref mut next)) = stack.last_mut() {
        if let Some(&s) = succs[node].get(*next) {
            *next += 1;
            if number[s] == NONE {
                number[s] = nodes.len();
                nodes.push(s);
                parent.push(number[node]);
                stack.push((s, 0));
            }
        } else {
            stack.pop();
        }
    }

    let count = nodes.len();
    let preds = predecessors(succs);
    let mut forest = Forest {
        ancestor: vec![NONE; count],
        best: (0..count).collect(),
        semi: (0..count).collect(),
        path: Vec::new(),
    };
    let mut idom = vec![0; count];
    // Nodes by semidominator, until their immediate dominator can be found.
    let mut pending: Vec<Vec<usize>> = vec![Vec::new(); count];
    for w in (1..count).rev() {
        for &p in &preds[nodes[w]] {
            if number[p] != NONE {
                let u = forest.eval(number[p]);
                forest.semi[w] = forest.semi[w].min(forest.semi[u]);
            }
        }
        pending[forest.semi[w]].push(w);
        forest.ancestor[w] = parent[w];
        for v in std::mem::take(&mut pending[parent[w]]) {
            let u = forest.eval(v);
            // If `u` is another node, `v` has the same immediate dominator
            // as `u`, which is filled in below.
            idom[v] = if forest.semi[u] < forest.semi[v] {
                u
            } else {
                parent[w]
            };
        }
    }
    for w in 1..count {
        if idom[w] != forest.semi[w] {
            idom[w] = idom[idom[w]];
        }
    }

    let mut result = vec![NONE; succs.len()];
    for (w, &node) in nodes.iter().enumerate() {
        result[node] = nodes[idom[w]];
    }
    result
}

/// The part of the depth-first tree that [`dominators`] has linked so far.
struct Forest {
    /// The parent, or a higher ancestor after compression. `NONE` at a root.
    ancestor: Vec<usize>,
    /// The node with the lowest semidominator from this node up to, but not
    /// including, `ancestor`.
    best: Vec<usize>,
    semi: Vec<usize>,
    /// Scratch space.
    path: Vec<usize>,
}

impl Forest {
    /// The node with the lowest semidominator from `v` up to, but not
    /// including, the root. A root gives itself. Compresses the path.
    fn eval(&mut self, v: usize) -> usize {
        if self.ancestor[v] == NONE {
            return v;
        }
        let mut node = v;
        while self.ancestor[self.ancestor[node]] != NONE {
            self.path.push(node);
            node = self.ancestor[node];
        }
        while let Some(node) = self.path.pop() {
            let above = self.ancestor[node];
            if self.semi[self.best[above]] < self.semi[self.best[node]] {
                self.best[node] = self.best[above];
            }
            self.ancestor[node] = self.ancestor[above];
        }
        self.best[v]
    }
}

/// Answers dominance queries in O(1), after numbering the tree in O(n).
pub struct Dominance {
    /// When a depth-first walk of the tree enters and leaves each node.
    /// Unreachable nodes have `NONE` for both.
    enter: Vec<usize>,
    leave: Vec<usize>,
}

impl Dominance {
    pub fn new(idom: &[usize], entry: usize) -> Self {
        let children = dominator_children(idom);
        let mut enter = vec![NONE; idom.len()];
        let mut leave = vec![NONE; idom.len()];
        let mut time = 0;
        let mut stack = vec![(entry, 0)];
        enter[entry] = time;
        while let Some(&mut (node, ref mut next)) = stack.last_mut() {
            time += 1;
            if let Some(&child) = children[node].get(*next) {
                *next += 1;
                enter[child] = time;
                stack.push((child, 0));
            } else {
                leave[node] = time;
                stack.pop();
            }
        }
        Self { enter, leave }
    }

    /// Does `a` dominate `b`? Always false if either is unreachable.
    pub fn dominates(&self, a: usize, b: usize) -> bool {
        let (a, b) = (
            (self.enter[a], self.leave[a]),
            (self.enter[b], self.leave[b]),
        );
        a.0 != NONE && b.0 != NONE && a.0 <= b.0 && b.1 <= a.1
    }
}

/// Children lists of the dominator tree.
pub fn dominator_children(idom: &[usize]) -> Vec<Vec<usize>> {
    let mut children = vec![Vec::new(); idom.len()];
    for (b, &d) in idom.iter().enumerate() {
        if d != NONE && d != b && d < idom.len() {
            children[d].push(b);
        }
    }
    children
}

/// Dominance frontiers.
pub fn dominance_frontiers(succs: &[Vec<usize>], idom: &[usize]) -> Vec<Vec<usize>> {
    let preds = predecessors(succs);
    let mut df = vec![Vec::new(); succs.len()];
    for b in 0..succs.len() {
        if idom[b] == NONE {
            continue;
        }
        let reachable_preds: Vec<usize> = preds[b]
            .iter()
            .copied()
            .filter(|&p| idom[p] != NONE)
            .collect();
        if reachable_preds.len() < 2 {
            continue;
        }
        for p in reachable_preds {
            let mut runner = p;
            while runner != idom[b] {
                // The rest of this path already has `b` too.
                if df[runner].last() == Some(&b) {
                    break;
                }
                df[runner].push(b);
                if idom[runner] == runner {
                    break;
                }
                runner = idom[runner];
            }
        }
    }
    df
}

/// Edges `(from, to)` that are retreating in the DFS order of
/// [`reverse_post_order`] (target RPO index <= source RPO index).
pub fn retreating_edges(succs: &[Vec<usize>], entry: usize) -> Vec<(usize, usize)> {
    let rpo = reverse_post_order(succs, entry);
    let mut order = vec![NONE; succs.len()];
    for (i, &b) in rpo.iter().enumerate() {
        order[b] = i;
    }
    let mut edges = Vec::new();
    for &b in &rpo {
        for &s in &succs[b] {
            if order[s] <= order[b] {
                edges.push((b, s));
            }
        }
    }
    edges
}

/// The header of the innermost loop that contains each node, or `NONE`. A
/// header counts as part of the loop around its own. The graph must be
/// reducible. `rpo` is its reverse post-order, and `order` each node's index
/// in it (`NONE` if unreachable). Takes nearly linear time: inner loops come
/// first, and each is merged into its header.
pub fn innermost_loops(preds: &[Vec<usize>], rpo: &[usize], order: &[usize]) -> Vec<usize> {
    /// The outermost header that `node` has been merged into so far.
    fn find(merged: &mut [usize], mut node: usize) -> usize {
        while merged[node] != node {
            merged[node] = merged[merged[node]];
            node = merged[node];
        }
        node
    }
    let mut innermost = vec![NONE; preds.len()];
    let mut merged: Vec<usize> = (0..preds.len()).collect();
    let mut work = Vec::new();
    for &header in rpo.iter().rev() {
        let reachable = preds[header].iter().filter(|&&p| order[p] != NONE);
        work.extend(reachable.filter(|&&p| order[p] >= order[header]));
        while let Some(node) = work.pop() {
            let node = find(&mut merged, node);
            if node != header {
                innermost[node] = header;
                merged[node] = header;
                work.extend(preds[node].iter().filter(|&&p| order[p] != NONE));
            }
        }
    }
    innermost
}

/// The first retreating edge whose target does not dominate its source (the
/// graph is irreducible), if any.
pub fn irreducible_edge(succs: &[Vec<usize>], entry: usize) -> Option<(usize, usize)> {
    let dominance = Dominance::new(&dominators(succs, entry), entry);
    retreating_edges(succs, entry)
        .into_iter()
        .find(|&(from, to)| !dominance.dominates(to, from))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The iterative algorithm that `dominators` used before.
    fn idoms_from(rpo: &[usize], preds: &[Vec<usize>], n: usize) -> Vec<usize> {
        let mut order = vec![NONE; n];
        for (i, &b) in rpo.iter().enumerate() {
            order[b] = i;
        }
        let mut idom = vec![NONE; n];
        let Some(&entry) = rpo.first() else {
            return idom;
        };
        idom[entry] = entry;
        let intersect = |idom: &[usize], mut a: usize, mut b: usize| {
            while a != b {
                while order[a] > order[b] {
                    a = idom[a];
                }
                while order[b] > order[a] {
                    b = idom[b];
                }
            }
            a
        };
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &rpo[1..] {
                let mut new = NONE;
                for &p in &preds[b] {
                    if order[p] == NONE || idom[p] == NONE {
                        continue;
                    }
                    new = if new == NONE {
                        p
                    } else {
                        intersect(&idom, p, new)
                    };
                }
                if new != NONE && idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        idom
    }

    fn iterative_dominators(succs: &[Vec<usize>], entry: usize) -> Vec<usize> {
        let rpo = reverse_post_order(succs, entry);
        idoms_from(&rpo, &predecessors(succs), succs.len())
    }

    /// `dominance_frontiers` as it was before.
    fn searching_frontiers(succs: &[Vec<usize>], idom: &[usize]) -> Vec<Vec<usize>> {
        let preds = predecessors(succs);
        let mut df = vec![Vec::new(); succs.len()];
        for b in 0..succs.len() {
            if idom[b] == NONE {
                continue;
            }
            let reachable_preds: Vec<usize> = preds[b]
                .iter()
                .copied()
                .filter(|&p| idom[p] != NONE)
                .collect();
            if reachable_preds.len() < 2 {
                continue;
            }
            for p in reachable_preds {
                let mut runner = p;
                while runner != idom[b] {
                    if !df[runner].contains(&b) {
                        df[runner].push(b);
                    }
                    if idom[runner] == runner {
                        break;
                    }
                    runner = idom[runner];
                }
            }
        }
        df
    }

    /// Frontiers from their definition: `b` is in the frontier of `a` if `a`
    /// dominates a predecessor of `b`, but doesn't strictly dominate `b`.
    /// `dominance_frontiers` leaves out blocks with fewer than two reachable
    /// predecessors, and never puts the entry in its own frontier.
    fn require_frontiers(succs: &[Vec<usize>], entry: usize) {
        let idom = dominators(succs, entry);
        let dominance = Dominance::new(&idom, entry);
        let preds = predecessors(succs);
        let frontiers = dominance_frontiers(succs, &idom);
        assert_eq!(frontiers, searching_frontiers(succs, &idom), "{succs:?}");
        for (a, frontier) in frontiers.iter().enumerate() {
            let expected: Vec<usize> = (0..succs.len())
                .filter(|&b| {
                    let reachable = preds[b].iter().filter(|&&p| idom[p] != NONE);
                    !(a == entry && b == entry)
                        && reachable.clone().count() >= 2
                        && reachable.clone().any(|&p| dominance.dominates(a, p))
                        && (a == b || !dominance.dominates(a, b))
                })
                .collect();
            assert_eq!(
                *frontier, expected,
                "frontier of {a} from {entry} in {succs:?}"
            );
        }
    }

    /// Any graph: cycles, irreducible regions, self-loops, repeated edges and
    /// unreachable nodes.
    fn random_graph(state: &mut u64, nodes: usize) -> Vec<Vec<usize>> {
        let mut random = |limit: usize| {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            (*state >> 16) as usize % limit
        };
        (0..nodes)
            .map(|_| (0..random(4)).map(|_| random(nodes)).collect())
            .collect()
    }

    #[test]
    fn dominators_match_both_other_algorithms_on_any_graph() {
        let mut state = 0x2545_f491_4f6c_dd1d;
        for round in 0..20_000 {
            let nodes = 1 + round % 14;
            let graph = random_graph(&mut state, nodes);
            let reversed = reversed_with_exit(&graph);
            for (g, entry) in [(&graph, round % nodes), (&reversed, nodes)] {
                let idom = dominators(g, entry);
                assert_eq!(idom, set_idoms(g, entry), "{g:?} from {entry}");
                assert_eq!(idom, iterative_dominators(g, entry), "{g:?} from {entry}");
            }
            require_frontiers(&graph, round % nodes);
        }
        for round in 0..300 {
            let nodes = 50 + round * 2;
            let graph = random_graph(&mut state, nodes);
            let idom = dominators(&graph, round);
            assert_eq!(idom, iterative_dominators(&graph, round), "{graph:?}");
        }
    }

    /// `depth` loops, each inside the last: headers, then latches.
    fn loop_nest(depth: usize) -> Vec<Vec<usize>> {
        let headers = (0..depth).map(|i| vec![i + 1]);
        let latches = (0..depth).map(|i| vec![depth - 1 - i, depth + i + 1]);
        headers.chain(latches).chain([vec![]]).collect()
    }

    #[test]
    fn dominators_handle_very_deep_loop_nests() {
        let graph = loop_nest(500);
        assert_eq!(dominators(&graph, 0), iterative_dominators(&graph, 0));
        // This is a chain, so each node's immediate dominator is the one
        // before it. The old algorithm would take billions of steps here.
        let graph = loop_nest(100_000);
        let expected: Vec<usize> = (0..graph.len())
            .map(|i: usize| i.saturating_sub(1))
            .collect();
        assert_eq!(dominators(&graph, 0), expected);
    }

    #[test]
    fn dominance_matches_the_immediate_dominator_chains() {
        // A nested loop with an early exit, plus unreachable node 7.
        let g = vec![
            vec![1],
            vec![2, 6],
            vec![3, 4],
            vec![5],
            vec![5],
            vec![2, 1],
            vec![],
            vec![6],
        ];
        let idom = dominators(&g, 0);
        let dominance = Dominance::new(&idom, 0);
        for b in 0..g.len() {
            let mut chain = Vec::new();
            let mut node = b;
            while idom[node] != NONE {
                chain.push(node);
                if idom[node] == node {
                    break;
                }
                node = idom[node];
            }
            for a in 0..g.len() {
                assert_eq!(dominance.dominates(a, b), chain.contains(&a), "{a} {b}");
            }
        }
    }

    #[test]
    fn diamond() {
        // 0 -> 1, 2; 1 -> 3; 2 -> 3
        let g = vec![vec![1, 2], vec![3], vec![3], vec![]];
        let idom = dominators(&g, 0);
        assert_eq!(idom, vec![0, 0, 0, 0]);
        let df = dominance_frontiers(&g, &idom);
        assert_eq!(df[1], vec![3]);
        assert_eq!(df[2], vec![3]);
        assert!(irreducible_edge(&g, 0).is_none());
    }

    #[test]
    fn irreducible() {
        // 0 -> 1, 2; 1 <-> 2
        let g = vec![vec![1, 2], vec![2], vec![1]];
        assert!(irreducible_edge(&g, 0).is_some());
    }

    /// Immediate dominators from the set-based definition: `Dom(entry) =
    /// {entry}`, `Dom(b) = {b} ∪ ⋂ Dom(p)` over the predecessors reached
    /// so far, iterated to the fixed point; the immediate dominator is the
    /// strict dominator with the largest set.
    fn set_idoms(succs: &[Vec<usize>], entry: usize) -> Vec<usize> {
        let n = succs.len();
        let preds = predecessors(succs);
        let reachable: Vec<bool> = {
            let mut r = vec![false; n];
            for b in reverse_post_order(succs, entry) {
                r[b] = true;
            }
            r
        };
        let all: Vec<usize> = (0..n).collect();
        let mut dom: Vec<Vec<usize>> = (0..n)
            .map(|b| if b == entry { vec![entry] } else { all.clone() })
            .collect();
        let mut changed = true;
        while changed {
            changed = false;
            for b in 0..n {
                if b == entry || !reachable[b] {
                    continue;
                }
                let mut next: Option<Vec<usize>> = None;
                for &p in preds[b].iter().filter(|&&p| reachable[p]) {
                    next = Some(match next {
                        None => dom[p].clone(),
                        Some(s) => s.into_iter().filter(|x| dom[p].contains(x)).collect(),
                    });
                }
                let mut next = next.unwrap_or_default();
                if !next.contains(&b) {
                    next.push(b);
                    next.sort_unstable();
                }
                if next != dom[b] {
                    dom[b] = next;
                    changed = true;
                }
            }
        }
        (0..n)
            .map(|b| {
                if !reachable[b] {
                    NONE
                } else if b == entry {
                    entry
                } else {
                    *dom[b]
                        .iter()
                        .filter(|&&d| d != b)
                        .max_by_key(|&&d| dom[d].len())
                        .unwrap()
                }
            })
            .collect()
    }

    /// The reversed graph, entered through a new node that leads to every
    /// node without successors.
    fn reversed_with_exit(succs: &[Vec<usize>]) -> Vec<Vec<usize>> {
        let n = succs.len();
        let mut r = vec![Vec::new(); n + 1];
        for (b, ss) in succs.iter().enumerate() {
            if ss.is_empty() {
                r[n].push(b);
            }
            for &s in ss {
                r[s].push(b);
            }
        }
        r
    }

    fn require_set_dominance(succs: &[Vec<usize>], entry: usize, what: &str) {
        let reversed = reversed_with_exit(succs);
        for (g, entry) in [(succs, entry), (&reversed[..], succs.len())] {
            assert_eq!(dominators(g, entry), set_idoms(g, entry), "{what}: {g:?}");
        }
    }

    /// The dominator trees of each graph and its reverse agree with the set-based
    /// definition on the shapes where a set intersection comes out empty
    /// and on random DAGs with permuted block ids and a nonzero entry.
    #[test]
    fn dominance_matches_the_set_definition() {
        require_set_dominance(
            &[vec![1, 2], vec![], vec![]],
            0,
            "disjoint exits with an empty post-dominator intersection",
        );
        require_set_dominance(
            &[vec![2], vec![2], vec![]],
            0,
            "separate roots with an empty dominator intersection",
        );
        require_set_dominance(
            &[vec![1], vec![1, 2], vec![]],
            0,
            "a self-loop with an exit",
        );
        require_set_dominance(
            &[vec![1], vec![], vec![2], vec![0, 4], vec![1]],
            3,
            "a nonzero entry with permuted block ids",
        );
        let mut state = 0x7b19_a5c3u32;
        let mut word = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state
        };
        for trial in 0..24u32 {
            let count = 8 + trial % 9;
            let mut ids: Vec<usize> = (0..count as usize).collect();
            for size in (2..=count as usize).rev() {
                let k = word() as usize % size;
                ids.swap(size - 1, k);
            }
            if ids[0] == 0 {
                let last = ids.len() - 1;
                ids.swap(0, last);
            }
            let mut succs = vec![Vec::new(); count as usize];
            for position in 0..count - 1 {
                let remaining = count - position - 1;
                let degree = match position {
                    0 => 2,
                    1 => 1,
                    _ => (word() % 3).min(remaining),
                };
                if degree == 0 {
                    continue;
                }
                let first = position + 1 + word() % remaining;
                let edges = &mut succs[ids[position as usize]];
                edges.push(ids[first as usize]);
                if degree == 2 {
                    let mut second = position + 1 + word() % (remaining - 1);
                    if second >= first {
                        second += 1;
                    }
                    edges.push(ids[second as usize]);
                }
                edges.sort_unstable();
            }
            require_set_dominance(&succs, ids[0], &format!("deterministic DAG {trial}"));
        }
    }
}
