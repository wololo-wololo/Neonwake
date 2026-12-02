// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! The planning algorithms the complexity fixes replaced, kept as they were,
//! and a reference mode that runs them instead of the new ones. Every plan a
//! unit test extracts is planned both ways ([`check`]): the two plans and
//! their materialisations must be identical.

use super::super::ResourcePlanError;
use super::super::evaluator::ResourceRuntimeInputs;
use super::super::graph::ScalarValueGraph;
use super::super::info::{ResourceTableRead, ShaderStage};
use super::super::memory::MemoryResourceKind;
use super::super::plan::{PlanOptions, ShaderResourcePlan};
use super::super::table_reads::TableReadPlan;
use super::super::validator::is_raw_read;
use super::super::value::{ScalarOp, ValueId, ValueKind};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

thread_local! {
    static OLD: Cell<bool> = const { Cell::new(false) };
}

/// The replaced algorithms run instead of the new ones on this thread.
pub(in super::super) fn old() -> bool {
    OLD.with(Cell::get)
}

/// Steps the complexity regression tests bound.
#[derive(Clone, Copy, Debug)]
pub(in super::super) enum Counter {
    /// `equivalent` steps (pairs compared).
    Equivalent,
    /// Values a [`super::super::RuntimeValueValidator`] walks.
    ValidatedNode,
    /// Results an evaluator keeps.
    EvaluatorEntry,
    /// Values `is_runtime_derivable` walks.
    DerivableNode,
    /// Values walked for what they rest on (undefined origins, scalar
    /// buffer reads).
    WalkedNode,
}

thread_local! {
    static COUNTS: Cell<[u64; 5]> = const { Cell::new([0; 5]) };
}

pub(in super::super) fn count(counter: Counter) {
    COUNTS.with(|c| {
        let mut counts = c.get();
        counts[counter as usize] += 1;
        c.set(counts);
    });
}

/// The counts on this thread since the last call.
pub(in super::super) fn take_counts() -> [u64; 5] {
    COUNTS.with(|c| c.replace([0; 5]))
}

/// `f` run with the replaced algorithms.
pub(in super::super) fn with_old<T>(f: impl FnOnce() -> T) -> T {
    let outer = OLD.with(|o| o.replace(true));
    let result = f();
    OLD.with(|o| o.set(outer));
    result
}

/// Everything a plan holds, in a stable order (hash maps sorted), except
/// its process-unique id and the graph's caches.
pub(in super::super) fn fingerprint(
    plan: &Result<ShaderResourcePlan, ResourcePlanError>,
) -> String {
    let plan = match plan {
        Ok(plan) => plan,
        Err(e) => return format!("error: {e}"),
    };
    let mut out = String::new();
    let graph = &plan.graph;
    for value in graph.values() {
        let _ = writeln!(out, "{value:?} {:?}", graph.node(value));
    }
    let _ = writeln!(out, "memory {:?}", graph.memory.entries());
    let _ = writeln!(out, "accesses {:?}", plan.accesses);
    let _ = writeln!(out, "sources {:?}", plan.descriptor_sources);
    let _ = writeln!(out, "materialization {:?}", plan.materialization_sources);
    let _ = writeln!(out, "branches {:?}", plan.resource_branches);
    let _ = writeln!(out, "table {:?}", plan.table_reads);
    let mut slots: Vec<_> = plan.flattened_slot_by_memory_index.iter().collect();
    slots.sort();
    let _ = writeln!(out, "slots {slots:?}");
    let _ = writeln!(out, "dynamic {:?}", plan.dynamic_reads);
    let _ = writeln!(out, "clean {:?}", plan.clean_flat_slots);
    let _ = writeln!(out, "indirect {:?}", plan.indirect_images);
    let mut suppressed: Vec<_> = plan.suppressed_memory.iter().collect();
    suppressed.sort();
    let _ = writeln!(out, "suppressed {suppressed:?}");
    let _ = writeln!(out, "candidates {:?}", plan.buffer_candidate_tables);
    let _ = writeln!(
        out,
        "specialization memory {}",
        plan.requires_specialization_memory
    );
    let _ = writeln!(out, "info {:?}", plan.info);
    let _ = writeln!(out, "ranges {:?}", plan.device_address_ranges);
    let mut written: Vec<_> = plan.written_range_slot_by_handle.iter().collect();
    written.sort();
    let _ = writeln!(out, "written {written:?}");
    out
}

/// A deterministic guest word for `address`.
fn guest_word(address: u64, seed: u32) -> u32 {
    let mut x = (address as u32 ^ (address >> 32) as u32).wrapping_add(seed);
    x ^= x >> 16;
    x = x.wrapping_mul(0x7FEB_352D);
    x ^= x >> 15;
    x
}

