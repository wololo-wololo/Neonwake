// RustPS5Emu (RPS5E)
// Copyright (C) 2026 Vladislav Tislenko aka keklick1337
// SPDX-License-Identifier: GPL-2.0-only
// Modified for Neonwake on 2026-12-01; see docs/RPS5E_REUSE.md.

//! The uniform value graph of one program.
//!
//! Every value a descriptor can be assembled from, symbolic in the user-data
//! SGPRs at entry and in the shader base. Nodes live in an arena and are
//! interned: equal structure yields the same [`ValueId`], and operations over
//! constants fold, so revisiting a block during the fixpoint reproduces its
//! values exactly.

use super::ResourcePlanError;
use super::memory::MemoryAccessTable;
use super::value::*;
use crate::inline_constants;
use crate::ir::ControlFlowGraph;
use crate::ir_types::*;
use crate::opcode::Opcode;
use crate::translate::InitialExec;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Mutex;

/// The graph values one memory access reads its descriptor from.
///
/// `active` is the EXEC mask the access runs under: a lane outside it
/// performs no access, so a lane-masked register write under the same mask
/// contributes only its new value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryAccessBinding {
    /// V#, T#, or address handle.
    pub handle: Option<ValueId>,
    pub sampler_handle: Option<ValueId>,
    /// The read node of a scalar load (or uniform buffer load).
    pub read: Option<ValueId>,
    /// The uniform vector offset of a global access.
    pub offset: Option<ValueId>,
    pub active: Option<ValueId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct InternKey {
    kind: ValueKind,
    ty: ValueType,
    op: ScalarOp,
    payload: u64,
    identity: u64,
    operands: Box<[ValueId]>,
}

/// The uniform value graph of one program (see the module docs).
#[derive(Debug)]
pub struct ScalarValueGraph {
    pub(super) program: Program,
    pub(super) cfg: ControlFlowGraph,
    pub(super) memory: MemoryAccessTable,
    pub(super) user_data_base: u32,
    pub(super) user_data_count: u32,
    /// A wave32 lane mask fills one SGPR; wave64 an aligned pair.
    pub(super) wave_size: u32,
    nodes: Vec<Node>,
    interned: HashMap<InternKey, ValueId>,
    /// Index-aligned with the memory table; `None` when the access has no
    /// descriptor value.
    pub(super) accesses: Vec<Option<MemoryAccessBinding>>,
    /// The condition of each conditional branch, by branch pc.
    pub(super) branch_conditions: BTreeMap<u32, ValueId>,
    /// The instruction each per-instruction undefined node came from.
    undefined_origins: HashMap<ValueId, (u32, Opcode)>,
    /// S_FF1 results keyed to their instruction (their input guard can
    /// differ between scans).
    bit_scan_instructions: HashMap<ValueId, u32>,
    /// The instruction the builder is translating, for diagnostics.
    pub(super) builder_instruction: Option<(u32, Opcode)>,
    /// Phi → its invariant value (`None`: it merges different values).
    invariant_phis: Mutex<HashMap<ValueId, Option<ValueId>>>,
    /// The active mask of every first-lane read.
    first_lane_masks: HashSet<ValueId>,
}

impl Clone for ScalarValueGraph {
    fn clone(&self) -> Self {
        ScalarValueGraph {
            program: self.program.clone(),
            cfg: self.cfg.clone(),
            memory: self.memory.clone(),
            user_data_base: self.user_data_base,
            user_data_count: self.user_data_count,
            wave_size: self.wave_size,
            nodes: self.nodes.clone(),
            interned: self.interned.clone(),
            accesses: self.accesses.clone(),
            branch_conditions: self.branch_conditions.clone(),
            undefined_origins: self.undefined_origins.clone(),
            bit_scan_instructions: self.bit_scan_instructions.clone(),
            builder_instruction: self.builder_instruction,
            invariant_phis: Mutex::new(self.invariant_phis.lock().unwrap().clone()),
            first_lane_masks: self.first_lane_masks.clone(),
        }
    }
}

/// The longest [`ScalarValueGraph::describe`] output kept whole, in bytes.
pub const DESCRIPTION_LIMIT: usize = 4096;
/// The end of a description cut at [`DESCRIPTION_LIMIT`].
pub const DESCRIPTION_TRUNCATED: &str = "...(truncated)";

/// Per-query state of a structural-equivalence walk: the phis whose
/// invariant value is being resolved further up the stack.
#[derive(Default)]
struct EquivalenceContext {
    resolving: HashSet<ValueId>,
}

impl ScalarValueGraph {
    /// Build the graph of `program`: user-data SGPRs `user_data_base ..
    /// user_data_base + user_data_count` are symbolic at entry. Buffer loads at
    /// `fixed_function_vertex_loads` pcs are left out of the memory table.
    pub fn build(
        program: Program,
        user_data_base: u32,
        user_data_count: u32,
        fixed_function_vertex_loads: Option<&HashSet<u32>>,
        wave_size: u32,
    ) -> Result<Self, ResourcePlanError> {
        Self::build_with_initial_exec(
            program,
            user_data_base,
            user_data_count,
            fixed_function_vertex_loads,
            wave_size,
            None,
        )
    }

    pub(crate) fn build_with_initial_exec(
        program: Program,
        user_data_base: u32,
        user_data_count: u32,
        fixed_function_vertex_loads: Option<&HashSet<u32>>,
        wave_size: u32,
        initial_exec: Option<InitialExec>,
    ) -> Result<Self, ResourcePlanError> {
        let cfg = ControlFlowGraph::build(
            &program.instructions,
            &crate::cfg::calls::CallResolver::new(&program, true),
        );
        let memory = MemoryAccessTable::build(&program, fixed_function_vertex_loads);
        let mut graph = ScalarValueGraph {
            program,
            cfg,
            memory,
            user_data_base,
            user_data_count,
            wave_size,
            nodes: Vec::new(),
            interned: HashMap::new(),
            accesses: Vec::new(),
            branch_conditions: BTreeMap::new(),
            undefined_origins: HashMap::new(),
            bit_scan_instructions: HashMap::new(),
            builder_instruction: None,
            invariant_phis: Mutex::new(HashMap::new()),
            first_lane_masks: HashSet::new(),
        };
        super::builder::run(&mut graph, initial_exec)?;
        Ok(graph)
    }

    // ---- accessors ----

    pub fn program(&self) -> &Program {
        &self.program
    }

    pub fn control_flow(&self) -> &ControlFlowGraph {
        &self.cfg
    }

    pub fn memory(&self) -> &MemoryAccessTable {
        &self.memory
    }

    pub fn user_data_base(&self) -> u32 {
        self.user_data_base
    }

    pub fn user_data_count(&self) -> u32 {
        self.user_data_count
    }

    pub fn wave_size(&self) -> u32 {
        self.wave_size
    }

    /// Handles each memory access reads, as built (before table flattening).
    pub fn accesses(&self) -> &[Option<MemoryAccessBinding>] {
        &self.accesses
    }

    pub fn branch_conditions(&self) -> &BTreeMap<u32, ValueId> {
        &self.branch_conditions
    }

    pub fn node(&self, id: ValueId) -> &Node {
        &self.nodes[id.index()]
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Every node in creation order.
    pub fn values(&self) -> impl Iterator<Item = ValueId> + '_ {
        (0..self.nodes.len() as u32).map(ValueId)
    }

    pub fn kind(&self, id: ValueId) -> ValueKind {
        self.nodes[id.index()].kind
    }

    pub fn operands(&self, id: ValueId) -> &[ValueId] {
        &self.nodes[id.index()].operands
    }

