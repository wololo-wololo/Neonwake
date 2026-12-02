// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! Bounds of every device-address handle, planned after tracking. Optional:
//! an unplannable handle never fails the plan; it is reported so hosts can
//! decide.

use super::evaluator::{ADDRESS_MASK, ResourceRuntimeInputs, RuntimeValueEvaluator};
use super::graph::{EquivalenceIndex, ScalarValueGraph};
use super::memory::{FlatAddressSpace, MemoryAccess, MemoryResourceKind};
use super::plan::ShaderResourcePlan;
use super::value::{ScalarOp, ValueId, ValueKind, ValueType};
use crate::inline_constants;
use std::collections::{HashMap, HashSet};

/// One address handle's planned range: its base value and the signed byte
/// span its accesses reach (unbounded up to [`MAX_RANGE_BYTES`] when an
/// access has a run-time offset).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceAddressRangePlan {
    pub handle: u32,
    pub base_low: ValueId,
    pub base_high: ValueId,
    pub memory_indices: Vec<usize>,
    pub written: bool,
    pub bounded: bool,
    pub first_byte: i64,
    pub end_byte: i64,
    /// The base is host-evaluable.
    pub plannable: bool,
}

impl DeviceAddressRangePlan {
    pub fn extent(&self) -> u64 {
        if self.bounded && self.end_byte > self.first_byte {
            (self.end_byte - self.first_byte) as u64
        } else {
            0
        }
    }
}

/// One handle's evaluated base and extent for one draw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceAddressRange {
    pub handle: u32,
    pub base: u64,
    pub size: u64,
    pub planned: bool,
    pub written: bool,
}

pub const MAX_RANGE_BYTES: u64 = 16 * 1024 * 1024;

/// Device-address paging every emitter uses.
///
/// The page table holds one entry per page of the two guest address ranges
/// memory the GPU reads can lie in: the pages below [`LOW_BYTES`](paging::LOW_BYTES)
/// first, then the pages of the window at [`WINDOW_BASE`](paging::WINDOW_BASE)
/// (automatic memory), then one entry that is always zero, which every
/// other address reads. Host and shader find an address's entry with the
/// same rule ([`paging::entry_of`]).
pub mod paging {
    pub const PAGE_BITS: u32 = 14;
    pub const PAGE_SIZE: u64 = 1 << PAGE_BITS;
    pub const PAGE_OFFSET_MASK: u64 = PAGE_SIZE - 1;
    pub const ADDRESS_MASK: u64 = super::ADDRESS_MASK;
    /// End of the low range (1 TiB).
    pub const LOW_BYTES: u64 = 1 << 40;
    /// The window: 512 GiB at 8 TiB.
    pub const WINDOW_BASE: u64 = 1 << 43;
    pub const WINDOW_BYTES: u64 = 1 << 39;
    pub const LOW_PAGES: u64 = LOW_BYTES >> PAGE_BITS;
    pub const WINDOW_PAGES: u64 = WINDOW_BYTES >> PAGE_BITS;
    /// The entry of every address outside both ranges: always zero.
    pub const NO_ENTRY: u64 = LOW_PAGES + WINDOW_PAGES;
    pub const ENTRY_COUNT: u64 = NO_ENTRY + 1;

    /// The table entry of the page `address` lies in.
    pub const fn entry_of(address: u64) -> u64 {
        if address < LOW_BYTES {
            address >> PAGE_BITS
        } else if address.wrapping_sub(WINDOW_BASE) < WINDOW_BYTES {
            LOW_PAGES + ((address - WINDOW_BASE) >> PAGE_BITS)
        } else {
            NO_ENTRY
        }
    }

    /// The entries of the whole pages of `[address, address + bytes)`
    /// (`address` page aligned): up to two runs `(first entry, address of
    /// its page, pages)`, one per range the bytes lie in.
    pub fn entry_runs(address: u64, bytes: u64) -> impl Iterator<Item = (u64, u64, u64)> {
        let end = address.saturating_add(bytes & !PAGE_OFFSET_MASK);
        [(0, LOW_BYTES), (WINDOW_BASE, WINDOW_BASE + WINDOW_BYTES)]
            .into_iter()
            .filter_map(move |(first, last)| {
                let (from, to) = (address.max(first), end.min(last));
                (from < to).then(|| (entry_of(from), from, (to - from) >> PAGE_BITS))
            })
    }
}

