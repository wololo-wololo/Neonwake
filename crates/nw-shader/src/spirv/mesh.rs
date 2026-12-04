// SPDX-License-Identifier: GPL-2.0-only

//! The mesh stage of the emitter: geometry (NGG) functions lowered to
//! `VK_EXT_mesh_shader` modules under `Native` or `Paired` (#88;
//! [`crate::mesh`]). Under `Paired` each invocation carries guest threads
//! `t` and `t + 32` of its wave in slots 0 and 1: every per-thread step
//! below runs once per slot, with the slot's own thread, presence and
//! private export state, while the uniform steps (the allocation, the
//! barriers, `OpSetMeshOutputsEXT`) run once per invocation.
//!
//! The guest program becomes a function `guest`, which every exit returns
//! from. `main` calls it between the module's own prologue and epilogue:
//!
//! 1. `OpSetMeshOutputsEXT(n, n)` once, in uniform control flow, with `n =
//!    min(T, T_max)` for the subgroup's T launched threads, so exports
//!    write their outputs in place (contract §9.5). Thread 0 zeroes the
//!    allocation words, and an entry workgroup barrier publishes them
//!    (§9.3): workgroup memory is not zero-initialised, which would need
//!    `shaderZeroInitializeWorkgroupMemory`.
//! 2. `guest()`. GS_ALLOC_REQ stores its counts and counts requests in
//!    workgroup memory; `exp pos0`/`exp paramN` write vertex slot `t`;
//!    `exp prim` keeps its value in a private variable (§9.4, §9.7-9.8).
//! 3. Each thread publishes whether its vertex has a usable position (pos0
//!    exported, no NaN component), then the final workgroup barrier.
//! 4. After the barrier, the allocation is read and checked, and thread `t`
//!    writes primitive slot `t`: its indices (rotated when the last vertex
//!    provokes) and `CullPrimitiveEXT` (§9.7, §9.10).
//! 5. The invocation's status is flushed to the control word.

use super::*;
use crate::mesh::{LaunchLayout, MeshPrimitive, MeshShape};

/// Words of the allocation state in workgroup memory.
const VERTICES: u32 = 0;
const PRIMITIVES: u32 = 1;
const REQUESTS: u32 = 2;
/// Not zero once a wave sent GS_ALLOC_REQ after one of its own exports.
const ORDER: u32 = 3;
pub(super) const ALLOCATION_WORDS: u32 = 4;

/// The variables a mesh module adds, declared before any function.
pub(super) struct MeshState {
    pub shape: MeshShape,
    pub layout: LaunchLayout,
    /// `T_max`.
    pub max_threads: u32,
    /// The launch buffer.
    pub launch: u32,
    /// Workgroup `u32[4]`: allocated vertices, primitives, requests seen,
    /// and an export-before-request flag. Zeroed by thread 0 at entry.
    pub allocation: u32,
    /// Workgroup `u32[T_max]`: whether vertex slot `t` has a usable
    /// position. Not initialised: each of the T_max invocations writes its
    /// own word before the final barrier, and the epilogue reads only
    /// words below T_max after it.
    pub usable: u32,
    /// Private: whether this wave has executed an export instruction. Set
    /// whatever EXEC holds, so it is uniform in the wave (and shared by the
    /// slots, which are lanes of one wave).
    pub exported: u32,
    /// Private, per slot (the same variable twice under `Native`): the
    /// last `exp prim` value, and whether there was one.
    pub primitive: [u32; 2],
    pub primitive_written: [u32; 2],
    /// Private, per slot: whether pos0 was exported, and with no NaN
    /// component.
    pub position_written: [u32; 2],
    pub position_usable: [u32; 2],
    /// Output `f32x4[T_max]`, `BuiltIn Position`.
    pub positions: u32,
    /// Per exported parameter: its output `u32x4[T_max]` and a private
    /// "written" flag per slot.
    pub params: BTreeMap<u8, (u32, [u32; 2])>,
    /// This invocation's launch values in the function being emitted.
    pub builtins: Option<MeshBuiltins>,
}