    pub fn operand(&self, id: ValueId, index: usize) -> ValueId {
        self.nodes[id.index()].operands[index]
    }

    pub fn is_constant(&self, id: ValueId) -> bool {
        self.nodes[id.index()].is_constant()
    }

    pub fn is_undefined(&self, id: ValueId) -> bool {
        self.nodes[id.index()].is_undefined()
    }

    /// The constant value of a U32 constant node.
    pub fn constant_u32(&self, id: ValueId) -> Option<u32> {
        let n = &self.nodes[id.index()];
        (n.is_constant()).then_some(n.payload as u32)
    }

    /// The instruction an undefined node came from, when known.
    pub fn undefined_origin(&self, id: ValueId) -> Option<(u32, Opcode)> {
        self.undefined_origins.get(&id).copied()
    }

    // ---- node creation ----

    fn intern(
        &mut self,
        kind: ValueKind,
        ty: ValueType,
        payload: u64,
        op: ScalarOp,
        operands: &[ValueId],
        identity: u64,
    ) -> ValueId {
        let key = InternKey {
            kind,
            ty,
            op,
            payload,
            identity,
            operands: operands.into(),
        };
        if let Some(&id) = self.interned.get(&key) {
            return id;
        }
        let id = ValueId(self.nodes.len() as u32);
        self.nodes.push(Node {
            kind,
            ty,
            op,
            payload,
            operands: key.operands.clone(),
            phi_predecessors: Box::new([]),
        });
        self.interned.insert(key, id);
        id
    }

    pub(super) fn constant(&mut self, value: u32) -> ValueId {
        self.intern(
            ValueKind::Constant,
            ValueType::U32,
            value as u64,
            ScalarOp::None,
            &[],
            0,
        )
    }

    pub(super) fn constant64(&mut self, value: u64) -> ValueId {
        self.intern(
            ValueKind::Constant,
            ValueType::U64,
            value,
            ScalarOp::None,
            &[],
            0,
        )
    }

    pub(super) fn constant_bool(&mut self, value: bool) -> ValueId {
        self.intern(
            ValueKind::Constant,
            ValueType::Bool,
            value as u64,
            ScalarOp::None,
            &[],
            0,
        )
    }

    pub(super) fn memory_aperture(&mut self, operand: u32) -> ValueId {
        self.intern(
            ValueKind::MemoryAperture,
            ValueType::U32,
            operand as u64,
            ScalarOp::None,
            &[],
            0,
        )
    }

    /// Undefined nodes are interned per instruction: revisiting a block
    /// reaches the same instruction, so values stay stable, and a failure can
    /// name the opcode that gave up.
    pub(super) fn undefined(&mut self, ty: ValueType) -> ValueId {
        let Some(instruction) = self.builder_instruction else {
            return self.intern(ValueKind::Undefined, ty, 0, ScalarOp::None, &[], 0);
        };
        let id = self.intern(
            ValueKind::Undefined,
            ty,
            0,
            ScalarOp::None,
            &[],
            (1u64 << 32) | instruction.0 as u64,
        );
        self.undefined_origins.entry(id).or_insert(instruction);
        id
    }

    /// An entry EXEC word or predicate which depends on the invocations
    /// present at launch. Separate the words and other unknown values.
    pub(super) fn unknown_entry_exec(&mut self, register: u32, ty: ValueType) -> ValueId {
        self.intern(
            ValueKind::Undefined,
            ty,
            0,
            ScalarOp::None,
            &[],
            u64::from(register),
        )
    }

    pub(super) fn user_data(&mut self, register: u32) -> ValueId {
        self.intern(
            ValueKind::UserData,
            ValueType::U32,
            register as u64,
            ScalarOp::None,
            &[],
            0,
        )
    }

    pub(super) fn shader_base(&mut self) -> ValueId {
        self.intern(
            ValueKind::ShaderBase,
            ValueType::U64,
            0,
            ScalarOp::None,
            &[],
            0,
        )
    }

    pub(super) fn resource_table_word(&mut self, slot: u32) -> ValueId {
        self.intern(
            ValueKind::ResourceTableWord,
            ValueType::U32,
            slot as u64,
            ScalarOp::None,
            &[],
            0,
        )
    }

    pub(super) fn handle(&mut self, kind: ValueKind, dwords: &[ValueId]) -> ValueId {
        self.intern(kind, ValueType::U32, 0, ScalarOp::None, dwords, 0)
    }

    pub(super) fn memory_read(
        &mut self,
        kind: ValueKind,
        handle: ValueId,
        offset: ValueId,
        memory_index: usize,
    ) -> ValueId {
        self.intern(
            kind,
            ValueType::U32,
            memory_index as u64,
            ScalarOp::None,
            &[handle, offset],
            0,
        )
    }

    pub(super) fn first_lane(&mut self, value: ValueId, active_mask: ValueId, pc: u32) -> ValueId {
        self.first_lane_masks.insert(active_mask);
        self.intern(
            ValueKind::FirstLane,
            ValueType::U32,
            pc as u64,
            ScalarOp::None,
            &[value, active_mask],
            0,
        )
    }

    /// A new (not interned) phi of `block`; operands are set later.
    pub(super) fn phi(&mut self, block: usize, ty: ValueType) -> ValueId {
        let id = ValueId(self.nodes.len() as u32);
        self.nodes.push(Node {
            kind: ValueKind::Phi,
            ty,
            op: ScalarOp::None,
            payload: block as u64,
            operands: Box::new([]),
            phi_predecessors: Box::new([]),
        });
        id
    }

    pub(super) fn set_phi_operands(
        &mut self,
        phi: ValueId,
        predecessors: Vec<i32>,
        operands: Vec<ValueId>,
    ) {
        let node = &mut self.nodes[phi.index()];
        node.phi_predecessors = predecessors.into();
        node.operands = operands.into();
    }

    pub(super) fn select(
        &mut self,
        condition: ValueId,
        when_true: ValueId,
        when_false: ValueId,
    ) -> ValueId {
        let c = &self.nodes[condition.index()];
        if c.is_constant() {
            return if c.constant_bool() {
                when_true
            } else {
                when_false
            };
        }
        if when_true == when_false {
            return when_true;
        }
        let ty = self.nodes[when_true.index()].ty;
        self.intern(
            ValueKind::Select,
            ty,
            0,
            ScalarOp::None,
            &[condition, when_true, when_false],
            0,
        )
    }

    /// Keeps the finite result range of S_FF1 even when the input cannot be
    /// resolved on the host; each instruction stays separate because its
    /// input guard can differ.
    pub(super) fn find_lowest_set_bit(&mut self, value: ValueId, pc: u32) -> ValueId {
        if self.is_constant(value) {
            return self.operation(ScalarOp::FindLowestBit32, ValueType::U32, &[value]);
        }
        let result = self.intern(
            ValueKind::Operation,
            ValueType::U32,
            0,
            ScalarOp::FindLowestBit32,
            &[value],
            (1u64 << 32) | pc as u64,
        );
        self.bit_scan_instructions.insert(result, pc);
        result
    }