pub(super) fn plan(plan: &mut ShaderResourcePlan) -> Vec<DeviceAddressRangePlan> {
    let mut ranges: Vec<DeviceAddressRangePlan> = Vec::new();
    let mut handles: Vec<ValueId> = Vec::new();
    let mut walk = RangeWalk::new(RANGE_WALK_STEPS);
    // `handles` grouped for the search of an equivalent one.
    let mut handle_index = EquivalenceIndex::default();
    for index in 0..plan.graph.memory.len() {
        let memory = plan.graph.memory.get(index);
        if !matches!(
            memory.kind,
            MemoryResourceKind::Flat
                | MemoryResourceKind::Global
                | MemoryResourceKind::ScalarAddress
        ) || memory.planning_only
        {
            continue;
        }
        let Some(access) = plan.accesses[index] else {
            continue;
        };
        let Some(handle) = access.handle else {
            continue;
        };
        if plan.graph.kind(handle) != ValueKind::AddressHandle
            || plan.graph.operands(handle).len() != 2
        {
            continue;
        }
        // A FLAT address built from an aperture base is an LDS or scratch
        // pointer, routed per lane; it owns no device range.
        if memory.kind == MemoryResourceKind::Flat {
            let space = classify_flat_address(
                plan,
                plan.graph.operand(handle, 1),
                access.active,
                &mut walk,
            );
            plan.graph.memory.get_mut(index).address_space = space;
            if space != FlatAddressSpace::Global {
                continue;
            }
        }
        let memory = plan.graph.memory.get(index).clone();
        let graph = &plan.graph;
        let found = handle_index.find(graph, 0, &[handle], |s| {
            graph.equivalent(handles[s as usize], handle)
        });
        let slot = match found {
            Some(s) => s as usize,
            None => {
                handle_index.insert(graph, 0, &[handle], handles.len() as u32);
                handles.push(handle);
                ranges.push(DeviceAddressRangePlan {
                    handle: ranges.len() as u32,
                    base_low: plan.graph.operand(handle, 0),
                    base_high: plan.graph.operand(handle, 1),
                    memory_indices: Vec::new(),
                    written: false,
                    bounded: true,
                    first_byte: i64::MAX,
                    end_byte: i64::MIN,
                    plannable: false,
                });
                ranges.len() - 1
            }
        };
        // The immediate offset is signed; the span keeps the lowest and
        // highest byte.
        let written = matches!(memory.access, MemoryAccess::Write | MemoryAccess::Atomic);
        let bytes = memory.data_bits.div_ceil(8).max(1) as i64 * memory.data_dwords.max(1) as i64;
        let first_byte = memory.offset as i32 as i64;
        let bounded = is_bounded_offset(plan, index);
        let range = &mut ranges[slot];
        range.memory_indices.push(index);
        range.written |= written;
        range.bounded &= bounded;
        range.first_byte = range.first_byte.min(first_byte);
        range.end_byte = range.end_byte.max(first_byte + bytes);
    }
    for range in &mut ranges {
        range.plannable = plan.validate_runtime_value(range.base_low)
            && plan.validate_runtime_value(range.base_high);
    }
    ranges
}

type Range = (u32, u32);
const EMPTY: Range = (u32::MAX, 0);
const FULL: Range = (0, u32::MAX);

/// Calls one plan's flat-address range walks may make in all; once they
/// are spent every later walk takes the full range.
const RANGE_WALK_STEPS: usize = 1 << 20;

fn is_empty(range: Range) -> bool {
    range.0 > range.1
}

fn union(left: Range, right: Range) -> Range {
    if is_empty(left) {
        right
    } else if is_empty(right) {
        left
    } else {
        (left.0.min(right.0), left.1.max(right.1))
    }
}

/// A FLAT address is local when its high dword provably lies in an
/// aperture: clamped between constants inside the apertures, or derived
/// from an aperture operand.
fn classify_flat_address(
    plan: &ShaderResourcePlan,
    high: ValueId,
    active: Option<ValueId>,
    walk: &mut RangeWalk,
) -> FlatAddressSpace {
    let range = walk.unsigned_range(&plan.graph, high, active);
    let (low, high_bound) = if is_empty(range) {
        (0, u32::MAX)
    } else {
        range
    };
    // Each aperture is one high dword (a 4 GiB window): only a range that
    // holds that single value proves it.
    if low == high_bound {
        if inline_constants::is_shared_aperture_high(low) {
            return FlatAddressSpace::Shared;
        }
        if inline_constants::is_private_aperture_high(low) {
            return FlatAddressSpace::Private;
        }
    }
    classify_by_aperture_operand(plan, high)
}