/// An invocation's launch values, loaded in the current function.
#[derive(Clone, Copy)]
pub(super) struct MeshBuiltins {
    /// Per slot, guest thread `W * SubgroupId + SubgroupLocalInvocationId`,
    /// plus 32 in `Paired`'s slot 1: its vertex and primitive slot.
    pub thread: [u32; 2],
    /// Word of the workgroup's launch record.
    pub record: u32,
    /// T, the subgroup's launched threads.
    pub threads: u32,
    /// Per slot, `thread < T` (a bool).
    pub present: [u32; 2],
    /// `SubgroupId`.
    pub wave: u32,
}

impl Emitter<'_> {
    fn mesh(&self) -> &MeshState {
        self.mesh.as_ref().expect("a mesh module")
    }

    fn mesh_builtins(&self) -> MeshBuiltins {
        self.mesh()
            .builtins
            .expect("the prologue loads the launch values")
    }

    /// A private variable of `t` per slot: one shared by both slots unless
    /// the module is `Paired`.
    fn private_slots(&mut self, t: Type) -> Result<[u32; 2], Error> {
        let first = self.private(t)?;
        let second = if self.lanes_per_host == 2 {
            self.private(t)?
        } else {
            first
        };
        Ok([first, second])
    }

    /// A private variable of `t` starting at zero.
    fn private(&mut self, t: Type) -> Result<u32, Error> {
        let type_id = self.ty(t)?;
        let pointer = self.pointer(storage::PRIVATE, type_id)?;
        let zero = self.constant(t, 0)?;
        let id = self.fresh();
        inst(
            &mut self.globals,
            op::VARIABLE,
            &[pointer, id, storage::PRIVATE, zero],
        );
        self.variables.push(id);
        Ok(id)
    }

    /// A workgroup array of `n` words without an initializer (an
    /// initializer needs `shaderZeroInitializeWorkgroupMemory`): its words
    /// are undefined until written.
    fn workgroup_words(&mut self, n: u32) -> Result<u32, Error> {
        let array = self.type_key(TypeKey::Array(Type::U32, n))?;
        let pointer = self.pointer(storage::WORKGROUP, array)?;
        let id = self.fresh();
        inst(
            &mut self.globals,
            op::VARIABLE,
            &[pointer, id, storage::WORKGROUP],
        );
        self.variables.push(id);
        Ok(id)
    }

    /// An output array of `n` elements of `element`.
    fn output_array(&mut self, element: Type, n: u32) -> Result<u32, Error> {
        let array = self.type_key(TypeKey::Array(element, n))?;
        self.variable(storage::OUTPUT, array)
    }

    /// A pointer to word `index` of the workgroup array `variable`.
    fn workgroup_word(&mut self, variable: u32, index: u32) -> Result<u32, Error> {
        let u32_type = self.ty(Type::U32)?;
        let pointer = self.pointer(storage::WORKGROUP, u32_type)?;
        let id = self.fresh();
        self.emit_to(op::ACCESS_CHAIN, pointer, id, &[variable, index]);
        Ok(id)
    }

    fn load(&mut self, t: Type, pointer: u32) -> Result<u32, Error> {
        let type_id = self.ty(t)?;
        let id = self.fresh();
        self.emit_to(op::LOAD, type_id, id, &[pointer]);
        Ok(id)
    }

    /// Declares the mesh module's variables: the launch buffer at
    /// `launch_binding`, the workgroup state, the private export state (the
    /// status word included, so `main` can flush it after `guest` returns)
    /// and the outputs.
    pub(super) fn mesh_declare(
        &mut self,
        shape: MeshShape,
        launch_binding: u32,
    ) -> Result<(), Error> {
        let wave_size = self.interface.wave_size;
        let max_threads = shape.lowering.max_threads(wave_size);
        let launch = self.storage_buffer(launch_binding, false)?;
        let allocation = self.workgroup_words(ALLOCATION_WORDS)?;
        let usable = self.workgroup_words(max_threads)?;
        self.status = self.private(Type::U32)?;
        let primitive = self.private_slots(Type::U32)?;
        let primitive_written = self.private_slots(Type::BOOL)?;
        let position_written = self.private_slots(Type::BOOL)?;
        let position_usable = self.private_slots(Type::BOOL)?;
        let wave_exported = self.private(Type::BOOL)?;
        let positions = self.output_array(Type::F32X4, max_threads)?;
        self.decorate(positions, &[decoration::BUILT_IN, builtin::POSITION]);
        let mut params = BTreeMap::new();
        let exported = self.interface.params;
        for n in (0..32u8).filter(|n| exported >> n & 1 != 0) {
            let output = self.output_array(Type::U32X4, max_threads)?;
            self.decorate(output, &[decoration::LOCATION, n.into()]);
            let written = self.private_slots(Type::BOOL)?;
            params.insert(n, (output, written));
        }
        self.mesh = Some(MeshState {
            shape,
            layout: LaunchLayout {
                wave_size,
                waves: shape.lowering.waves,
            },
            max_threads,
            launch,
            allocation,
            usable,
            exported: wave_exported,
            primitive,
            primitive_written,
            position_written,
            position_usable,
            positions,
            params,
            builtins: None,
        });
        Ok(())
    }

    /// Loads this invocation's launch values in the current function.
    pub(super) fn mesh_launch(&mut self) -> Result<MeshBuiltins, Error> {
        let lane = self.builtin(builtin::SUBGROUP_LOCAL_INVOCATION_ID, Type::U32)?;
        let wave = self.builtin(builtin::SUBGROUP_ID, Type::U32)?;
        let group = self.builtin(builtin::WORKGROUP_ID, Type::U32X3)?;
        let base = self.iop_imm(op::I_MUL, wave, self.interface.wave_size)?;
        let thread = self.iop(op::I_ADD, base, lane)?;
        let x = self.extract(Type::U32, group, 0)?;
        let record = self.iop_imm(op::I_MUL, x, self.mesh().layout.words())?;
        let threads = self.record_word(record, LaunchLayout::THREADS)?;
        let present = self.icmp(op::U_LESS_THAN, thread, threads)?;
        let mut builtins = MeshBuiltins {
            thread: [thread; 2],
            record,
            threads,
            present: [present; 2],
            wave,
        };
        if self.lanes_per_host == 2 {
            // Slot 1: the upper half of the guest wave.
            let upper = self.iop_imm(op::I_ADD, thread, 32)?;
            builtins.thread[1] = upper;
            builtins.present[1] = self.icmp(op::U_LESS_THAN, upper, threads)?;
        }
        self.mesh.as_mut().expect("a mesh module").builtins = Some(builtins);
        Ok(builtins)
    }

    /// Word `offset` of the launch record starting at word `record`.
    fn record_word(&mut self, record: u32, offset: u32) -> Result<u32, Error> {
        let index = self.iop_imm(op::I_ADD, record, offset)?;
        self.load_word(self.mesh().launch, index)
    }

    /// An NGG launch value (see [`LaunchLayout`]): the SGPRs are the
    /// subgroup's and the wave's; a VGPR of an absent lane is 0.
    pub(super) fn mesh_system_value(&mut self, s: SystemValue) -> Result<u32, Error> {
        let b = self.mesh_builtins();
        let layout = self.mesh().layout;
        match s {
            SystemValue::GsTgInfo => self.record_word(b.record, LaunchLayout::GS_TG_INFO),
            SystemValue::MergedWaveInfo => {
                let first = self.iop_imm(op::I_ADD, b.record, layout.merged_wave_info(0))?;
                let index = self.iop(op::I_ADD, first, b.wave)?;
                self.load_word(self.mesh().launch, index)
            }
            // Varying (`opt::uniform`): emitted in each slot, for its thread.
            SystemValue::NggVgpr(k) => {
                let first = self.iop_imm(op::I_ADD, b.record, layout.vgpr(k.into(), 0))?;
                let index = self.iop(op::I_ADD, first, b.thread[self.slot])?;
                let value = self.load_word(self.mesh().launch, index)?;
                let zero = self.u32(0)?;
                self.select(Type::U32, b.present[self.slot], value, zero)
            }
            _ => unreachable!("stage_supports admits the NGG values only"),
        }
    }

    /// `s_sendmsg` GS_ALLOC_REQ (`stage_supports` admits no other message).
    /// The message is scalar: the wave sends it whatever EXEC holds, so
    /// guest lane 0, which every wave has, records it once per wave: it
    /// counts the request and stores M0[10:0] and M0[22:12] (contract §3,
    /// §9.4). Under `Paired` guest lane 0 is slot 0 of host lane 0; slot 1
    /// carries lanes 32-63, so the message is recorded once even if it were
    /// emitted in both slots. Control flow is wave-uniform, so lane 0 is
    /// here when its wave is.
    /// A wave that has already executed an export sets the order word: its
    /// exports came before the allocation (§9.4). That a wave exports
    /// before another wave's request is not detected: the waves' order is
    /// not observable without a barrier.
    pub(super) fn mesh_allocate(&mut self, m0: u32) -> Result<(), Error> {
        let lane = self.builtins().lanes[self.slot];
        let zero = self.u32(0)?;
        let first = self.icmp(op::I_EQUAL, lane, zero)?;
        let exported = self.load(Type::BOOL, self.mesh().exported)?;
        self.guarded(first, |e| {
            let allocation = e.mesh().allocation;
            let scope = e.u32(words::SCOPE_WORKGROUP)?;
            let semantics = e.u32(words::SEMANTICS_RELAXED)?;
            let one = e.u32(1)?;
            let early = e.select(Type::U32, exported, one, zero)?;
            let index = e.u32(ORDER)?;
            let order = e.workgroup_word(allocation, index)?;
            e.emit(op::ATOMIC_OR, Type::U32, &[order, scope, semantics, early])?;
            let index = e.u32(REQUESTS)?;
            let requests = e.workgroup_word(allocation, index)?;
            e.emit(
                op::ATOMIC_I_ADD,
                Type::U32,
                &[requests, scope, semantics, one],
            )?;
            let vertices = e.iop_imm(op::BITWISE_AND, m0, 0x7FF)?;
            let primitives = e.field(m0, 12, 11)?;
            for (word, value) in [(VERTICES, vertices), (PRIMITIVES, primitives)] {
                let index = e.u32(word)?;
                let pointer = e.workgroup_word(allocation, index)?;
                inst(
                    &mut e.body,
                    op::ATOMIC_STORE,
                    &[pointer, scope, semantics, value],
                );
            }
            Ok(())
        })
    }

    /// An export of a geometry function (`stage_supports`): pos0 and params
    /// write vertex slot `t` of their output in place; `exp prim` keeps its
    /// value for the epilogue. Lanes whose EXEC is clear write nothing, and
    /// an absent lane's export is not performed ([`Self::present_exec`]).
    /// An export is a per-lane write (`per_lane_write`), so `Paired` emits
    /// it in each slot, for the slot's thread.
    pub(super) fn mesh_export(&mut self, attr: ExportAttr, args: &[u32]) -> Result<(), Error> {
        let exec = self.present_exec(args[4])?;
        let slot = self.slot;
        let thread = self.mesh_builtins().thread[slot];
        let true_id = self.constant(Type::BOOL, 1)?;
        let wave_exported = self.mesh().exported;
        inst(&mut self.body, op::STORE, &[wave_exported, true_id]);
        match attr.target {
            12 => {
                let positions = self.mesh().positions;
                let f32_type = self.ty(Type::F32)?;
                let pointer_type = self.pointer(storage::OUTPUT, f32_type)?;
                self.guarded(exec, |e| {
                    let mut nan = e.constant(Type::BOOL, 0)?;
                    for (c, &bits) in args[..4].iter().enumerate() {
                        let index = e.u32(c as u32)?;
                        let pointer = e.fresh();
                        e.emit_to(
                            op::ACCESS_CHAIN,
                            pointer_type,
                            pointer,
                            &[positions, thread, index],
                        );
                        let value = e.emit(op::BITCAST, Type::F32, &[bits])?;
                        inst(&mut e.body, op::STORE, &[pointer, value]);
                        // The hardware culls a primitive with a NaN
                        // position (contract §9.7): an exponent of all ones
                        // with a nonzero mantissa.
                        let magnitude = e.iop_imm(op::BITWISE_AND, bits, 0x7FFF_FFFF)?;
                        let infinity = e.u32(0x7F80_0000)?;
                        let is_nan = e.icmp(op::U_GREATER_THAN, magnitude, infinity)?;
                        nan = e.emit(op::LOGICAL_OR, Type::BOOL, &[nan, is_nan])?;
                    }
                    let usable = e.emit(op::LOGICAL_NOT, Type::BOOL, &[nan])?;
                    let state = e.mesh();
                    let (written, usable_flag) =
                        (state.position_written[slot], state.position_usable[slot]);
                    inst(&mut e.body, op::STORE, &[written, true_id]);
                    inst(&mut e.body, op::STORE, &[usable_flag, usable]);
                    Ok(())
                })
            }
            20 => {
                let state = self.mesh();
                let (primitive, written) = (state.primitive[slot], state.primitive_written[slot]);
                self.guarded(exec, |e| {
                    inst(&mut e.body, op::STORE, &[primitive, args[0]]);
                    inst(&mut e.body, op::STORE, &[written, true_id]);
                    Ok(())
                })
            }
            target => {
                let (output, written) = self.mesh().params[&(target - 32)];
                let written = written[slot];
                let u32_type = self.ty(Type::U32)?;
                let pointer_type = self.pointer(storage::OUTPUT, u32_type)?;
                self.guarded(exec, |e| {
                    for (c, &value) in args[..4].iter().enumerate() {
                        let index = e.u32(c as u32)?;
                        let pointer = e.fresh();
                        e.emit_to(
                            op::ACCESS_CHAIN,
                            pointer_type,
                            pointer,
                            &[output, thread, index],
                        );
                        inst(&mut e.body, op::STORE, &[pointer, value]);
                    }
                    inst(&mut e.body, op::STORE, &[written, true_id]);
                    Ok(())
                })
            }
        }
    }

    /// The entry point `main`, around the already emitted `guest`.
    pub(super) fn mesh_main(&mut self, main: u32, guest: u32) -> Result<(), Error> {
        let void = self.type_key(TypeKey::Void)?;
        let function_type = self.type_key(TypeKey::Function)?;
        inst(
            &mut self.body,
            op::FUNCTION,
            &[void, main, words::CONTROL_NONE, function_type],
        );
        let entry = self.fresh();
        self.start_block(entry);
        let b = self.mesh_launch()?;
        // Uniform in the workgroup: T comes from its launch record.
        let max_threads = self.u32(self.mesh().max_threads)?;
        let u32_type = self.ty(Type::U32)?;
        let count = self.fresh();
        self.emit_to(
            op::EXT_INST,
            u32_type,
            count,
            &[self.glsl, glsl::U_MIN, b.threads, max_threads],
        );
        inst(&mut self.body, op::SET_MESH_OUTPUTS_EXT, &[count, count]);
        // Thread 0 zeroes the allocation words; the entry barrier makes
        // them visible before any wave can request (§9.3).
        let zero = self.u32(0)?;
        let first = self.icmp(op::I_EQUAL, b.thread[0], zero)?;
        let allocation = self.mesh().allocation;
        self.guarded(first, |e| {
            for word in 0..ALLOCATION_WORDS {
                let index = e.u32(word)?;
                let pointer = e.workgroup_word(allocation, index)?;
                inst(&mut e.body, op::STORE, &[pointer, zero]);
            }
            Ok(())
        })?;
        self.control_barrier(words::SCOPE_WORKGROUP)?;
        let call = self.fresh();
        self.emit_to(op::FUNCTION_CALL, void, call, &[guest]);
        // Publish each slot's vertex usability for the primitives that name
        // it: every one of the T_max words is written.
        for slot in 0..self.lanes_per_host {
            let usable = self.load(Type::BOOL, self.mesh().position_usable[slot])?;
            let one = self.u32(1)?;
            let zero = self.u32(0)?;
            let word = self.select(Type::U32, usable, one, zero)?;
            let pointer = self.workgroup_word(self.mesh().usable, b.thread[slot])?;
            inst(&mut self.body, op::STORE, &[pointer, word]);
        }
        // The final barrier: every wave's request, exports and usability
        // are visible after it, and only after it (§9.6).
        self.control_barrier(words::SCOPE_WORKGROUP)?;
        self.mesh_epilogue(b, count)?;
        self.flush_status()?;
        inst(&mut self.body, op::RETURN, &[]);
        inst(&mut self.body, op::FUNCTION_END, &[]);
        Ok(())
    }

    /// The allocation checks, once, and the primitive slot of each of this
    /// invocation's slots (contract §9.4, §9.7, §9.10). `count` is `min(T,
    /// T_max)`.
    fn mesh_epilogue(&mut self, b: MeshBuiltins, count: u32) -> Result<(), Error> {
        let state = self.mesh();
        let (allocation, shape, max_threads, layout) = (
            state.allocation,
            state.shape,
            state.max_threads,
            state.layout,
        );
        let word = |e: &mut Self, index| -> Result<u32, Error> {
            let index = e.u32(index)?;
            let pointer = e.workgroup_word(allocation, index)?;
            e.load(Type::U32, pointer)
        };
        let requests = word(self, REQUESTS)?;
        let order = word(self, ORDER)?;
        let mut vertices = word(self, VERTICES)?;
        let mut primitives = word(self, PRIMITIVES)?;
        let zero = self.u32(0)?;
        let none = self.icmp(op::I_EQUAL, requests, zero)?;
        let missing = if shape.implicit_allocation {
            // No message: the subgroup's input counts (§9.4).
            let s2 = self.record_word(b.record, LaunchLayout::GS_TG_INFO)?;
            let input_vertices = self.field(s2, 12, 9)?;
            let input_primitives = self.field(s2, 22, 9)?;
            vertices = self.select(Type::U32, none, input_vertices, vertices)?;
            primitives = self.select(Type::U32, none, input_primitives, primitives)?;
            self.constant(Type::BOOL, 0)?
        } else {
            none
        };
        let one = self.u32(1)?;
        let mut bad = self.icmp(op::U_GREATER_THAN, requests, one)?;
        for condition in [
            missing,
            self.icmp(op::I_NOT_EQUAL, order, zero)?,
            self.icmp(op::U_GREATER_THAN, vertices, b.threads)?,
            self.icmp(op::U_GREATER_THAN, primitives, b.threads)?,
        ] {
            bad = self.emit(op::LOGICAL_OR, Type::BOOL, &[bad, condition])?;
        }
        let no_vertices = self.icmp(op::I_EQUAL, vertices, zero)?;
        // The hardware requires both counts to be zero when either is
        // zero (Mesa ac_nir_ngg_alloc_vertices_and_primitives, contract §3).
        let no_primitives = self.icmp(op::I_EQUAL, primitives, zero)?;
        let empty = self.emit(
            op::LOGICAL_NOT_EQUAL,
            Type::BOOL,
            &[no_vertices, no_primitives],
        )?;
        let bad_allocation = self.emit(op::LOGICAL_OR, Type::BOOL, &[bad, empty])?;
        self.flag(bad_allocation, status::MESH_ALLOCATION)?;
        // A record whose T does not need exactly this module's waves.
        let max = self.u32(max_threads)?;
        let fewer = self.u32(max_threads - layout.wave_size)?;
        let over = self.icmp(op::U_GREATER_THAN, b.threads, max)?;
        let under = self.icmp(op::U_LESS_THAN_EQUAL, b.threads, fewer)?;
        let bad_launch = self.emit(op::LOGICAL_OR, Type::BOOL, &[over, under])?;
        self.flag(bad_launch, status::MESH_LAUNCH)?;
        let culled = self.emit(op::LOGICAL_OR, Type::BOOL, &[bad_allocation, bad_launch])?;
        let vertices = self.select(Type::U32, culled, zero, vertices)?;
        let primitives = self.select(Type::U32, culled, zero, primitives)?;
        let allocated = Allocated {
            vertices,
            primitives,
            count,
        };
        let mut outputs = None;
        for slot in 0..self.lanes_per_host {
            self.mesh_slot(b, slot, allocated, &mut outputs)?;
        }
        Ok(())
    }

    /// Slot `slot`'s vertex checks and primitive slot, after the allocation
    /// checks. `outputs` holds the index and cull outputs once the first
    /// slot has declared them.
    fn mesh_slot(
        &mut self,
        b: MeshBuiltins,
        slot: usize,
        allocated: Allocated,
        outputs: &mut Option<(u32, u32)>,
    ) -> Result<(), Error> {
        let Allocated {
            vertices,
            primitives,
            count,
        } = allocated;
        let state = self.mesh();
        let (usable_words, shape, max_threads) = (state.usable, state.shape, state.max_threads);
        let thread = b.thread[slot];
        let zero = self.u32(0)?;
        let max = self.u32(max_threads)?;
        // An allocated vertex its thread did not export is undefined in
        // Vulkan, as in the vertex path.
        let owns_vertex = self.icmp(op::U_LESS_THAN, thread, vertices)?;
        let mut flags = vec![self.mesh().position_written[slot]];
        flags.extend(
            self.mesh()
                .params
                .values()
                .map(|&(_, written)| written[slot]),
        );
        for written in flags {
            let written = self.load(Type::BOOL, written)?;
            let unwritten = self.emit(op::LOGICAL_NOT, Type::BOOL, &[written])?;
            let missing = self.and(owns_vertex, unwritten)?;
            self.flag(missing, status::UNDEFINED)?;
        }

        // Primitive slot `t`.
        let value = self.load(Type::U32, self.mesh().primitive[slot])?;
        let exported = self.load(Type::BOOL, self.mesh().primitive_written[slot])?;
        let null_bit = self.field(value, 31, 1)?;
        let not_null = self.icmp(op::I_EQUAL, null_bit, zero)?;
        let owns_primitive = self.icmp(op::U_LESS_THAN, thread, primitives)?;
        let named = self.and(owns_primitive, exported)?;
        let named = self.and(named, not_null)?;
        let true_id = self.constant(Type::BOOL, 1)?;
        let (mut in_range, mut usable) = (true_id, true_id);
        let mut corners = Vec::new();
        for k in 0..shape.primitive.corners() {
            let index = self.field(value, 10 * k, 9)?;
            let inside = self.icmp(op::U_LESS_THAN, index, vertices)?;
            in_range = self.and(in_range, inside)?;
            // Vertex slots past T_max have no word; they are past V too.
            let declared = self.icmp(op::U_LESS_THAN, index, max)?;
            let slot = self.select(Type::U32, declared, index, zero)?;
            let pointer = self.workgroup_word(usable_words, slot)?;
            let word = self.load(Type::U32, pointer)?;
            let set = self.icmp(op::I_NOT_EQUAL, word, zero)?;
            usable = self.and(usable, set)?;
            corners.push(index);
        }
        let outside = self.emit(op::LOGICAL_NOT, Type::BOOL, &[in_range])?;
        let named_outside = self.and(named, outside)?;
        self.flag(named_outside, status::MESH_INDEX)?;
        let keep = self.and(named, in_range)?;
        let keep = self.and(keep, usable)?;
        let cull = self.emit(op::LOGICAL_NOT, Type::BOOL, &[keep])?;
        // Provoking vertex first: (a, b, c) -> (c, a, b) keeps the winding;
        // a line's endpoints swap (§9.10).
        if shape.provoking_last {
            corners.rotate_right(1);
        }
        let mut indices = Vec::with_capacity(corners.len());
        for corner in corners {
            indices.push(self.select(Type::U32, keep, corner, zero)?);
        }
        let (element, which) = match shape.primitive {
            MeshPrimitive::Lines => (Type::U32X2, builtin::PRIMITIVE_LINE_INDICES_EXT),
            MeshPrimitive::Triangles => (Type::U32X3, builtin::PRIMITIVE_TRIANGLE_INDICES_EXT),
        };
        let index_value = self.emit(op::COMPOSITE_CONSTRUCT, element, &indices)?;
        let (index_output, cull_output) = match *outputs {
            Some(declared) => declared,
            None => {
                let index_output = self.output_array(element, max_threads)?;
                self.decorate(index_output, &[decoration::BUILT_IN, which]);
                let cull_output = self.output_array(Type::BOOL, max_threads)?;
                self.decorate(
                    cull_output,
                    &[decoration::BUILT_IN, builtin::CULL_PRIMITIVE_EXT],
                );
                self.decorate(cull_output, &[decoration::PER_PRIMITIVE_EXT]);
                *outputs.insert((index_output, cull_output))
            }
        };
        let element_type = self.ty(element)?;
        let element_pointer = self.pointer(storage::OUTPUT, element_type)?;
        let bool_type = self.ty(Type::BOOL)?;
        let bool_pointer = self.pointer(storage::OUTPUT, bool_type)?;
        let declared = self.icmp(op::U_LESS_THAN, thread, count)?;
        self.guarded(declared, |e| {
            let pointer = e.fresh();
            e.emit_to(
                op::ACCESS_CHAIN,
                element_pointer,
                pointer,
                &[index_output, thread],
            );
            inst(&mut e.body, op::STORE, &[pointer, index_value]);
            let pointer = e.fresh();
            e.emit_to(
                op::ACCESS_CHAIN,
                bool_pointer,
                pointer,
                &[cull_output, thread],
            );
            inst(&mut e.body, op::STORE, &[pointer, cull]);
            Ok(())
        })
    }
}

/// The allocation every slot's checks read: the allocated vertices and
/// primitives (0 once culled) and `min(T, T_max)`.
#[derive(Clone, Copy)]
struct Allocated {
    vertices: u32,
    primitives: u32,
    count: u32,
}