    pub(super) fn operation(
        &mut self,
        op: ScalarOp,
        ty: ValueType,
        operands: &[ValueId],
    ) -> ValueId {
        // ALU identities that hold even when the other operand has no
        // provenance (masking an unused register before use).
        if let Some(folded) = self.fold_with_undefined(op, operands) {
            return folded;
        }
        if operands.iter().any(|&o| self.is_undefined(o)) {
            // Keep the operation shape: later identities can still eliminate
            // the bits that do not depend on the undefined input.
            return self.intern(ValueKind::Operation, ty, 0, op, operands, 0);
        }
        // An extracted half of a constructed pair is that half; the low half
        // of a carrying add is the plain add.
        if op == ScalarOp::Extract64 && self.is_constant(operands[1]) {
            let pair = &self.nodes[operands[0].index()];
            if pair.kind == ValueKind::Operation {
                if pair.op == ScalarOp::Construct64 {
                    let half = (self.nodes[operands[1].index()].payload as u32).min(1) as usize;
                    return pair.operands[half];
                }
                if pair.op == ScalarOp::AddCarry32
                    && self.nodes[operands[1].index()].payload as u32 == 0
                {
                    let (a, b) = (pair.operands[0], pair.operands[1]);
                    return self.operation(ScalarOp::IAdd32, ValueType::U32, &[a, b]);
                }
            }
        }
        if let Some(folded) = self.try_fold(op, ty, operands) {
            return folded;
        }
        self.intern(ValueKind::Operation, ty, 0, op, operands, 0)
    }

    fn fold_with_undefined(&mut self, op: ScalarOp, operands: &[ValueId]) -> Option<ValueId> {
        if operands.len() != 2 {
            return None;
        }
        let is = |g: &Self, i: usize, ty: ValueType, value: u64| {
            let n = &g.nodes[operands[i].index()];
            n.is_constant() && n.ty == ty && n.payload == value
        };
        let either =
            |g: &Self, ty: ValueType, value: u64| is(g, 0, ty, value) || is(g, 1, ty, value);
        match op {
            ScalarOp::And32 if either(self, ValueType::U32, 0) => Some(self.constant(0)),
            ScalarOp::And64 if either(self, ValueType::U64, 0) => Some(self.constant64(0)),
            ScalarOp::Or32 if either(self, ValueType::U32, u32::MAX as u64) => {
                Some(self.constant(u32::MAX))
            }
            ScalarOp::LogicalAnd if either(self, ValueType::Bool, 0) => {
                Some(self.constant_bool(false))
            }
            ScalarOp::LogicalOr if either(self, ValueType::Bool, 1) => {
                Some(self.constant_bool(true))
            }
            _ => None,
        }
    }

    fn try_fold(&mut self, op: ScalarOp, ty: ValueType, operands: &[ValueId]) -> Option<ValueId> {
        let mut values = [0u64; 4];
        for (i, &o) in operands.iter().enumerate() {
            let n = &self.nodes[o.index()];
            if !n.is_constant() {
                return None;
            }
            if i < 4 {
                values[i] = n.payload;
            }
        }
        let result = evaluate_operation(op, &values[..operands.len().min(4)])?;
        Some(match ty {
            ValueType::Bool => self.constant_bool(result != 0),
            ValueType::U64 => self.constant64(result),
            ValueType::U32 => self.constant(result as u32),
        })
    }

    /// Rebuild `value` with every replaced node swapped for its replacement.
    /// Phis are recreated first so a cycle through them terminates.
    pub(super) fn substitute(
        &mut self,
        value: ValueId,
        replacements: &HashMap<ValueId, ValueId>,
        memo: &mut HashMap<ValueId, ValueId>,
    ) -> ValueId {
        if let Some(&r) = replacements.get(&value) {
            return r;
        }
        if let Some(&r) = memo.get(&value) {
            return r;
        }
        let node = self.nodes[value.index()].clone();
        if node.operands.is_empty() {
            memo.insert(value, value);
            return value;
        }
        if node.kind == ValueKind::Phi {
            let phi = self.phi(node.phi_block(), node.ty);
            memo.insert(value, phi);
            let mut operands = Vec::with_capacity(node.operands.len());
            for &o in node.operands.iter() {
                operands.push(if o == value {
                    phi
                } else {
                    self.substitute(o, replacements, memo)
                });
            }
            self.set_phi_operands(phi, node.phi_predecessors.to_vec(), operands);
            return phi;
        }
        let mut operands = Vec::with_capacity(node.operands.len());
        let mut changed = false;
        for &o in node.operands.iter() {
            let r = self.substitute(o, replacements, memo);
            changed |= r != o;
            operands.push(r);
        }
        if !changed {
            memo.insert(value, value);
            return value;
        }
        let rebuilt = match node.kind {
            ValueKind::Operation => match self.bit_scan_instructions.get(&value) {
                Some(&pc) => self.find_lowest_set_bit(operands[0], pc),
                None => self.operation(node.op, node.ty, &operands),
            },
            ValueKind::Select => self.select(operands[0], operands[1], operands[2]),
            ValueKind::FirstLane => self.first_lane(operands[0], operands[1], node.payload as u32),
            ValueKind::ScalarAddressWord | ValueKind::ScalarBufferWord => {
                self.memory_read(node.kind, operands[0], operands[1], node.memory_index())
            }
            kind => self.handle(kind, &operands),
        };
        memo.insert(value, rebuilt);
        rebuilt
    }

    /// Every value reachable from `roots`, each with the values that use it.
    pub(super) fn collect_uses(&self, roots: &[ValueId]) -> HashMap<ValueId, Vec<ValueId>> {
        let mut uses: HashMap<ValueId, Vec<ValueId>> = HashMap::new();
        let mut pending: Vec<ValueId> = roots.to_vec();
        let mut visited = HashSet::new();
        while let Some(value) = pending.pop() {
            if !visited.insert(value) {
                continue;
            }
            for &o in self.nodes[value.index()].operands.iter() {
                uses.entry(o).or_default().push(value);
                pending.push(o);
            }
        }
        uses
    }

    // ---- equivalence ----

    /// Structural equality: same kind, type, operation, payload and operands;
    /// phis also draw each operand from the same predecessor; memory reads
    /// compare their access records. An undefined value is never equivalent,
    /// not even to itself. Loop phis that only merge an entry value with
    /// themselves compare as that value.
    pub fn equivalent(&self, left: ValueId, right: ValueId) -> bool {
        let mut ctx = EquivalenceContext::default();
        let mut visited = HashSet::new();
        self.equivalent_in(left, right, &mut ctx, &mut visited)
    }

    fn equivalent_in(
        &self,
        left: ValueId,
        right: ValueId,
        ctx: &mut EquivalenceContext,
        visited: &mut HashSet<(ValueId, ValueId)>,
    ) -> bool {
        #[cfg(test)]
        super::tests::reference::count(super::tests::reference::Counter::Equivalent);
        if self.is_undefined(left) || self.is_undefined(right) {
            return false;
        }
        if left == right {
            return true;
        }
        let left = self.resolve_for_equivalence(left, ctx);
        let right = self.resolve_for_equivalence(right, ctx);
        if self.is_undefined(left) || self.is_undefined(right) {
            return false;
        }
        if left == right {
            return true;
        }
        let (l, r) = (&self.nodes[left.index()], &self.nodes[right.index()]);
        if l.kind != r.kind || l.ty != r.ty || l.op != r.op || l.operands.len() != r.operands.len()
        {
            return false;
        }
        match l.kind {
            ValueKind::Constant
            | ValueKind::UserData
            | ValueKind::ResourceTableWord
            | ValueKind::MemoryAperture => return l.payload == r.payload,
            ValueKind::ShaderBase => return true,
            _ => {}
        }
        if !visited.insert((left, right)) {
            return true;
        }
        if l.kind == ValueKind::FirstLane && l.payload != r.payload {
            return false;
        }
        match l.kind {
            ValueKind::ScalarAddressWord | ValueKind::ScalarBufferWord => {
                let (li, ri) = (l.memory_index(), r.memory_index());
                if li >= self.memory.len()
                    || ri >= self.memory.len()
                    || !self.memory.get(li).same_access(self.memory.get(ri))
                {
                    return false;
                }
            }
            ValueKind::Phi
                if (l.payload != r.payload || l.phi_predecessors != r.phi_predecessors) =>
            {
                return false;
            }
            _ => {}
        }
        for i in 0..l.operands.len() {
            let (a, b) = (
                self.nodes[left.index()].operands[i],
                self.nodes[right.index()].operands[i],
            );
            if !self.equivalent_in(a, b, ctx, visited) {
                return false;
            }
        }
        true
    }