/// The materialisations of `plan` with the new evaluator and the replaced
/// one, over a few synthetic draws.
pub(in super::super) fn materializations(plan: &ShaderResourcePlan) -> [String; 2] {
    let run = || {
        let mut out = String::new();
        for seed in 0..3u32 {
            let user_data: Vec<u32> = (0..plan.user_data_count())
                .map(|i| match seed {
                    0 => 0,
                    _ => guest_word(i as u64, seed) & 0xFFFF_FFF0,
                })
                .collect();
            let read = move |a: u64| Some(if seed == 0 { 0 } else { guest_word(a, seed) });
            let mut inputs = ResourceRuntimeInputs::new(&user_data, 0x1000_0000);
            inputs.read_memory = Some(&read);
            inputs.read_clean_memory = Some(&read);
            let _ = writeln!(
                out,
                "{:?}",
                super::super::materialize::materialize(plan, &inputs)
            );
            let _ = writeln!(
                out,
                "{:?}",
                super::super::evaluator::flatten_resource_table(plan, &inputs)
            );
        }
        out
    };
    let new = run();
    let old = with_old(run);
    [new, old]
}

/// Plan `graph` with the new algorithms and the replaced ones, and check
/// both plans and their materialisations are identical.
pub(in super::super) fn check(
    graph: &ScalarValueGraph,
    stage: ShaderStage,
    hash: u64,
    options: PlanOptions,
) {
    if old() {
        return;
    }
    let new = ShaderResourcePlan::from_graph_with(graph.clone(), stage, hash, options);
    let reference =
        with_old(|| ShaderResourcePlan::from_graph_with(graph.clone(), stage, hash, options));
    assert_eq!(fingerprint(&new), fingerprint(&reference), "plans differ");
    if let Ok(plan) = &new {
        let [new, old] = materializations(plan);
        assert_eq!(new, old, "materialisations differ");
    }
}

// ---- the validator before its failure memo and mask-free keys ----

pub(in super::super) struct Validator<'g> {
    graph: &'g ScalarValueGraph,
    user_data_base: u32,
    user_data_count: u32,
    table_read_count: usize,
    active_mask: Option<ValueId>,
    visiting: HashSet<(Option<ValueId>, ValueId)>,
    valid: HashSet<(Option<ValueId>, ValueId)>,
    pub control_dependent: bool,
}

impl<'g> Validator<'g> {
    pub fn new(graph: &'g ScalarValueGraph, table_read_count: usize) -> Self {
        Validator {
            graph,
            user_data_base: graph.user_data_base,
            user_data_count: graph.user_data_count,
            table_read_count,
            active_mask: None,
            visiting: HashSet::new(),
            valid: HashSet::new(),
            control_dependent: false,
        }
    }

    pub fn validate(&mut self, value: ValueId) -> bool {
        let key = (self.active_mask, value);
        if self.graph.is_constant(value) || self.valid.contains(&key) {
            return true;
        }
        if !self.visiting.insert(key) {
            return false;
        }
        let result = self.validate_node(value);
        self.visiting.remove(&key);
        if result {
            self.valid.insert(key);
        }
        result
    }

    fn validate_node(&mut self, value: ValueId) -> bool {
        count(Counter::ValidatedNode);
        let graph = self.graph;
        let node = graph.node(value);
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
                if !is_raw_read(graph, value)
                    || graph.kind(node.operands[0]) != ValueKind::AddressHandle
                {
                    return false;
                }
            }
            ValueKind::ScalarBufferWord => {
                if !is_raw_read(graph, value)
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
}

// ---- table-read planning before the class index and shared validator ----

struct Planner<'g> {
    graph: &'g mut ScalarValueGraph,
    options: PlanOptions,
    stage: ShaderStage,
    hash: u64,
    reads: Vec<ResourceTableRead>,
    dynamic_reads: Vec<ValueId>,
    patches: Vec<(ValueId, u32)>,
    visiting: Vec<ValueId>,
    visited: HashSet<ValueId>,
}

pub(in super::super) fn plan_table_reads(
    graph: &mut ScalarValueGraph,
    stage: ShaderStage,
    hash: u64,
    options: PlanOptions,
) -> Result<TableReadPlan, ResourcePlanError> {
    Planner {
        graph,
        options,
        stage,
        hash,
        reads: Vec::new(),
        dynamic_reads: Vec::new(),
        patches: Vec::new(),
        visiting: Vec::new(),
        visited: HashSet::new(),
    }
    .run()
}