/// The state of the unsigned range walks of one plan.
///
/// A value on the walk's path reads as empty, so a result that met such a
/// value depends on the path and is never kept; every other result is the
/// same on any path and is kept. A kept value is on no cycle (walking the
/// cycle from it would meet it again), so no later path holds a value its
/// walk went through.
struct RangeWalk {
    /// Path-independent results, by active mask and value.
    known: HashMap<(Option<ValueId>, ValueId), Range>,
    visiting: HashSet<ValueId>,
    steps_left: usize,
}

impl RangeWalk {
    fn new(steps: usize) -> Self {
        RangeWalk {
            known: HashMap::new(),
            visiting: HashSet::new(),
            steps_left: steps,
        }
    }

    /// Conservative unsigned bounds of a 32-bit value as the access sees
    /// it: the full range once the step budget is spent.
    fn unsigned_range(
        &mut self,
        graph: &ScalarValueGraph,
        value: ValueId,
        active: Option<ValueId>,
    ) -> Range {
        match self.range(graph, value, active) {
            Some((range, _)) => range,
            None => {
                self.visiting.clear();
                FULL
            }
        }
    }

    /// The range and whether it met a value on the path; `None` when the
    /// budget ran out.
    fn range(
        &mut self,
        graph: &ScalarValueGraph,
        value: ValueId,
        active: Option<ValueId>,
    ) -> Option<(Range, bool)> {
        self.steps_left = self.steps_left.checked_sub(1)?;
        let node = graph.node(value);
        if node.is_constant() && node.ty == ValueType::U32 {
            return Some(((node.payload as u32, node.payload as u32), false));
        }
        if node.kind == ValueKind::MemoryAperture {
            let aperture = (inline_constants::decode_aperture64(node.payload as u32) >> 32) as u32;
            return Some(((aperture, aperture), false));
        }
        if let Some(&range) = self.known.get(&(active, value)) {
            return Some((range, false));
        }
        if !self.visiting.insert(value) {
            return Some((EMPTY, true));
        }
        let mut on_path = false;
        let mut operand = |walk: &mut Self, o: ValueId| {
            walk.range(graph, o, active).map(|(range, hit)| {
                on_path |= hit;
                range
            })
        };
        let result = match node.kind {
            ValueKind::Select if node.operands.len() == 3 => {
                let on_active = active.is_some_and(|a| {
                    node.operands[0] == a || graph.equivalent(node.operands[0], a)
                });
                if on_active {
                    operand(self, node.operands[1])?
                } else {
                    let a = operand(self, node.operands[1])?;
                    let b = operand(self, node.operands[2])?;
                    union(a, b)
                }
            }
            ValueKind::Phi => {
                let mut range = EMPTY;
                for &o in node.operands.iter() {
                    range = union(range, operand(self, o)?);
                }
                range
            }
            ValueKind::Operation if matches!(node.op, ScalarOp::UMin32 | ScalarOp::UMax32) => {
                let left = operand(self, node.operands[0])?;
                let right = operand(self, node.operands[1])?;
                if is_empty(left) || is_empty(right) {
                    if is_empty(left) { right } else { left }
                } else if node.op == ScalarOp::UMin32 {
                    (left.0.min(right.0), left.1.min(right.1))
                } else {
                    (left.0.max(right.0), left.1.max(right.1))
                }
            }
            _ => FULL,
        };
        self.visiting.remove(&value);
        if !on_path {
            self.known.insert((active, value), result);
        }
        Some((result, on_path))
    }
}

fn classify_by_aperture_operand(plan: &ShaderResourcePlan, high: ValueId) -> FlatAddressSpace {
    let (mut shared, mut private) = (false, false);
    let mut pending = vec![high];
    let mut visited = HashSet::new();
    while let Some(value) = pending.pop() {
        if !visited.insert(value) {
            continue;
        }
        let node = plan.graph.node(value);
        if node.kind == ValueKind::MemoryAperture {
            if inline_constants::is_shared_aperture(node.payload as u32) {
                shared = true;
            } else {
                private = true;
            }
            continue;
        }
        pending.extend(node.operands.iter().copied());
    }
    match (shared, private) {
        (true, true) => FlatAddressSpace::SharedOrPrivate,
        (true, false) => FlatAddressSpace::Shared,
        (false, true) => FlatAddressSpace::Private,
        _ => FlatAddressSpace::Global,
    }
}

/// Bounded when the only run-time term is the immediate offset: a scalar
/// read with a constant offset, or a global access whose vector offset is a
/// constant zero.
fn is_bounded_offset(plan: &ShaderResourcePlan, memory_index: usize) -> bool {
    let graph = &plan.graph;
    let Some(access) = plan.accesses[memory_index] else {
        return false;
    };
    if graph.memory.get(memory_index).kind == MemoryResourceKind::ScalarAddress {
        return access
            .read
            .is_some_and(|r| graph.is_constant(graph.operand(r, 1)));
    }
    access
        .offset
        .is_some_and(|o| graph.constant_u32(o) == Some(0))
}