    /// A phi's invariant value, or the phi itself when it merges different
    /// values or is already being resolved further up the stack.
    fn resolve_for_equivalence(&self, value: ValueId, ctx: &mut EquivalenceContext) -> ValueId {
        if self.kind(value) != ValueKind::Phi {
            return value;
        }
        if let Some(cached) = self.invariant_phis.lock().unwrap().get(&value) {
            return cached.unwrap_or(value);
        }
        if !ctx.resolving.insert(value) {
            return value;
        }
        let resolved = self.compute_invariant_phi(value, ctx);
        ctx.resolving.remove(&value);
        self.invariant_phis.lock().unwrap().insert(value, resolved);
        resolved.unwrap_or(value)
    }

    /// A phi whose non-phi operands are all equivalent resolves to that
    /// value; a phi that merges different values resolves to `None`. A
    /// non-phi resolves to itself.
    pub fn resolve_invariant_phi(&self, value: ValueId) -> Option<ValueId> {
        if self.kind(value) != ValueKind::Phi {
            return Some(value);
        }
        if let Some(cached) = self.invariant_phis.lock().unwrap().get(&value) {
            return *cached;
        }
        let mut ctx = EquivalenceContext::default();
        let resolved = self.compute_invariant_phi(value, &mut ctx);
        self.invariant_phis.lock().unwrap().insert(value, resolved);
        resolved
    }

    fn compute_invariant_phi(
        &self,
        value: ValueId,
        ctx: &mut EquivalenceContext,
    ) -> Option<ValueId> {
        let mut invariant: Option<ValueId> = None;
        let mut pending = vec![value];
        let mut visited = HashSet::new();
        while let Some(current) = pending.pop() {
            if self.kind(current) == ValueKind::Phi {
                if !visited.insert(current) {
                    continue;
                }
                pending.extend(self.nodes[current.index()].operands.iter().copied());
                continue;
            }
            match invariant {
                None => invariant = Some(current),
                Some(i) => {
                    let mut pairs = HashSet::new();
                    if !self.equivalent_in(i, current, ctx, &mut pairs) {
                        return None;
                    }
                }
            }
        }
        invariant
    }

    /// Whether `value` can evaluate differently under the active mask of a
    /// first-lane read: some value it rests on is a select on the active
    /// mask of a first-lane read. The walk stops at a first-lane read (it
    /// sets its own mask), takes a phi to its invariant value and a
    /// flattened-table word to `table_value` of its slot. Answers are kept
    /// in `memo`; a value met again while it is walked counts as dependent.
    pub(super) fn depends_on_active_mask(
        &self,
        value: ValueId,
        table_value: impl Fn(usize) -> Option<ValueId>,
        memo: &mut HashMap<ValueId, bool>,
    ) -> bool {
        // The values the evaluation of `value` walks; `None` when `value`
        // is itself a select on an active mask.
        let next = |v: ValueId| -> Option<Vec<ValueId>> {
            let node = &self.nodes[v.index()];
            Some(match node.kind {
                ValueKind::FirstLane => Vec::new(),
                ValueKind::Select if self.first_lane_masks.contains(&node.operands[0]) => {
                    return None;
                }
                ValueKind::Phi => self.resolve_invariant_phi(v).into_iter().collect(),
                ValueKind::ResourceTableWord => {
                    table_value(node.payload as usize).into_iter().collect()
                }
                _ => node.operands.to_vec(),
            })
        };
        let mut pending = vec![(value, false)];
        let mut walking = HashSet::new();
        while let Some((current, expanded)) = pending.pop() {
            if expanded {
                walking.remove(&current);
                let dependent =
                    next(current).is_none_or(|n| n.iter().any(|o| memo.get(o) != Some(&false)));
                memo.insert(current, dependent);
                continue;
            }
            if memo.contains_key(&current) || !walking.insert(current) {
                continue;
            }
            match next(current) {
                None => {
                    walking.remove(&current);
                    memo.insert(current, true);
                }
                Some(operands) => {
                    pending.push((current, true));
                    pending.extend(
                        operands
                            .into_iter()
                            .filter(|o| !memo.contains_key(o))
                            .map(|o| (o, false)),
                    );
                }
            }
        }
        memo[&value]
    }

    // ---- bit scans ----

    /// The S_FF1 behind `selector` only runs on a non-zero input: it is the
    /// fall-through of a `s_cmp_lg x, 0; s_cbranch_scc0` (or `eq/scc1`) guard
    /// on the scanned register, on every incoming edge.
    pub(super) fn has_non_zero_bit_scan_input(&self, selector: ValueId) -> bool {
        let Some(&pc) = self.bit_scan_instructions.get(&selector) else {
            return false;
        };
        let Some(&block) = self.cfg.block_by_start_pc.get(&pc) else {
            return false;
        };
        if block == 0 {
            return false;
        }
        let Some(scan) = self.program.instructions.iter().find(|i| i.pc == pc) else {
            return false;
        };
        if scan.sources.len() != 1 || scan.sources[0].kind != OperandKind::ScalarRegister {
            return false;
        }
        let predecessors = &self.cfg.predecessors[block];
        if predecessors.is_empty() {
            return false;
        }
        for &predecessor in predecessors {
            if predecessor + 1 != block || self.cfg.successors[predecessor].len() != 2 {
                return false;
            }
            let range = self.cfg.blocks[predecessor];
            let tail: Vec<&Instruction> = self
                .program
                .instructions
                .iter()
                .filter(|i| i.pc >= range.start_pc && i.pc < range.end_pc)
                .collect();
            if tail.len() < 2 {
                return false;
            }
            let (compare, branch) = (tail[tail.len() - 2], tail[tail.len() - 1]);
            let skips_zero = (matches!(compare.opcode, Opcode::SCmpLgU32 | Opcode::SCmpLgI32)
                && branch.opcode == Opcode::SCbranchScc0)
                || (matches!(compare.opcode, Opcode::SCmpEqU32 | Opcode::SCmpEqI32)
                    && branch.opcode == Opcode::SCbranchScc1);
            if !skips_zero || compare.sources.len() != 2 || branch.next_pc() != pc {
                return false;
            }
            let source = scan.sources[0];
            if !(compare.sources[0] == source && is_zero_operand(compare.sources[1]))
                && !(compare.sources[1] == source && is_zero_operand(compare.sources[0]))
            {
                return false;
            }
        }
        true
    }

    // ---- diagnostics ----

    /// A short structural description of a value, `depth` levels deep. One
    /// longer than [`DESCRIPTION_LIMIT`] bytes is cut there and ends in
    /// [`DESCRIPTION_TRUNCATED`].
    pub fn describe(&self, value: ValueId, depth: usize) -> String {
        let mut out = String::new();
        self.describe_into(&mut out, value, depth);
        if out.len() > DESCRIPTION_LIMIT {
            let mut end = DESCRIPTION_LIMIT;
            while !out.is_char_boundary(end) {
                end -= 1;
            }
            out.truncate(end);
            out.push_str(DESCRIPTION_TRUNCATED);
        }
        out
    }

