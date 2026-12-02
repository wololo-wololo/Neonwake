// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! Which graph values the host can evaluate per draw.

use super::graph::ScalarValueGraph;
use super::memory::MemoryResourceKind;
use super::value::{ScalarOp, ValueId, ValueKind};
use std::collections::{HashMap, HashSet};

/// A value under the active mask it is validated with: `None` outside a
/// first-lane read, and for a value no active mask changes.
type Key = (Option<ValueId>, ValueId);

/// What a validator learned that holds wherever a value is met again. It
/// carries over to a validator of the same graph and table-read count.
/// Planning can add first-lane masks to the graph later. A `mask_dependent`
/// answer found before that can then miss a dependency, but only in the safe
/// direction: a value valid without a mask is valid under any mask, so the
/// worst case is a rejection that a fresh validator wouldn't make.
#[derive(Default)]
pub(super) struct ValidationMemo {
    /// Values accepted: an accepted value never met a value being walked
    /// (that fails), so it is accepted wherever it is met again. Without it
    /// operands shared by many values are walked once per path to them,
    /// exponential in the depth of the sharing.
    valid: HashSet<Key>,
    /// Values rejected without meeting a value walked above them, with
    /// whether the failure was control dependent.
    failed: HashMap<Key, bool>,
    /// [`ScalarValueGraph::depends_on_active_mask`] answers.
    mask_dependent: HashMap<ValueId, bool>,
}

/// Accepts a value only when every node down to its leaves is one the host
/// can evaluate per draw: user data, shader base, scalar reads, flattened
/// table words, invariant phis and uniform operations.
pub struct RuntimeValueValidator<'g> {
    graph: &'g ScalarValueGraph,
    user_data_base: u32,
    user_data_count: u32,
    table_read_count: usize,
    active_mask: Option<ValueId>,
    /// The values being walked, each with its depth.
    visiting: HashMap<Key, usize>,
    /// The lowest depth of a value being walked that the current walk met.
    lowest_met: usize,
    memo: ValidationMemo,
    /// Set when a failure traces back to a phi that is not loop-invariant
    /// (e.g. a hash-table probe): the value genuinely has no single source,
    /// as opposed to an operation or memory shape that is not recognised.
    pub control_dependent: bool,
    /// The validator this one replaced, run instead in reference mode.
    #[cfg(test)]
    reference: Option<super::tests::reference::Validator<'g>>,
}

impl<'g> RuntimeValueValidator<'g> {
    pub fn new(graph: &'g ScalarValueGraph, table_read_count: usize) -> Self {
        Self::resume(graph, table_read_count, ValidationMemo::default())
    }

    /// A validator that starts from what one of the same graph and
    /// table-read count learned.
    pub(super) fn resume(
        graph: &'g ScalarValueGraph,
        table_read_count: usize,
        memo: ValidationMemo,
    ) -> Self {
        RuntimeValueValidator {
            graph,
            user_data_base: graph.user_data_base,
            user_data_count: graph.user_data_count,
            table_read_count,
            active_mask: None,
            visiting: HashMap::new(),
            lowest_met: usize::MAX,
            memo,
            control_dependent: false,
            #[cfg(test)]
            reference: super::tests::reference::old()
                .then(|| super::tests::reference::Validator::new(graph, table_read_count)),
        }
    }

    pub(super) fn into_memo(self) -> ValidationMemo {
        self.memo
    }

    /// Validate `value` resuming `memo`, which keeps what was learned:
    /// `(valid, control_dependent)`.
    pub(super) fn validate_with(
        graph: &ScalarValueGraph,
        table_read_count: usize,
        memo: &mut ValidationMemo,
        value: ValueId,
    ) -> (bool, bool) {
        let mut validator =
            RuntimeValueValidator::resume(graph, table_read_count, std::mem::take(memo));
        let ok = validator.validate(value);
        let control_dependent = validator.control_dependent;
        *memo = validator.into_memo();
        (ok, control_dependent)
    }

    fn key(&mut self, value: ValueId) -> Key {
        let graph = self.graph;
        let memo = &mut self.memo.mask_dependent;
        let mask = self
            .active_mask
            .filter(|_| graph.depends_on_active_mask(value, |_| None, memo));
        (mask, value)
    }

