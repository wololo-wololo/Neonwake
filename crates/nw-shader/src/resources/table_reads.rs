// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! Collects the scalar reads reachable from descriptor handles. Reads with
//! an immediate offset get compact flattened-table slots the host fills per
//! draw; reads with a dynamic offset stay explicit.

use super::ResourcePlanError;
use super::graph::{EquivalenceIndex, ScalarValueGraph};
use super::info::{ResourceTableRead, ShaderStage};
use super::memory::MemoryResourceKind;
use super::plan::PlanOptions;
use super::validator::{RuntimeValueValidator, ValidationMemo, is_raw_read};
use super::value::{ValueId, ValueKind};
use std::collections::{HashMap, HashSet};

pub(super) struct TableReadPlan {
    pub reads: Vec<ResourceTableRead>,
    pub dynamic_reads: Vec<ValueId>,
    pub replacements: HashMap<ValueId, ValueId>,
    pub flattened_slot_by_memory_index: HashMap<usize, u32>,
}

struct Planner<'g> {
    graph: &'g mut ScalarValueGraph,
    options: PlanOptions,
    stage: ShaderStage,
    hash: u64,
    reads: Vec<ResourceTableRead>,
    /// `reads` grouped for the search of an equivalent one.
    slots: EquivalenceIndex,
    dynamic_reads: Vec<ValueId>,
    patches: Vec<(ValueId, u32)>,
    /// The values being collected, innermost last, each with the operand
    /// it goes on with.
    path: Vec<(ValueId, usize)>,
    /// The values on `path`, each with the number of phis before it.
    on_path: HashMap<ValueId, usize>,
    phis_on_path: usize,
    visited: HashSet<ValueId>,
    /// What validation without table words learned so far.
    validation: ValidationMemo,
}

/// With `options.flatten_data_reads` raw scalar reads of data at
/// host-evaluable addresses get slots too (else the program performs them);
/// with `options.buffers_on_device` the descriptors of buffer reads the
/// program addresses itself get none.
pub(super) fn plan(
    graph: &mut ScalarValueGraph,
    stage: ShaderStage,
    hash: u64,
    options: PlanOptions,
) -> Result<TableReadPlan, ResourcePlanError> {
    #[cfg(test)]
    if super::tests::reference::old() {
        return super::tests::reference::plan_table_reads(graph, stage, hash, options);
    }
    Planner {
        graph,
        options,
        stage,
        hash,
        reads: Vec::new(),
        slots: EquivalenceIndex::default(),
        dynamic_reads: Vec::new(),
        patches: Vec::new(),
        path: Vec::new(),
        on_path: HashMap::new(),
        phis_on_path: 0,
        visited: HashSet::new(),
        validation: ValidationMemo::default(),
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
        let mut validation = ValidationMemo::default();
        for access in accesses.iter().flatten().filter(|_| flatten) {
            let Some(read) = access.read else { continue };
            if self.graph.kind(read) == ValueKind::ScalarAddressWord
                && is_raw_read(self.graph, read)
                && self.graph.is_constant(self.graph.operand(read, 1))
                && RuntimeValueValidator::validate_with(
                    self.graph,
                    validator_read_count,
                    &mut validation,
                    read,
                )
                .0
            {
                let pc = self
                    .graph
                    .memory
                    .get(self.graph.node(read).memory_index())
                    .pc;
                self.collect(read, pc)?;
            }
        }

        // Equivalent reads share one host read, but each instruction loads
        // its destination from that slot instead of reading guest memory.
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

    /// Collect the reads `value` rests on, operands before their users.
    /// The walk keeps its own stack: operand chains are as long as the
    /// program.
    fn collect(&mut self, value: ValueId, use_pc: u32) -> Result<(), ResourcePlanError> {
        self.enter(value, use_pc)?;
        while let Some(&mut (current, ref mut next)) = self.path.last_mut() {
            if let Some(&operand) = self.graph.operands(current).get(*next) {
                *next += 1;
                self.enter(operand, use_pc)?;
                continue;
            }
            self.path.pop();
            self.on_path.remove(&current);
            if self.graph.kind(current) == ValueKind::Phi {
                self.phis_on_path -= 1;
            }
            self.finish(current);
        }
        Ok(())
    }

    /// Start walking `value` unless it is a constant, walked already, or
    /// on the path (a cycle, which must pass through a phi).
    fn enter(&mut self, value: ValueId, use_pc: u32) -> Result<(), ResourcePlanError> {
        if self.graph.is_constant(value) {
            return Ok(());
        }
        if let Some(&phis_before) = self.on_path.get(&value) {
            if self.phis_on_path > phis_before {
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
        self.on_path.insert(value, self.phis_on_path);
        if self.graph.kind(value) == ValueKind::Phi {
            self.phis_on_path += 1;
        }
        self.path.push((value, 0));
        Ok(())
    }

    /// Give a collected read its slot, or list it as dynamic.
    fn finish(&mut self, value: ValueId) {
        if !is_raw_read(self.graph, value) {
            return;
        }
        let offset = self.graph.operand(value, 1);
        if !self.graph.is_constant(offset) {
            // Each value is finished once.
            self.dynamic_reads.push(value);
            return;
        }
        // A read whose address depends on values the host cannot know (a loop
        // over data the shader loaded itself) is performed on the device.
        let graph = &*self.graph;
        if !RuntimeValueValidator::validate_with(graph, 0, &mut self.validation, value).0 {
            return;
        }
        let reads = &self.reads;
        let found = self.slots.find(graph, 0, &[value], |slot| {
            graph.equivalent(value, reads[slot as usize].value)
        });
        let slot = match found {
            Some(slot) => slot,
            None => {
                let slot = self.reads.len() as u32;
                self.slots.insert(graph, 0, &[value], slot);
                self.reads.push(ResourceTableRead {
                    value,
                    flat_offset: slot,
                });
                slot
            }
        };
        self.patches.push((value, slot));
    }
}