    /// Stops once `out` passes [`DESCRIPTION_LIMIT`]: every call before that
    /// writes at least one byte, so the walk stays within the limit too.
    fn describe_into(&self, out: &mut String, value: ValueId, depth: usize) {
        #[cfg(test)]
        test_support::count_step();
        let n = self.node(value);
        match n.kind {
            ValueKind::Constant => match n.ty {
                ValueType::U64 => {
                    let _ = write!(out, "0x{:X}ul", n.payload);
                }
                ValueType::Bool => out.push_str(if n.payload != 0 { "true" } else { "false" }),
                ValueType::U32 => {
                    let _ = write!(out, "0x{:X}", n.payload as u32);
                }
            },
            ValueKind::UserData => {
                let _ = write!(out, "UserData(s{})", n.payload);
            }
            ValueKind::MemoryAperture => {
                let _ = write!(out, "Aperture({})", n.payload);
            }
            ValueKind::ResourceTableWord => {
                let _ = write!(out, "Table[{}]", n.payload);
            }
            ValueKind::Undefined => match self.undefined_origin(value) {
                Some((pc, op)) => {
                    let _ = write!(out, "Undefined{value}({}@0x{pc:X})", op.name());
                }
                None => {
                    let _ = write!(out, "Undefined{value}");
                }
            },
            kind => {
                if n.kind == ValueKind::Operation {
                    let _ = write!(out, "{:?}{value}", n.op);
                } else {
                    let _ = write!(out, "{kind:?}{value}");
                }
                if kind == ValueKind::ScalarAddressWord || kind == ValueKind::ScalarBufferWord {
                    let _ = write!(out, "[m{}]", n.payload);
                }
                if depth > 0 && !n.operands.is_empty() {
                    out.push('(');
                    for (i, &o) in n.operands.iter().enumerate() {
                        if out.len() > DESCRIPTION_LIMIT {
                            return;
                        }
                        if i != 0 {
                            out.push(',');
                        }
                        self.describe_into(out, o, depth - 1);
                    }
                    out.push(')');
                }
            }
        }
    }

    /// The instructions behind the undefined leaves `value` rests on.
    pub(super) fn describe_undefined_leaves(&self, value: ValueId) -> String {
        let mut origins: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        let mut pending = vec![value];
        while let Some(current) = pending.pop() {
            if origins.len() >= 8 {
                break;
            }
            if !seen.insert(current) {
                continue;
            }
            if self.is_undefined(current)
                && let Some((pc, op)) = self.undefined_origin(current)
            {
                let d = format!("{}@0x{pc:X}", op.name());
                if !origins.contains(&d) {
                    origins.push(d);
                }
                continue;
            }
            pending.extend(self.operands(current).iter().copied());
        }
        if origins.is_empty() {
            String::new()
        } else {
            format!(" (undefined from: {})", origins.join(", "))
        }
    }

    /// Some undefined leaf of `value` came from an opcode whose name starts
    /// with `prefix`: the walk [`RestsOn`] replaced, kept to check
    /// it against.
    #[cfg(test)]
    pub(super) fn has_undefined_origin(&self, value: ValueId, prefix: &str) -> bool {
        let mut seen = HashSet::new();
        let mut pending = vec![value];
        while let Some(current) = pending.pop() {
            if !seen.insert(current) {
                continue;
            }
            super::tests::reference::count(super::tests::reference::Counter::WalkedNode);
            if self.is_undefined(current)
                && let Some((_, op)) = self.undefined_origin(current)
                && op.name().starts_with(prefix)
            {
                return true;
            }
            pending.extend(self.operands(current).iter().copied());
        }
        false
    }
}

/// The opcode-name prefixes [`RestsOn::undefined_origin`] answers for.
const UNDEFINED_ORIGIN_PREFIXES: [&str; 5] = [
    "BufferLoadFormat",
    "SAndB32",
    "VAdd3U32",
    "VCvtU32F32",
    "VRcpIflagF32",
];

/// The [`RestsOn`] bit of a scalar buffer read.
const SCALAR_BUFFER_WORD: u8 = 1 << UNDEFINED_ORIGIN_PREFIXES.len();

/// What each value rests on (itself or a value below it), for the whole
/// graph in one pass: an undefined leaf from an opcode whose name starts
/// with one of [`UNDEFINED_ORIGIN_PREFIXES`] (a bit each), and a scalar
/// buffer read.
pub(super) struct RestsOn {
    bits: Vec<u8>,
}

impl RestsOn {
    /// The bits of `value` itself.
    fn own_bits(graph: &ScalarValueGraph, value: ValueId) -> u8 {
        let mut bits = 0;
        if graph.kind(value) == ValueKind::ScalarBufferWord {
            bits |= SCALAR_BUFFER_WORD;
        }
        if graph.is_undefined(value)
            && let Some((_, op)) = graph.undefined_origin(value)
        {
            let name = op.name();
            for (bit, prefix) in UNDEFINED_ORIGIN_PREFIXES.iter().enumerate() {
                if name.starts_with(prefix) {
                    bits |= 1 << bit;
                }
            }
        }
        bits
    }

    pub(super) fn new(graph: &ScalarValueGraph) -> Self {
        let nodes = &graph.nodes;
        // The users of each value, packed: `users[start[v]..start[v + 1]]`.
        let mut start = vec![0usize; nodes.len() + 1];
        for node in nodes {
            for o in node.operands.iter() {
                start[o.index() + 1] += 1;
            }
        }
        for i in 0..nodes.len() {
            start[i + 1] += start[i];
        }
        let mut cursor = start.clone();
        let mut users = vec![ValueId(0); start[nodes.len()]];
        for (i, node) in nodes.iter().enumerate() {
            for o in node.operands.iter() {
                users[cursor[o.index()]] = ValueId(i as u32);
                cursor[o.index()] += 1;
            }
        }
        let bits: Vec<u8> = graph.values().map(|v| Self::own_bits(graph, v)).collect();
        let mut pending: Vec<ValueId> = graph.values().filter(|v| bits[v.index()] != 0).collect();
        let mut bits = bits;
        // A value is queued again only when it gains a bit.
        while let Some(value) = pending.pop() {
            let b = bits[value.index()];
            for &user in &users[start[value.index()]..start[value.index() + 1]] {
                if bits[user.index()] | b != bits[user.index()] {
                    bits[user.index()] |= b;
                    pending.push(user);
                }
            }
        }
        RestsOn { bits }
    }

    /// Some undefined leaf of `value` came from an opcode whose name starts
    /// with `prefix`, one of [`UNDEFINED_ORIGIN_PREFIXES`].
    pub(super) fn undefined_origin(
        &self,
        graph: &ScalarValueGraph,
        value: ValueId,
        prefix: &str,
    ) -> bool {
        let bit = UNDEFINED_ORIGIN_PREFIXES
            .iter()
            .position(|&p| p == prefix)
            .map(|b| 1u8 << b)
            .expect("an undefined-origin prefix of the list");
        self.has(graph, value, bit)
    }

    /// `value` is or rests on a scalar buffer read.
    pub(super) fn scalar_buffer_word(&self, graph: &ScalarValueGraph, value: ValueId) -> bool {
        self.has(graph, value, SCALAR_BUFFER_WORD)
    }

    /// Values made after [`Self::new`] are walked down to the ones it
    /// covered.
    fn has(&self, graph: &ScalarValueGraph, value: ValueId, bit: u8) -> bool {
        let mut seen = HashSet::new();
        let mut pending = vec![value];
        while let Some(current) = pending.pop() {
            if let Some(&b) = self.bits.get(current.index()) {
                if b & bit != 0 {
                    return true;
                }
                continue;
            }
            if !seen.insert(current) {
                continue;
            }
            #[cfg(test)]
            super::tests::reference::count(super::tests::reference::Counter::WalkedNode);
            if Self::own_bits(graph, current) & bit != 0 {
                return true;
            }
            pending.extend(graph.operands(current).iter().copied());
        }
        false
    }
}