    pub fn validate(&mut self, value: ValueId) -> bool {
        #[cfg(test)]
        if let Some(reference) = &mut self.reference {
            let ok = reference.validate(value);
            self.control_dependent = reference.control_dependent;
            return ok;
        }
        if self.graph.is_constant(value) {
            return true;
        }
        let key = self.key(value);
        if self.memo.valid.contains(&key) {
            return true;
        }
        if let Some(&control_dependent) = self.memo.failed.get(&key) {
            self.control_dependent |= control_dependent;
            return false;
        }
        if let Some(&walked) = self.visiting.get(&key) {
            self.lowest_met = self.lowest_met.min(walked);
            return false;
        }
        let depth = self.visiting.len();
        self.visiting.insert(key, depth);
        let outer_met = std::mem::replace(&mut self.lowest_met, usize::MAX);
        let outer_control_dependent = std::mem::take(&mut self.control_dependent);
        let result = self.validate_node(value);
        self.visiting.remove(&key);
        let met = self.lowest_met;
        let control_dependent = self.control_dependent;
        self.lowest_met = outer_met.min(met);
        self.control_dependent = outer_control_dependent || control_dependent;
        if result {
            self.memo.valid.insert(key);
        } else if met >= depth {
            // The failure met nothing walked above this value: it fails
            // wherever it is met.
            self.memo.failed.insert(key, control_dependent);
        }
        result
    }

    fn validate_node(&mut self, value: ValueId) -> bool {
        #[cfg(test)]
        super::tests::reference::count(super::tests::reference::Counter::ValidatedNode);
        let graph = self.graph;
        let node = graph.node(value);
        // Under a first-lane read, a select on that lane's active mask is its
        // active arm.
        if node.kind == ValueKind::Select && Some(node.operands[0]) == self.active_mask {
            return self.validate(node.operands[1]);
        }
        match node.kind {
            ValueKind::Undefined => return false,
            ValueKind::UserData => {
                let r = node.payload as u32;
                return r >= self.user_data_base && r - self.user_data_base < self.user_data_count;
            }
            ValueKind::ShaderBase | ValueKind::MemoryAperture => return true,
            ValueKind::Phi => {
                return match graph.resolve_invariant_phi(value) {
                    None => {
                        self.control_dependent = true;
                        false
                    }
                    Some(invariant) => self.validate(invariant),
                };
            }
            ValueKind::FirstLane => {
                if node.operands.len() != 2 {
                    return false;
                }
                let outer = self.active_mask.replace(node.operands[1]);
                let ok = self.validate(node.operands[0]);
                self.active_mask = outer;
                return ok;
            }
            ValueKind::ResourceTableWord => return node.payload < self.table_read_count as u64,
            ValueKind::ScalarAddressWord => {
                if !self.is_raw_read(value)
                    || graph.kind(node.operands[0]) != ValueKind::AddressHandle
                {
                    return false;
                }
            }
            ValueKind::ScalarBufferWord => {
                if !self.is_raw_read(value)
                    || graph.kind(node.operands[0]) != ValueKind::BufferHandle
                {
                    return false;
                }
            }
            ValueKind::BufferHandle | ValueKind::SamplerHandle => {
                if node.operands.len() != 4 {
                    return false;
                }
            }
            ValueKind::ImageHandle => {
                if node.operands.len() != 8 {
                    return false;
                }
            }
            ValueKind::AddressHandle => {
                if node.operands.len() != 2 {
                    return false;
                }
            }
            ValueKind::Select => {}
            ValueKind::Operation => {
                if node.op == ScalarOp::Extract64
                    && !matches!(graph.constant_u32(node.operands[1]), Some(0 | 1))
                {
                    return false;
                }
                if !node.op.is_uniform() {
                    return false;
                }
            }
            ValueKind::Constant => return true,
        }
        for i in 0..node.operands.len() {
            if !self.validate(graph.operand(value, i)) {
                return false;
            }
        }
        true
    }

    /// A raw read is a scalar load whose memory record has the matching
    /// scalar kind.
    pub fn is_raw_read(&self, value: ValueId) -> bool {
        is_raw_read(self.graph, value)
    }
}

pub(super) fn is_raw_read(graph: &ScalarValueGraph, value: ValueId) -> bool {
    let node = graph.node(value);
    if !matches!(
        node.kind,
        ValueKind::ScalarAddressWord | ValueKind::ScalarBufferWord
    ) {
        return false;
    }
    let index = node.memory_index();
    if index >= graph.memory.len() {
        return false;
    }
    let kind = graph.memory.get(index).kind;
    (node.kind == ValueKind::ScalarAddressWord && kind == MemoryResourceKind::ScalarAddress)
        || (node.kind == ValueKind::ScalarBufferWord
            && matches!(
                kind,
                MemoryResourceKind::ScalarBuffer | MemoryResourceKind::Buffer
            ))
}