/// Evaluate the planned ranges for one draw: a bounded range spans its
/// lowest byte to its extent; an unbounded one starts at the lowest
/// immediate and takes the cap.
pub fn evaluate(
    plan: &ShaderResourcePlan,
    inputs: &ResourceRuntimeInputs<'_>,
) -> Vec<DeviceAddressRange> {
    let evaluator = RuntimeValueEvaluator::new(plan, *inputs);
    plan.device_address_ranges
        .iter()
        .map(|range| {
            let base = if range.plannable {
                match (
                    evaluator.evaluate(range.base_low),
                    evaluator.evaluate(range.base_high),
                ) {
                    (Some(low), Some(high)) => {
                        Some((low as u64 | ((high as u64) << 32)) & ADDRESS_MASK)
                    }
                    _ => None,
                }
            } else {
                None
            };
            from_base(range, base)
        })
        .collect()
}

/// One range for a draw from its evaluated 48-bit base (None: unplanned).
pub(super) fn from_base(range: &DeviceAddressRangePlan, base: Option<u64>) -> DeviceAddressRange {
    let first_byte = if range.bounded {
        range.first_byte
    } else {
        range.first_byte.min(0)
    };
    let size = if range.bounded {
        range.extent()
    } else {
        MAX_RANGE_BYTES
    };
    DeviceAddressRange {
        handle: range.handle,
        base: base.map_or(0, |b| b.wrapping_add(first_byte as u64) & ADDRESS_MASK),
        size: if base.is_some() { size } else { 0 },
        planned: base.is_some(),
        written: range.written,
    }
}

#[cfg(test)]
mod tests {
    use super::super::graph::test_support::*;
    use super::*;

    /// The walk before memoization: exponential on shared operands.
    fn reference(
        graph: &ScalarValueGraph,
        value: ValueId,
        active: Option<ValueId>,
        visiting: &mut HashSet<ValueId>,
    ) -> Range {
        let node = graph.node(value);
        if node.is_constant() && node.ty == ValueType::U32 {
            return (node.payload as u32, node.payload as u32);
        }
        if node.kind == ValueKind::MemoryAperture {
            let aperture = (inline_constants::decode_aperture64(node.payload as u32) >> 32) as u32;
            return (aperture, aperture);
        }
        if !visiting.insert(value) {
            return EMPTY;
        }
        let result = match node.kind {
            ValueKind::Select if node.operands.len() == 3 => {
                let on_active = active.is_some_and(|a| {
                    node.operands[0] == a || graph.equivalent(node.operands[0], a)
                });
                if on_active {
                    reference(graph, node.operands[1], active, visiting)
                } else {
                    let a = reference(graph, node.operands[1], active, visiting);
                    let b = reference(graph, node.operands[2], active, visiting);
                    union(a, b)
                }
            }
            ValueKind::Phi => {
                let mut range = EMPTY;
                for &o in node.operands.iter() {
                    range = union(range, reference(graph, o, active, visiting));
                }
                range
            }
            ValueKind::Operation if matches!(node.op, ScalarOp::UMin32 | ScalarOp::UMax32) => {
                let left = reference(graph, node.operands[0], active, visiting);
                let right = reference(graph, node.operands[1], active, visiting);
                if is_empty(left) || is_empty(right) {
                    if is_empty(left) { right } else { left }
                } else if node.op == ScalarOp::UMin32 {
                    (left.0.min(right.0), left.1.min(right.1))
                } else {
                    (left.0.max(right.0), left.1.max(right.1))
                }
            }
            _ => (0, u32::MAX),
        };
        visiting.remove(&value);
        result
    }

    fn steps_taken(walk: &RangeWalk, budget: usize) -> usize {
        budget - walk.steps_left
    }

    /// One walk shared by every query of a graph, as one plan shares it,
    /// answers each exactly as the old walk did: on shared operands, loops
    /// through phis, and selects on the active mask.
    #[test]
    fn memoized_ranges_match_the_old_walk() {
        let mut rng = Rng(0x0123_4567_89AB_CDEF);
        let mut compared = 0;
        for size in [0, 1, 3, 8, 16, 30] {
            for _ in 0..60 {
                let (mut graph, values) = random_graph(&mut rng, size);
                let [c0, c1] = conditions(&mut graph);
                let mut walk = RangeWalk::new(RANGE_WALK_STEPS);
                for active in [None, Some(c0), Some(c1)] {
                    for _ in 0..2 {
                        for &value in &values {
                            let old = reference(&graph, value, active, &mut HashSet::new());
                            assert_eq!(walk.unsigned_range(&graph, value, active), old);
                            compared += 1;
                        }
                    }
                }
                assert!(walk.steps_left > 0);
            }
        }
        assert!(compared > 10_000);
    }