/// What makes values of one class: two values
/// [`ScalarValueGraph::equivalent`] accepts always have equal keys.
#[derive(PartialEq, Eq, Hash)]
struct ClassKey {
    kind: ValueKind,
    ty: ValueType,
    op: ScalarOp,
    /// The fields `equivalent` compares besides the operands; a value only
    /// ever equivalent to itself has its own id here.
    fields: Box<[u64]>,
    /// The classes of the operands.
    operands: Box<[u32]>,
}

/// How a value is classed: as another value (a phi as its invariant
/// value), or by its own fields and these operands.
enum ClassShape<'g> {
    As(ValueId),
    Node(ClassKey, &'g [ValueId]),
}

/// Bottom-up structural classes of values (hash-consing): two values
/// [`ScalarValueGraph::equivalent`] accepts are always in one class, so a
/// search for an equivalent value need only compare those of its class.
///
/// A phi merging different values is classed by its operands too, unless
/// it reaches such a phi on a cycle ("tainted"). Then it is classed only by
/// its block and predecessors, which keeps loops classed. Equivalent values
/// are tainted alike: one that isn't has no path around a cycle through a
/// merging phi, and can't reach the values of such a cycle. Any other cycle
/// leaves a value unclassed, and unclassed values are always compared.
#[derive(Default)]
pub(super) struct EquivalenceClasses {
    /// `None`: the value rests on a cycle that does not pass through a
    /// phi merging different values; it may be equivalent to any value.
    class_of: HashMap<ValueId, Option<u32>>,
    ids: HashMap<ClassKey, u32>,
    /// Found once for each value, by [`Self::find_tainted`]. A phi can be
    /// created before its operands, but they are set before any value is
    /// classed, and never change after that. So the values a value reaches,
    /// and this answer, don't depend on when it's asked.
    tainted: HashMap<ValueId, bool>,
}

impl EquivalenceClasses {
    /// Finds whether `root` and everything it reaches are tainted, with
    /// Tarjan's strongly connected components. Each value is visited once
    /// over the life of these classes.
    fn find_tainted(&mut self, graph: &ScalarValueGraph, root: ValueId) {
        if self.tainted.contains_key(&root) {
            return;
        }
        let merging = |v: ValueId| {
            graph.kind(v) == ValueKind::Phi && graph.resolve_invariant_phi(v).is_none()
        };
        let targets = |v: ValueId| -> Vec<ValueId> {
            match graph.resolve_invariant_phi(v) {
                Some(invariant) if graph.kind(v) == ValueKind::Phi => vec![invariant],
                _ => graph.node(v).operands.to_vec(),
            }
        };
        // Depth-first order and lowest reachable order of open values.
        let mut order: HashMap<ValueId, (u32, u32)> = HashMap::new();
        let mut open: Vec<ValueId> = Vec::new();
        let mut frames: Vec<(ValueId, Vec<ValueId>, usize)> = vec![(root, targets(root), 0)];
        order.insert(root, (0, 0));
        open.push(root);
        while let Some(frame) = frames.last_mut() {
            let (value, next) = (frame.0, frame.1.get(frame.2).copied());
            frame.2 += 1;
            if let Some(target) = next {
                if self.tainted.contains_key(&target) {
                    continue;
                }
                match order.get(&target) {
                    Some(&(index, _)) => {
                        // Still open: on the stack, so in this component.
                        let low = &mut order.get_mut(&value).unwrap().1;
                        *low = (*low).min(index);
                    }
                    None => {
                        let index = order.len() as u32;
                        order.insert(target, (index, index));
                        open.push(target);
                        frames.push((target, targets(target), 0));
                    }
                }
                continue;
            }
            frames.pop();
            let (index, low) = order[&value];
            if let Some(parent) = frames.last() {
                let parent_low = &mut order.get_mut(&parent.0).unwrap().1;
                *parent_low = (*parent_low).min(low);
            }
            if low != index {
                continue;
            }
            let start = open.iter().rposition(|&v| v == value).unwrap();
            let members = open.split_off(start);
            let cycle = members.len() > 1 || targets(value).contains(&value);
            let tainted = (cycle && members.iter().any(|&m| merging(m)))
                || members.iter().any(|&m| {
                    targets(m)
                        .iter()
                        .any(|t| self.tainted.get(t).copied().unwrap_or(false))
                });
            for m in members {
                order.remove(&m);
                self.tainted.insert(m, tainted);
            }
        }
    }

    /// `equivalent` resolves a phi to its invariant value first and
    /// compares the rest field by field, operands last.
    fn shape<'g>(&self, graph: &'g ScalarValueGraph, value: ValueId) -> ClassShape<'g> {
        let node = graph.node(value);
        let key = |fields: &[u64]| ClassKey {
            kind: node.kind,
            ty: node.ty,
            op: node.op,
            fields: fields.into(),
            operands: Box::new([]),
        };
        let unique = || {
            ClassShape::Node(
                ClassKey {
                    kind: ValueKind::Undefined,
                    ty: ValueType::U32,
                    op: ScalarOp::None,
                    fields: Box::new([value.0 as u64]),
                    operands: Box::new([]),
                },
                &[],
            )
        };
        match node.kind {
            ValueKind::Undefined => unique(),
            ValueKind::Phi => match graph.resolve_invariant_phi(value) {
                Some(invariant) => ClassShape::As(invariant),
                None => {
                    let mut fields = vec![node.payload, node.operands.len() as u64];
                    fields.extend(node.phi_predecessors.iter().map(|&p| p as u32 as u64));
                    if self.tainted.get(&value).copied().unwrap_or(true) {
                        ClassShape::Node(key(&fields), &[])
                    } else {
                        ClassShape::Node(key(&fields), &node.operands)
                    }
                }
            },
            ValueKind::Constant
            | ValueKind::UserData
            | ValueKind::ResourceTableWord
            | ValueKind::MemoryAperture => ClassShape::Node(key(&[node.payload]), &[]),
            ValueKind::ShaderBase => ClassShape::Node(key(&[]), &[]),
            ValueKind::FirstLane => ClassShape::Node(key(&[node.payload]), &node.operands),
            ValueKind::ScalarAddressWord | ValueKind::ScalarBufferWord => {
                if node.memory_index() >= graph.memory.len() {
                    return unique();
                }
                // Decoded fields `same_access` compares; never ones planning
                // changes.
                let m = graph.memory.get(node.memory_index());
                let fields = [
                    m.offset,
                    m.dmask,
                    m.data_dwords,
                    m.data_bits,
                    m.component_index,
                    m.component_count,
                    m.dynamic_offset as u32,
                ];
                ClassShape::Node(key(&fields.map(u64::from)), &node.operands)
            }
            _ => ClassShape::Node(key(&[]), &node.operands),
        }
    }

    /// `value`'s class; `None` when its structure is cyclic past its
    /// invariant phis.
    pub(super) fn class(&mut self, graph: &ScalarValueGraph, value: ValueId) -> Option<u32> {
        if let Some(&class) = self.class_of.get(&value) {
            return class;
        }
        self.find_tainted(graph, value);
        let mut pending = vec![(value, false)];
        let mut walking = HashSet::new();
        while let Some((current, expanded)) = pending.pop() {
            if !expanded {
                // Met again while it is walked: a cycle, left unclassed.
                if self.class_of.contains_key(&current) || !walking.insert(current) {
                    continue;
                }
                pending.push((current, true));
                let operands = match self.shape(graph, current) {
                    ClassShape::As(other) => vec![other],
                    ClassShape::Node(_, operands) => operands.to_vec(),
                };
                pending.extend(
                    operands
                        .into_iter()
                        .filter(|o| !self.class_of.contains_key(o))
                        .map(|o| (o, false)),
                );
                continue;
            }
            walking.remove(&current);
            let class = match self.shape(graph, current) {
                ClassShape::As(other) => self.class_of.get(&other).copied().flatten(),
                ClassShape::Node(mut key, operands) => operands
                    .iter()
                    .map(|o| self.class_of.get(o).copied().flatten())
                    .collect::<Option<Box<[u32]>>>()
                    .map(|classes| {
                        key.operands = classes;
                        let next = self.ids.len() as u32;
                        *self.ids.entry(key).or_insert(next)
                    }),
            };
            self.class_of.insert(current, class);
        }
        self.class_of[&value]
    }
}