impl Planner<'_> {
    fn fail(&self, pc: u32, message: impl std::fmt::Display) -> ResourcePlanError {
        ResourcePlanError::new(format!(
            "shader resource-table planning failed: hash=0x{:016X} stage={:?} pc=0x{pc:08X} {message}",
            self.hash, self.stage
        ))
    }

    fn run(mut self) -> Result<TableReadPlan, ResourcePlanError> {
        for value in self.graph.values() {
            let node = self.graph.node(value);
            if matches!(
                node.kind,
                ValueKind::ScalarAddressWord | ValueKind::ScalarBufferWord
            ) && node.memory_index() < self.graph.memory.len()
            {
                let entry = self.graph.memory.get(node.memory_index());
                let crosswired = (node.kind == ValueKind::ScalarAddressWord
                    && entry.kind == MemoryResourceKind::ScalarBuffer)
                    || (node.kind == ValueKind::ScalarBufferWord
                        && entry.kind == MemoryResourceKind::ScalarAddress);
                if crosswired {
                    return Err(self.fail(
                        entry.pc,
                        format!("{:?} has incompatible scalar memory metadata", node.kind),
                    ));
                }
            }
        }

        let accesses = self.graph.accesses.clone();
        for (index, access) in accesses.iter().enumerate() {
            let Some(access) = access else { continue };
            if index < self.graph.memory.len()
                && self
                    .options
                    .device_buffer_read(self.graph.memory.get(index))
            {
                continue;
            }
            for handle in [access.handle, access.sampler_handle].into_iter().flatten() {
                for dword in self.graph.operands(handle).to_vec() {
                    self.collect(dword, 0)?;
                }
            }
        }

        let validator_read_count = self.reads.len();
        let flatten = self.options.flatten_data_reads;
        for access in accesses.iter().flatten().filter(|_| flatten) {
            let Some(read) = access.read else { continue };
            if self.graph.kind(read) == ValueKind::ScalarAddressWord
                && is_raw_read(self.graph, read)
                && self.graph.is_constant(self.graph.operand(read, 1))
                && Validator::new(self.graph, validator_read_count).validate(read)
            {
                let pc = self
                    .graph
                    .memory
                    .get(self.graph.node(read).memory_index())
                    .pc;
                self.collect(read, pc)?;
            }
        }

        let mut replacements = HashMap::new();
        let mut flattened_slot_by_memory_index = HashMap::new();
        for &(read, slot) in &self.patches {
            let word = self.graph.resource_table_word(slot);
            replacements.insert(read, word);
            let memory_index = self.graph.node(read).memory_index();
            if memory_index < self.graph.memory.len() {
                self.graph.memory.get_mut(memory_index).planning_only = true;
                if flattened_slot_by_memory_index
                    .insert(memory_index, slot)
                    .is_some()
                {
                    let pc = self.graph.memory.get(memory_index).pc;
                    return Err(self.fail(pc, "memory access is flattened twice"));
                }
            }
        }
        Ok(TableReadPlan {
            reads: self.reads,
            dynamic_reads: self.dynamic_reads,
            replacements,
            flattened_slot_by_memory_index,
        })
    }

    fn collect(&mut self, value: ValueId, use_pc: u32) -> Result<(), ResourcePlanError> {
        if self.graph.is_constant(value) {
            return Ok(());
        }
        if let Some(cycle) = self.visiting.iter().position(|&v| v == value) {
            if self.visiting[cycle..]
                .iter()
                .any(|&v| self.graph.kind(v) == ValueKind::Phi)
            {
                return Ok(());
            }
            return Err(self.fail(
                use_pc,
                format!(
                    "cyclic planning value {:?} without a phi",
                    self.graph.kind(value)
                ),
            ));
        }
        if !self.visited.insert(value) {
            return Ok(());
        }
        self.visiting.push(value);
        for operand in self.graph.operands(value).to_vec() {
            self.collect(operand, use_pc)?;
        }
        self.visiting.pop();
        if !is_raw_read(self.graph, value) {
            return Ok(());
        }
        let offset = self.graph.operand(value, 1);
        if !self.graph.is_constant(offset) {
            if !self.dynamic_reads.contains(&value) {
                self.dynamic_reads.push(value);
            }
            return Ok(());
        }
        if !Validator::new(self.graph, 0).validate(value) {
            return Ok(());
        }
        for slot in 0..self.reads.len() {
            if self.graph.equivalent(value, self.reads[slot].value) {
                self.patches.push((value, slot as u32));
                return Ok(());
            }
        }
        let slot = self.reads.len() as u32;
        self.reads.push(ResourceTableRead {
            value,
            flat_offset: slot,
        });
        self.patches.push((value, slot));
        Ok(())
    }
}