    /// With any budget a walk is exact, or takes the full range when it ran
    /// out (and only then).
    #[test]
    fn a_spent_budget_takes_the_full_range() {
        let mut rng = Rng(0xFEED_F00D_1234_5678);
        let (mut exact, mut spent) = (0, 0);
        for _ in 0..200 {
            let (graph, values) = random_graph(&mut rng, 16);
            for &value in &values {
                let budget = rng.below(24);
                let mut walk = RangeWalk::new(budget);
                let old = reference(&graph, value, None, &mut HashSet::new());
                match walk.range(&graph, value, None) {
                    Some((range, _)) => {
                        assert_eq!(range, old);
                        exact += 1;
                    }
                    None => {
                        assert_eq!(walk.steps_left, 0);
                        assert_eq!(walk.unsigned_range(&graph, value, None), FULL);
                        spent += 1;
                    }
                }
            }
        }
        assert!(exact > 100 && spent > 100, "{exact} exact, {spent} spent");
    }

    /// `n × v_min_u32 v6, v6, v6`: each minimum reads one value twice.
    fn min_chain(graph: &mut ScalarValueGraph, mut value: ValueId, n: usize) -> ValueId {
        for _ in 0..n {
            value = graph.operation(ScalarOp::UMin32, ValueType::U32, &[value, value]);
        }
        value
    }

    /// The old walk took 2^n calls.
    #[test]
    fn a_shared_minimum_chain_is_walked_once() {
        for n in [16, 200, 1000] {
            let mut graph = empty_graph();
            let [c0, _] = conditions(&mut graph);
            let (five, nine) = (graph.constant(5), graph.constant(9));
            let start = graph.select(c0, five, nine);
            let end = min_chain(&mut graph, start, n);
            let mut walk = RangeWalk::new(RANGE_WALK_STEPS);
            assert_eq!(walk.unsigned_range(&graph, end, None), (5, 9));
            // Each minimum: itself and one cached operand; then the select.
            assert_eq!(steps_taken(&walk, RANGE_WALK_STEPS), 2 * n + 3);
        }
    }

    /// The `flatmin 200` program: 200 `v_min_u32 v6, v6, v6` on a FLAT
    /// address's high dword, then the load.
    #[test]
    fn a_flat_address_behind_a_minimum_chain_plans() {
        use crate::testing::asm::*;
        let mut words = vec![vop1(1, 5, 0), vop1(1, 6, 1)];
        words.extend([vop2(0x13, 6, 256 + 6, 6); 200]);
        words.extend([0xDC30_0000, 0x007D_0005]);
        let plan = extract(&words).unwrap();
        assert_eq!(plan.device_address_ranges.len(), 1);
    }

    /// A minimum chain around a loop: no value in the loop is path
    /// independent, so the walk stops at its budget.
    #[test]
    fn a_minimum_chain_in_a_loop_stops_at_the_budget() {
        let looped = |n| {
            let mut graph = empty_graph();
            let five = graph.constant(5);
            let phi = graph.phi(1, ValueType::U32);
            let end = min_chain(&mut graph, phi, n);
            graph.set_phi_operands(phi, vec![0, 1], vec![five, end]);
            (graph, phi, five)
        };
        // Short enough for the old walk: exact with the budget it needs,
        // the full range without.
        let (graph, phi, _) = looped(12);
        let old = reference(&graph, phi, None, &mut HashSet::new());
        assert_eq!(old, (5, 5));
        let mut walk = RangeWalk::new(RANGE_WALK_STEPS);
        assert_eq!(walk.unsigned_range(&graph, phi, None), old);
        assert!(steps_taken(&walk, RANGE_WALK_STEPS) > 1000);
        assert_eq!(RangeWalk::new(1000).unsigned_range(&graph, phi, None), FULL);

        let (graph, phi, five) = looped(200);
        let mut walk = RangeWalk::new(RANGE_WALK_STEPS);
        assert_eq!(walk.unsigned_range(&graph, phi, None), FULL);
        assert_eq!(walk.steps_left, 0);
        // A spent budget stays spent for the rest of the plan.
        assert_eq!(walk.unsigned_range(&graph, five, None), FULL);
    }
}