/// Entries searched for an equivalent one (descriptor sources, table
/// reads, ranges), grouped by the classes of their values: a search
/// compares only the entries of its group, and the unclassed ones.
#[derive(Default)]
pub(super) struct EquivalenceIndex {
    classes: EquivalenceClasses,
    groups: HashMap<(u64, Box<[u32]>), Vec<u32>>,
    unclassed: Vec<u32>,
    /// Every entry, ascending.
    entries: Vec<u32>,
}

impl EquivalenceIndex {
    fn key(
        &mut self,
        graph: &ScalarValueGraph,
        tag: u64,
        values: &[ValueId],
    ) -> Option<(u64, Box<[u32]>)> {
        let classes = values
            .iter()
            .map(|&v| self.classes.class(graph, v))
            .collect::<Option<Box<[u32]>>>()?;
        Some((tag, classes))
    }

    /// The first entry, in insertion order, that `matches` accepts among
    /// those inserted with `tag` whose values can be equivalent to `values`
    /// one by one.
    pub(super) fn find(
        &mut self,
        graph: &ScalarValueGraph,
        tag: u64,
        values: &[ValueId],
        mut matches: impl FnMut(u32) -> bool,
    ) -> Option<u32> {
        // The linear search this replaced, in reference mode.
        #[cfg(test)]
        if super::tests::reference::old() {
            return self.entries.iter().copied().find(|&e| matches(e));
        }
        let Some(key) = self.key(graph, tag, values) else {
            return self.entries.iter().copied().find(|&e| matches(e));
        };
        let group = self.groups.get(&key).map_or(&[][..], Vec::as_slice);
        // Both lists ascend: merge them.
        let (mut i, mut j) = (0, 0);
        loop {
            let next = match (group.get(i), self.unclassed.get(j)) {
                (Some(&a), Some(&b)) if a < b => {
                    i += 1;
                    a
                }
                (_, Some(&b)) => {
                    j += 1;
                    b
                }
                (Some(&a), None) => {
                    i += 1;
                    a
                }
                (None, None) => return None,
            };
            if matches(next) {
                return Some(next);
            }
        }
    }

    /// Add `entry`, greater than every entry so far.
    pub(super) fn insert(
        &mut self,
        graph: &ScalarValueGraph,
        tag: u64,
        values: &[ValueId],
        entry: u32,
    ) {
        debug_assert!(self.entries.last().is_none_or(|&e| e < entry));
        self.entries.push(entry);
        #[cfg(test)]
        if super::tests::reference::old() {
            return;
        }
        match self.key(graph, tag, values) {
            Some(key) => self.groups.entry(key).or_default().push(entry),
            None => self.unclassed.push(entry),
        }
    }
}

fn is_zero_operand(operand: Operand) -> bool {
    operand == Operand::source(128, None)
        || (operand.kind == OperandKind::LiteralConstant && operand.value == 0)
}

/// The 32-bit value of an encoded inline constant.
pub(super) fn inline_constant(operand: Operand) -> Option<u32> {
    match operand.kind {
        OperandKind::LiteralConstant => Some(operand.value),
        OperandKind::EncodedConstant => inline_constants::decode(operand.value),
        _ => None,
    }
}

/// Random value graphs and a walk-step counter for the walk tests.
#[cfg(test)]
pub(super) mod test_support {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static STEPS: Cell<u64> = const { Cell::new(0) };
    }

    /// Count one step of a memoized walk.
    pub fn count_step() {
        STEPS.with(|s| s.set(s.get() + 1));
    }

    /// The steps this thread's walks counted since the last call.
    pub fn take_steps() -> u64 {
        STEPS.with(|s| s.replace(0))
    }

    /// xorshift64*.
    pub struct Rng(pub u64);

    impl Rng {
        pub fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
        }
    }

    pub fn empty_graph() -> ScalarValueGraph {
        let end = crate::testing::asm::S_ENDPGM.to_le_bytes();
        let program = crate::decode_blob(&end, 0x10_0000).unwrap();
        ScalarValueGraph::build(program, 0, 16, None, 32).unwrap()
    }

    /// The wave32 compute plan of `words` (an `s_endpgm` is appended), with
    /// 16 user-data SGPRs.
    pub fn extract(words: &[u32]) -> Result<super::super::ShaderResourcePlan, ResourcePlanError> {
        let bytes: Vec<u8> = words
            .iter()
            .chain(&[crate::testing::asm::S_ENDPGM])
            .flat_map(|w| w.to_le_bytes())
            .collect();
        let program = crate::decode_blob(&bytes, 0x10_0000).unwrap();
        super::super::ShaderResourcePlan::extract(
            program,
            super::super::ShaderStage::Compute,
            0,
            0,
            16,
            None,
            32,
        )
    }

    /// Two non-constant conditions, for selects and active masks.
    pub fn conditions(graph: &mut ScalarValueGraph) -> [ValueId; 2] {
        let (a, b, c) = (graph.user_data(0), graph.user_data(1), graph.user_data(2));
        [
            graph.operation(ScalarOp::IEqual32, ValueType::Bool, &[a, b]),
            graph.operation(ScalarOp::IEqual32, ValueType::Bool, &[a, c]),
        ]
    }

    /// `size` random nodes over what the range and bit walks follow, sharing
    /// operands; phis take operands from anywhere, so loops (and phis whose
    /// invariant value uses them) form. Returns every value made.
    pub fn random_graph(rng: &mut Rng, size: usize) -> (ScalarValueGraph, Vec<ValueId>) {
        let mut g = empty_graph();
        let [c0, c1] = conditions(&mut g);
        let mut values = vec![
            g.user_data(0),
            g.user_data(1),
            g.constant(0x10),
            g.constant(0xF0F0),
            g.memory_aperture(inline_constants::SHARED_BASE),
            g.memory_aperture(inline_constants::PRIVATE_LIMIT),
        ];
        let mut phis = Vec::new();
        let ops = [
            ScalarOp::UMin32,
            ScalarOp::UMax32,
            ScalarOp::And32,
            ScalarOp::Or32,
        ];
        for _ in 0..size {
            let a = values[rng.below(values.len())];
            let b = values[rng.below(values.len())];
            let value = match rng.below(10) {
                0..=3 => g.operation(ops[rng.below(4)], ValueType::U32, &[a, b]),
                4 => {
                    let n = g.constant(rng.below(33) as u32);
                    let op = [ScalarOp::ShiftLeft32, ScalarOp::ShiftRightLogical32][rng.below(2)];
                    g.operation(op, ValueType::U32, &[a, n])
                }
                5 => {
                    let offset = g.constant(rng.below(34) as u32);
                    let count = g.constant(rng.below(34) as u32);
                    g.operation(
                        ScalarOp::BitFieldInsert,
                        ValueType::U32,
                        &[a, b, offset, count],
                    )
                }
                6 => g.select([c0, c1][rng.below(2)], a, b),
                7 => {
                    let phi = g.phi(phis.len(), ValueType::U32);
                    phis.push(phi);
                    phi
                }
                8 => g.constant(rng.below(1 << 16) as u32),
                _ => g.operation(ScalarOp::IAdd32, ValueType::U32, &[a, b]),
            };
            values.push(value);
        }
        for &phi in &phis {
            // Half of them join one value: invariant phis.
            let count = 1 + rng.below(6);
            let one = values[rng.below(values.len())];
            let operands: Vec<ValueId> = if rng.below(2) == 0 {
                vec![one; count]
            } else {
                (0..count)
                    .map(|_| values[rng.below(values.len())])
                    .collect()
            };
            g.set_phi_operands(phi, vec![-1; operands.len()], operands);
        }
        (g, values)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    /// [`ScalarValueGraph::describe_into`] before its output was capped.
    fn describe_unbounded(
        graph: &ScalarValueGraph,
        out: &mut String,
        value: ValueId,
        depth: usize,
    ) {
        let n = graph.node(value);
        match n.kind {
            ValueKind::Constant => match n.ty {
                ValueType::U64 => {
                    let _ = write!(out, "0x{:X}ul", n.payload);
                }
                ValueType::Bool => out.push_str(if n.payload != 0 { "true" } else { "false" }),
                ValueType::U32 => {
                    let _ = write!(out, "0x{:X}", n.payload as u32);
                }
            },
            ValueKind::UserData => {
                let _ = write!(out, "UserData(s{})", n.payload);
            }
            ValueKind::MemoryAperture => {
                let _ = write!(out, "Aperture({})", n.payload);
            }
            ValueKind::ResourceTableWord => {
                let _ = write!(out, "Table[{}]", n.payload);
            }
            ValueKind::Undefined => match graph.undefined_origin(value) {
                Some((pc, op)) => {
                    let _ = write!(out, "Undefined{value}({}@0x{pc:X})", op.name());
                }
                None => {
                    let _ = write!(out, "Undefined{value}");
                }
            },
            kind => {
                if n.kind == ValueKind::Operation {
                    let _ = write!(out, "{:?}{value}", n.op);
                } else {
                    let _ = write!(out, "{kind:?}{value}");
                }
                if kind == ValueKind::ScalarAddressWord || kind == ValueKind::ScalarBufferWord {
                    let _ = write!(out, "[m{}]", n.payload);
                }
                if depth > 0 && !n.operands.is_empty() {
                    out.push('(');
                    for (i, &o) in n.operands.iter().enumerate() {
                        if i != 0 {
                            out.push(',');
                        }
                        describe_unbounded(graph, out, o, depth - 1);
                    }
                    out.push(')');
                }
            }
        }
    }

    /// The old description whole when it fits the limit, else its first
    /// [`DESCRIPTION_LIMIT`] bytes and the marker.
    fn expected_description(graph: &ScalarValueGraph, value: ValueId, depth: usize) -> String {
        let mut old = String::new();
        describe_unbounded(graph, &mut old, value, depth);
        if old.len() > DESCRIPTION_LIMIT {
            old.truncate(DESCRIPTION_LIMIT);
            old.push_str(DESCRIPTION_TRUNCATED);
        }
        old
    }

    #[test]
    fn descriptions_match_the_uncapped_ones_up_to_the_limit() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut whole, mut cut) = (0, 0);
        for size in [0, 1, 5, 20, 40, 80] {
            for _ in 0..20 {
                let (graph, values) = random_graph(&mut rng, size);
                for &value in &values {
                    for depth in [0, 1, 4, 6, 8] {
                        let got = graph.describe(value, depth);
                        assert_eq!(got, expected_description(&graph, value, depth));
                        if got.ends_with(DESCRIPTION_TRUNCATED) {
                            cut += 1;
                        } else {
                            whole += 1;
                        }
                    }
                }
            }
        }
        assert!(whole > 1000 && cut > 10, "{whole} whole, {cut} cut");
    }

    /// A join of constants described exactly `DESCRIPTION_LIMIT + extra`
    /// bytes long: whole at the limit, cut one byte past it.
    #[test]
    fn a_description_at_the_limit_is_whole() {
        let mut graph = empty_graph();
        let (short, long) = (graph.constant(0), graph.constant(0x10));
        for extra in 0..=2 {
            let phi = graph.phi(0, ValueType::U32);
            // `Phi<id>(` + k items of 3 or 4 bytes + (k - 1) commas + `)`: the
            // first `longer` items are the 4-byte ones.
            let base = graph.describe(phi, 0).len() + 1;
            let target = DESCRIPTION_LIMIT + extra;
            let k = (target - base) / 4;
            let longer = target - base - 4 * k;
            let operands: Vec<ValueId> = (0..k)
                .map(|i| if i < longer { long } else { short })
                .collect();
            graph.set_phi_operands(phi, vec![-1; k], operands);
            let mut old = String::new();
            describe_unbounded(&graph, &mut old, phi, 1);
            assert_eq!(old.len(), target);
            let got = graph.describe(phi, 1);
            assert_eq!(got, expected_description(&graph, phi, 1));
            assert_eq!(got == old, extra == 0);
        }
    }

    /// The `describef 80 4` program: four joins in a row, each entered by
    /// 80 forward branches, then a buffer load whose V# is not a run-time
    /// value. The old 6-deep description of it, built and dropped, took
    /// 1.4 GB.
    #[test]
    fn a_program_of_wide_joins_plans() {
        use crate::testing::asm::*;
        let (p, joins) = (80, 4);
        let mut words = vec![sopc(6, 4, 5)];
        for _ in 0..joins {
            words.push(sopc(6, 4, 5));
            let end = words.len() + p + 3;
            for _ in 0..p {
                words.push(branch(SOPP_CBRANCH_SCC1, (end - words.len() - 1) as i32));
            }
            words.extend([sop1(3, 8, 0), sop1(3, 0, 1), sop1(3, 1, 8)]);
        }
        words.extend(mubuf(
            OP_BUFFER_LOAD_DWORD,
            1,
            0,
            0,
            inline_u32(0),
            0,
            false,
            false,
            false,
        ));
        assert!(extract(&words).is_ok());
    }

    /// `describef p 4`: joins of `p` joins each, described six deep, were
    /// `p^depth` leaves (1.4 GB at p = 80).
    #[test]
    fn nested_join_descriptions_stay_small() {
        for p in [8, 80] {
            let mut graph = empty_graph();
            let mut level: Vec<ValueId> = (0..p).map(|r| graph.user_data(r % 16)).collect();
            for block in 0..6 {
                level = (0..p)
                    .map(|_| {
                        let phi = graph.phi(block, ValueType::U32);
                        graph.set_phi_operands(phi, vec![-1; p as usize], level.clone());
                        phi
                    })
                    .collect();
            }
            take_steps();
            for depth in [4, 6] {
                let text = graph.describe(level[0], depth);
                assert!(text.ends_with(DESCRIPTION_TRUNCATED));
                assert_eq!(text.len(), DESCRIPTION_LIMIT + DESCRIPTION_TRUNCATED.len());
                // One buffer, grown by doubling.
                assert!(
                    text.capacity() <= 4 * DESCRIPTION_LIMIT,
                    "{}",
                    text.capacity()
                );
                let steps = take_steps();
                assert!(steps <= DESCRIPTION_LIMIT as u64 + 1, "{steps} calls");
            }
        }
    }
}
