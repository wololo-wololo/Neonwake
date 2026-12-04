// SPDX-License-Identifier: GPL-2.0-only

//! Lowering of verified SSA to SPIR-V 1.6 for Vulkan 1.3 compute, vertex,
//! fragment and mesh (NGG geometry, [`emit_mesh`]) stages.
//!
//! Written for Neonwake from the SPIR-V specification; no upstream emitter is
//! used. One SPIR-V invocation runs one guest lane, so the host subgroup must
//! be the guest wave, or for a graphics stage part of one (see [`Interface`]).
//! The supported subset is integer and boolean arithmetic, exact f32
//! operations (including integer software add/subtract/multiply), lane masks,
//! lane reads, user data, compute system values, raw dword buffer loads and
//! stores, LDS and its 32-bit atomics, barriers, scalar loads, and the vertex
//! and pixel inputs, interpolation parameters and exports. Anything else is
//! rejected with [`Error::Unsupported`].
//!
//! Modules need `VK_KHR_shader_maximal_reconvergence`, so lanes reconverge at
//! a divergent selection's merge as in the interpreter. Undefined arithmetic
//! (see [`status::UNDEFINED`]), unreachable blocks and more than
//! [`MAX_LOOP_ITERATIONS`] loop iterations set a [`status`] bit, so they cannot
//! yield results that look like a pass, and guest loops are bounded.
//!
//! # Resources
//!
//! Descriptor set 0 holds storage buffers of 32-bit words:
//!
//! * binding [`CONTROL_BINDING`]: word 0 is the status word the shader ORs
//!   [`status`] bits into, then the user-data words, then the guest base
//!   address (low, high) the host bound for each buffer binding.
//! * binding [`FIRST_BUFFER_BINDING`] + `i`: plan buffer `i`
//!   ([`ShaderResourceInfo::buffers`](crate::resources::ShaderResourceInfo)),
//!   word `k` being guest bytes `4k..4k + 4` after the V# base.
//!
//! Range checks use the descriptor the program computes, exactly as the
//! interpreter's `buffer_in_bounds` does. The host binding only has to cover
//! the bytes the descriptor allows. An active access that the bound buffer
//! cannot serve sets a status bit instead of being dropped, so a run whose
//! status is not zero has not executed the guest program.

mod lane_slots;
mod mesh;
mod soft_float;
mod words;

use crate::cfg::dom;
use crate::hash::{HashMap, HashSet};
use crate::mesh::{LaunchLayout, MeshRequirements, MeshShape};
use crate::resources::{ResourceBinding, ResourceOperand, ShaderResourcePlan};
use crate::ssa::{
    Access, AtomicOp, BufferAttr, BufferData, ExportAttr, FCmp, Function, ICmp, InterpParam, Merge,
    Op, Rounding, Scalar, Stage, SystemValue, Terminator, Type, Value,
};
use crate::wave::WaveLowering;
use std::collections::{BTreeMap, BTreeSet};
use words::{builtin, capability, decoration, glsl, inst, op, storage};

pub const CONTROL_BINDING: u32 = 0;
pub const FIRST_BUFFER_BINDING: u32 = 1;
/// Largest workgroup a guest compute dispatch can have.
pub const MAX_WORKGROUP_INVOCATIONS: u32 = 1024;
/// Largest LDS allocation a workgroup can have.
pub const MAX_LDS_BYTES: u32 = 65536;

/// Bits of the status word. Each means the guest program did not run as
/// written, so the dispatch's results must not be used.
pub mod status {
    /// An in-range buffer access reached past the bound host buffer.
    pub const BINDING_RANGE: u32 = 1;
    /// Compute: the host subgroup is not the guest wave (its size differs
    /// from the one the lowering requires). Graphics modules do not depend
    /// on the host subgroup's size.
    pub const WAVE_LAYOUT: u32 = 2;
    /// Graphics: a lane read named a lane the guest wave does not have (in a
    /// vertex module, any lane but 0; in a pixel module, lanes 4 and up,
    /// past the quad). Compute
    /// launches every lane of its waves, so a compute lane read sets
    /// [`UNDEFINED`] only for a lane past the wave.
    pub const ABSENT_LANE: u32 = 4;
    /// A buffer access's V# base differs from the base the host bound.
    pub const BINDING_BASE: u32 = 8;
    /// An operation whose result the interpreter leaves undefined (a division
    /// by zero, a shift or bit field past the width) or an unreachable block.
    pub const UNDEFINED: u32 = 16;
    /// The invocation started more than
    /// [`MAX_LOOP_ITERATIONS`](super::MAX_LOOP_ITERATIONS) loop iterations and
    /// returned.
    pub const LOOP_LIMIT: u32 = 32;
    /// Compute: an absent lane of a partial wave (one past the workgroup's
    /// threads) had its EXEC bit set at a buffer or LDS store or an LDS
    /// atomic. On the hardware its address and data would come from launch
    /// state the host does not model, so the write was not performed (the
    /// interpreter's `Machine::absent_access`). Loads are performed.
    pub const ABSENT_ACCESS: u32 = 64;
    /// Pixel: a helper invocation had its EXEC bit set at a buffer store. On
    /// the guest a helper lane in whole-quad mode performs it; on the host a
    /// helper's stores have no effect, so the write was not performed.
    pub const HELPER_WRITE: u32 = 128;
    /// Mesh: the subgroup's GS_ALLOC_REQ was invalid, so every primitive of
    /// the workgroup is culled (`docs/NGG_CONTRACT.md` §9.4): a second
    /// request, counts above the subgroup's threads, exactly one zero count,
    /// no request without `PRIMGEN_PASSTHRU_NO_MSG`, or a
    /// request after an export of the same wave. The
    /// guest hardware hangs or misbehaves there; this is a diagnostic.
    pub const MESH_ALLOCATION: u32 = 256;
    /// Mesh: a primitive named a vertex slot at or past the allocated
    /// vertices. It is culled instead of reading whatever the slot holds
    /// (contract §9.7).
    pub const MESH_INDEX: u32 = 512;
    /// Mesh: the launch record's thread count T does not need exactly the
    /// module's waves (`(waves - 1) * W < T <= waves * W`), so the record
    /// was formed for another module; every primitive is culled.
    pub const MESH_LAUNCH: u32 = 1024;
}

/// Loop iterations one invocation may start, over all loops, before it returns
/// with [`status::LOOP_LIMIT`]. Bounds the run time of guest code.
pub const MAX_LOOP_ITERATIONS: u32 = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The function's stage differs from the requested module stage.
    Stage(Stage),
    WaveSize(u32),
    /// A wave lowering the emitter does not implement for the function.
    WaveLowering(WaveLowering),
    /// A workgroup dimension is zero or the workgroup is too large.
    LocalSize,
    /// The workgroup's last wave is partial, but the function was translated
    /// for full waves (`InitialExec::All`, so EXEC starts all ones), which
    /// would run its absent lanes.
    PartialWave {
        threads: u32,
    },
    /// An operation outside the supported subset; `value` is its SSA number.
    Unsupported {
        value: u32,
        op: String,
    },
    UnsupportedType(Type),
    /// A buffer access or scalar load the resource plan did not give a dense
    /// buffer binding (or, for a scalar load, a flattened-table slot).
    Unplanned {
        pc: u32,
    },
    /// A block without a terminator, a loop header ending in a conditional
    /// branch, or a phi whose arguments do not match its block's predecessors.
    Unstructured {
        block: u32,
    },
    /// An instruction or the module exceeds SPIR-V's encoding limits.
    TooLarge,
    /// More LDS than a workgroup can have.
    LdsSize(u32),
    /// A workgroup barrier (`value`) that an invocation could skip by leaving
    /// first: through a return or unreachable block it does not dominate, or
    /// through a loop bound on any path bypassing it. Vulkan leaves a
    /// barrier that not every invocation reaches undefined (a hang or device
    /// loss), while the guest releases it once the other waves have ended.
    SkippableBarrier {
        value: u32,
    },
    /// A multiwave LDS atomic/append site that some invocation could skip.
    /// Its ordered lowering needs workgroup barriers, so the same reachability
    /// proof as a guest workgroup barrier is required.
    SkippableAtomic {
        value: u32,
    },
    /// The function fails [`crate::ssa::verify::verify`]: its SSA form or an
    /// operand type is invalid, so no valid SPIR-V could be emitted for it.
    Invalid(String),
    /// A vertex function breaks a passthrough NGG rule of [`emit_vertex`]
    /// (the reason): the host's primitive assembly could not stand in for
    /// the primitive it exports.
    Passthrough(&'static str),
    /// A pixel function not translated with EXEC starting at the live pixels
    /// ([`Function::live_pixel_exec`]): its helpers would take part in
    /// ballots, lane reads and EXEC counts.
    PixelExec,
    /// Pixel LDS that per-lane private slots cannot hold (the reason): only
    /// one-dword loads and stores at a constant plus 4 bytes per lane, with
    /// keys a wave of dwords apart (`ds_{read,write}_addtid_b32`).
    LaneSlots(&'static str),
}

/// `exp prim`, export target 20 (GFX10+).
const PRIM_TARGET: u8 = 20;

/// The `s_sendmsg` immediate of `GS_ALLOC_REQ`.
const GS_ALLOC_REQ: u16 = 9;

/// The M0 of a passthrough vertex's `GS_ALLOC_REQ` (vertices | primitives
/// << 12, the NGG contract of #88): one vertex and one primitive, the
/// subgroup
/// [`TranslateOptions::ngg_passthrough`](crate::translate::TranslateOptions::ngg_passthrough)
/// launches.
pub const PASSTHROUGH_ALLOC: u32 = 1 | 1 << 12;

/// What the host must provide to run a module. A compute pipeline must
/// require the subgroup size of its `wave_lowering`
/// (`VK_EXT_subgroup_size_control`, core in 1.3; today always `wave_size`,
/// as only `Native` is emitted) with full subgroups, and its workgroup is
/// `host_local_size`: one subgroup per guest wave, so guest lane identity
/// comes from the subgroup built-ins. A vertex module runs each vertex as a
/// one-lane wave (`LaneWave`) and uses no subgroup operation. A pixel module
/// runs each 2x2 quad as one guest wave (`QuadWave`): it needs quad
/// operations and `VK_KHR_shader_quad_control` (`shaderQuadControl`) in the
/// fragment stage, with maximal reconvergence, but no subgroup size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub stage: Stage,
    /// The guest wave size.
    pub wave_size: u32,
    /// How guest lanes map onto host invocations. Compute: `Native` or
    /// `Paired`, which also gives the subgroup size the pipeline must require
    /// ([`WaveLowering::required_subgroup`]). Vertex: `LaneWave`. Pixel:
    /// `QuadWave`.
    pub wave_lowering: Option<WaveLowering>,
    /// The guest workgroup. `[1, 1, 1]` for a graphics stage.
    pub local_size: [u32; 3],
    /// The workgroup the pipeline dispatches
    /// ([`crate::wave::host_local_size`]): `[S, waves, 1]` for compute,
    /// `[1, 1, 1]` for a graphics stage.
    pub host_local_size: [u32; 3],
    /// Vertex: the params it exports (bit n: `exp paramN`, a `u32x4` output
    /// at location n). Pixel: the attributes it interpolates (bit n: a
    /// per-vertex `u32x4` input at location n,
    /// `VK_KHR_fragment_shader_barycentric`).
    pub params: u32,
    /// Pixel: the color targets it exports (bit n: `exp mrtN`, a `u32x4`
    /// output at location n, the 32-bit ABGR export format).
    pub targets: u32,
    /// Pixel: the module reads barycentric coordinates or per-vertex inputs
    /// (`fragmentShaderBarycentric`).
    pub barycentric: bool,
    /// Pixel: components occupied by declared built-in inputs.
    pub pixel_builtin_components: u32,
    pub user_data_words: u32,
    /// Plan buffers, bound at `FIRST_BUFFER_BINDING..FIRST_BUFFER_BINDING + buffers`.
    pub buffers: u32,
    /// The module uses 64-bit integers (`shaderInt64`).
    pub int64: bool,
    /// The module uses subgroup shuffles.
    pub shuffle: bool,
    /// The module computes with f32 and declares the float controls that
    /// make it exact: round to nearest even, and signed zeros, infinities and
    /// NaNs preserved.
    pub float32: bool,
    /// Whether the module needs the optional f32 denormal-preservation mode.
    /// Currently false: arithmetic and denormal decisions use integer bits.
    pub denorm_preserve32: bool,
    /// Words of the flattened resource table
    /// (`ResourceSnapshot::flattened_resource_table`) the module reads: the
    /// scalar loads the host performs. They follow the buffer bases.
    pub table_words: u32,
    /// Bytes of workgroup memory the module declares for LDS; 0 if it uses
    /// none. Zero-initialized (`shaderZeroInitializeWorkgroupMemory`) except
    /// in a mesh module, whose LDS is undefined at launch (contract §9.3).
    pub lds_bytes: u32,
    /// A mesh module's lowering and launch buffer; `None` for other stages.
    pub mesh: Option<MeshInterface>,
}

/// What the host must know to run a mesh module ([`emit_mesh`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeshInterface {
    pub shape: MeshShape,
    /// `T_max`: declared `OutputVertices` and `OutputPrimitivesEXT`.
    pub max_threads: u32,
    /// The binding of the launch buffer (after the plan buffers), whose
    /// record `WorkgroupId.x` the workgroup reads.
    pub launch_binding: u32,
    pub layout: LaunchLayout,
}

impl Interface {
    pub const STATUS_WORD: u32 = 0;

    /// The descriptor set of the module's buffers: 1 for a pixel module, so
    /// that it and its vertex module can share a pipeline layout; else 0.
    pub fn descriptor_set(&self) -> u32 {
        u32::from(self.stage == Stage::Pixel)
    }

    pub fn user_data_word(&self, index: u32) -> u32 {
        1 + index
    }

    /// Word of the low half of buffer `binding`'s bound base; the high half
    /// follows it.
    pub fn buffer_base_word(&self, buffer: u32) -> u32 {
        1 + self.user_data_words + 2 * buffer
    }

    /// Word of flattened-table slot `slot`.
    pub fn table_word(&self, slot: u32) -> u32 {
        1 + self.user_data_words + 2 * self.buffers + slot
    }

    pub fn control_words(&self) -> u32 {
        self.table_word(self.table_words)
    }

    /// What a mesh module's pipeline needs from the device, for the Vulkan
    /// mesh gate (`nw_vulkan::mesh::check`, #92); `None` for other stages.
    pub fn mesh_requirements(&self) -> Option<MeshRequirements> {
        let mesh = self.mesh?;
        let params = self.params.count_ones();
        let parameter_locations = u32::BITS - self.params.leading_zeros();
        let mut operations = crate::wave::operations::BASIC | crate::wave::operations::BALLOT;
        if self.shuffle {
            operations |= crate::wave::operations::SHUFFLE;
        }
        Some(MeshRequirements {
            local_size: self.host_local_size,
            output_vertices: mesh.max_threads,
            output_primitives: mesh.max_threads,
            // Reserve the user span through the highest declared location,
            // plus one location each for Position and CullPrimitiveEXT.
            // Output memory counts declared locations and excludes indices.
            output_components: 4 * (2 + parameter_locations),
            vertex_output_bytes: 16 * (1 + params),
            primitive_output_bytes: 16,
            shared_memory_bytes: self.lds_bytes + 4 * (mesh::ALLOCATION_WORDS + mesh.max_threads),
            subgroup_size: self.wave_lowering.and_then(WaveLowering::required_subgroup),
            full_subgroups: true,
            subgroup_operations: operations,
            maximal_reconvergence: true,
            zero_initialize_workgroup_memory: false,
        })
    }
}

/// A module produced by this emitter. Its fields are private so that a
/// `Module` always holds the emitter's output for its interface, which the
/// Vulkan runner relies on.
#[derive(Clone, Debug)]
pub struct Module {
    words: Vec<u32>,
    interface: Interface,
}

impl Module {
    pub fn words(&self) -> &[u32] {
        &self.words
    }

    pub fn interface(&self) -> &Interface {
        &self.interface
    }

    pub fn bytes(&self) -> Vec<u8> {
        self.words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
}

/// Lowers `function`, whose buffer accesses `plan` resolved, to a compute
/// module with workgroups of `local_size` and `lds_bytes` of LDS (the
/// dispatch's allocation; accesses past it read 0 and stores are dropped).
///
/// Emission is O(v + b) time and memory for v values and b blocks, plus a
/// constant number of instructions per buffer, scalar or LDS access dword,
/// LDS atomic, lane read, loop header and return. Verification includes dominator
/// analysis; synchronization validation adds O(e log b + k*x) time for e edges,
/// k workgroup synchronization sites and x exit sites.
pub fn emit_compute(
    function: &Function,
    plan: &ShaderResourcePlan,
    local_size: [u32; 3],
    lds_bytes: u32,
) -> Result<Module, Error> {
    let wave = WaveLowering::Native {
        subgroup: function.wave_size,
    };
    emit_compute_lowered(function, plan, local_size, lds_bytes, wave)
}

/// [`emit_compute`] with the wave lowering [`crate::wave::select`] chose:
/// `Native` with the function's wave size, or `Paired` for wave64. Any other
/// lowering fails with [`Error::WaveLowering`] instead of emitting a module
/// shaped for another one.
///
/// The module runs each guest wave as one host subgroup of a workgroup of
/// [`crate::wave::host_local_size`]. With `j` the invocation's
/// `SubgroupLocalInvocationId`: under `Native` it is guest thread
/// `W * SubgroupId + j`; under `Paired` it carries two guest lanes, `j` and
/// `j + 32` (slots 0 and 1), so threads `64 * SubgroupId + j + 32 s`.
/// Lane-varying values are emitted once per slot and wave-uniform ones once;
/// a paired function that branches on a lane-varying value, or reads one
/// into a wave-uniform value other than a ballot or lane read, fails with
/// [`Error::Unsupported`]. A lane past the `local_size` threads is absent.
/// Absent lanes take part in ballots and lane reads and start with EXEC
/// clear; their launch values are 0. A function translated for full waves
/// fails with [`Error::PartialWave`] when the last wave is partial.
pub fn emit_compute_lowered(
    function: &Function,
    plan: &ShaderResourcePlan,
    local_size: [u32; 3],
    lds_bytes: u32,
    wave: WaveLowering,
) -> Result<Module, Error> {
    if lds_bytes > MAX_LDS_BYTES {
        return Err(Error::LdsSize(lds_bytes));
    }
    let native = WaveLowering::Native {
        subgroup: function.wave_size,
    };
    if wave != native && !(wave == WaveLowering::Paired && function.wave_size == 64) {
        return Err(Error::WaveLowering(wave));
    }
    emit(
        function,
        plan,
        Stage::Compute,
        local_size,
        lds_bytes,
        Some(wave),
        None,
    )
}

/// Lowers a geometry (NGG) `function`, translated with
/// [`crate::translate::TranslateOptions::ngg`], to a `VK_EXT_mesh_shader`
/// module of `shape` (#88; [`crate::mesh`], `docs/SHADER_COMPILER.md`).
/// `Native` with the function's wave size and, for wave64, `Paired` are
/// implemented; another lowering fails with [`Error::WaveLowering`]. The
/// workgroup is `[S, waves, 1]`, one full subgroup of the required size S
/// per guest wave (`Paired`: S = 32, each invocation carrying guest lanes
/// j and j + 32, as for compute); its launch values come from the launch buffer
/// ([`MeshInterface::launch_binding`]). LDS, `s_barrier`, lane operations
/// and partial waves are lowered as for compute. Every guest exit returns
/// to one epilogue after a final workgroup barrier.
///
/// Uses the same verification, structurization and synchronization bounds as
/// [`emit_compute`], plus O(p) emission for p exported parameters. The mesh
/// epilogue has a constant number of instructions (three corners at most).
pub fn emit_mesh(
    function: &Function,
    plan: &ShaderResourcePlan,
    shape: MeshShape,
) -> Result<Module, Error> {
    let wave = shape.lowering.wave;
    if function.stage != Stage::Geometry {
        return Err(Error::Stage(function.stage));
    }
    if shape.lds_bytes > MAX_LDS_BYTES {
        return Err(Error::LdsSize(shape.lds_bytes));
    }
    if shape.lowering.local_size(function.wave_size).is_none() {
        return Err(Error::WaveLowering(wave));
    }
    let threads = shape.lowering.max_threads(function.wave_size);
    // A subgroup's T is per workgroup, so every module may run a partial
    // last wave.
    if !function.partial_waves {
        return Err(Error::PartialWave { threads });
    }
    emit(
        function,
        plan,
        Stage::Geometry,
        [threads, 1, 1],
        shape.lds_bytes,
        Some(wave),
        Some(shape),
    )
}

/// Lowers a vertex `function` as [`emit_compute`] does, to a vertex module.
/// `exp pos0` writes the position and `exp paramN` the `u32x4` output at
/// location n: a pixel module's attribute n reads it.
///
/// Each invocation is one guest wave whose only lane is lane 0
/// ([`WaveLowering::LaneWave`], the interpreter's one-lane `Machine`): the
/// lane id is 0, a ballot is the predicate in bit 0, and a lane read of
/// lane 0 is the value; a read of another lane gives 0 and sets
/// [`status::ABSENT_LANE`]. The module uses no subgroup operation.
///
/// A passthrough NGG function
/// ([`TranslateOptions::ngg_passthrough`](crate::translate::TranslateOptions::ngg_passthrough))
/// may send `GS_ALLOC_REQ` (`s_sendmsg 9`), which emits nothing, and must
/// export its primitive exactly once, unconditionally in the entry block,
/// as the unmodified [`SystemValue::NggPrimitive`]: the export emits
/// nothing, since the host's primitive assembly makes the same primitive.
/// Anything else fails with [`Error::Passthrough`], as does a module that
/// reads a launch register the host does not provide
/// ([`SystemValue::Unprovided`], [`Error::Unsupported`]).
pub fn emit_vertex(function: &Function, plan: &ShaderResourcePlan) -> Result<Module, Error> {
    emit(
        function,
        plan,
        Stage::Vertex,
        [1; 3],
        0,
        Some(WaveLowering::LaneWave),
        None,
    )
}

/// Lowers a pixel `function` as [`emit_compute`] does, to a fragment module.
/// Attribute n interpolates from the three vertices' `u32x4` input at
/// location n, `exp mrtN` writes the `u32x4` output at location n, and an
/// invocation whose EXEC is off at its last valid-mask export is demoted:
/// it writes no target. A path missing a valid-mask or `done` export fails.
///
/// Each 2x2 quad is one guest wave ([`WaveLowering::QuadWave`], the
/// interpreter's four-lane `Machine`): lanes 0-3 are the quad's invocations
/// in `SubgroupLocalInvocationId & 3` order (helpers included,
/// `RequireFullQuadsKHR`), and lanes 4 and up are absent. A ballot gathers
/// the four predicates with quad broadcasts; a lane read of lane 0-3 is a
/// quad broadcast, and one of lanes 4 and up gives 0 and sets
/// [`status::ABSENT_LANE`]. `SystemValue::HelperInvocation` is the
/// `HelperInvocation` built-in, so a function translated with
/// `InitialExec::NotSystem(HelperInvocation)` starts with the guest's
/// EXEC (live pixels only). Each invocation reports its quad's status. The
/// module declares `QuadDerivativesKHR`, so derivatives and quad
/// operations need only quad-uniform control flow, which the guest's
/// branches on wave-uniform values give.
pub fn emit_pixel(function: &Function, plan: &ShaderResourcePlan) -> Result<Module, Error> {
    emit(
        function,
        plan,
        Stage::Pixel,
        [1; 3],
        0,
        Some(WaveLowering::QuadWave),
        None,
    )
}

fn emit(
    function: &Function,
    plan: &ShaderResourcePlan,
    stage: Stage,
    local_size: [u32; 3],
    lds_bytes: u32,
    lowering: Option<WaveLowering>,
    mesh: Option<MeshShape>,
) -> Result<Module, Error> {
    if function.stage != stage {
        return Err(Error::Stage(function.stage));
    }
    // The emitter assumes well-formed SSA and operand types, so a function
    // built or edited outside the translator is checked before lowering.
    // Check supported operand shapes first: the SSA type verifier assumes
    // the required operands exist when it inspects them.
    for (index, data) in function.values.iter().enumerate() {
        if data.block.is_none() {
            continue;
        }
        let args = data
            .args
            .iter()
            .map(|a| {
                function
                    .values
                    .get(a.index())
                    .map(|value| value.ty)
                    .ok_or_else(|| {
                        Error::Invalid(format!("value {index} has an out-of-range operand"))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if !types_supported(data.op, data.ty, &args) || !stage_supports(stage, data.op) {
            return Err(Error::Unsupported {
                value: index as u32,
                op: data.op.name(),
            });
        }
    }
    crate::ssa::verify::verify(function, true).map_err(Error::Invalid)?;
    if !matches!(function.wave_size, 32 | 64) {
        return Err(Error::WaveSize(function.wave_size));
    }
    if stage == Stage::Pixel && !function.live_pixel_exec {
        return Err(Error::PixelExec);
    }
    let lane_slots = if stage == Stage::Pixel {
        Some(lane_slots::plan(function).map_err(Error::LaneSlots)?)
    } else {
        None
    };
    if function.one_lane && lowering != Some(WaveLowering::LaneWave) {
        return Err(Error::Invalid(
            "a function optimised for one-lane waves under another lowering".into(),
        ));
    }
    let invocations = local_size
        .iter()
        .try_fold(1u32, |n, &d| (d != 0).then(|| n.checked_mul(d)).flatten());
    let Some(threads) = invocations.filter(|&n| n <= MAX_WORKGROUP_INVOCATIONS) else {
        return Err(Error::LocalSize);
    };
    let host_local_size = match (mesh, lowering) {
        (Some(shape), _) => shape
            .lowering
            .local_size(function.wave_size)
            .ok_or(Error::LocalSize)?,
        (None, Some(lowering)) if stage == Stage::Compute => {
            if !threads.is_multiple_of(function.wave_size) && !function.partial_waves {
                return Err(Error::PartialWave { threads });
            }
            crate::wave::host_local_size(lowering, function.wave_size, threads)
                .ok_or(Error::LocalSize)?
        }
        _ => [1; 3],
    };
    if stage == Stage::Vertex {
        check_passthrough(function)?;
    }
    check_workgroup_sites(function, threads > function.wave_size)?;
    let buffers = plan.info.buffers.len() as u32;
    let mut bindings = HashMap::default();
    let mut slots = HashMap::default();
    for usage in plan.resource_uses() {
        if usage.operand == ResourceOperand::Resource {
            match usage.binding {
                ResourceBinding::FlattenedSlot(slot) => {
                    slots.insert((usage.pc, usage.component), slot);
                }
                ResourceBinding::Buffer(i) => {
                    bindings.insert(usage.pc, i);
                }
                _ => {
                    bindings.entry(usage.pc).or_insert(u32::MAX);
                }
            }
        }
    }
    let mut user_data_words = 0;
    let mut params = 0;
    let mut targets = 0;
    let mut barycentric = false;
    let mut exports_done = false;
    let mut exports_valid_mask = false;
    for &block in &function.order {
        for &v in &function.block(block).insts {
            match function.op(v) {
                Op::UserData(i) => user_data_words = user_data_words.max(i + 1),
                Op::Export(e) => match stage {
                    Stage::Vertex if e.target == 12 => exports_done |= e.done,
                    // The passthrough primitive, which emits nothing.
                    Stage::Vertex if e.target == PRIM_TARGET => {}
                    Stage::Vertex => params |= 1 << (e.target - 32),
                    Stage::Geometry if (32..64).contains(&e.target) => {
                        params |= 1 << (e.target - 32)
                    }
                    Stage::Pixel => {
                        if e.target < 8 {
                            targets |= 1 << e.target;
                        }
                        exports_done |= e.done;
                        exports_valid_mask |= e.valid_mask;
                    }
                    _ => {}
                },
                Op::InterpParam { attr, .. } => {
                    params |= 1 << attr;
                    barycentric = true;
                }
                Op::SystemValue(SystemValue::Barycentric(_)) => barycentric = true,
                _ => {}
            }
        }
    }
    if stage == Stage::Vertex && !exports_done {
        return Err(Error::Invalid(
            "vertex shader has no DONE POS0 export".into(),
        ));
    }
    if stage == Stage::Pixel && !(exports_done && exports_valid_mask) {
        return Err(Error::Invalid(
            "pixel shader requires DONE and VM exports".into(),
        ));
    }
    let interface = Interface {
        stage,
        wave_size: function.wave_size,
        wave_lowering: lowering,
        local_size,
        host_local_size,
        params,
        targets,
        barycentric,
        pixel_builtin_components: 0,
        user_data_words,
        buffers,
        int64: false,
        shuffle: false,
        float32: false,
        denorm_preserve32: false,
        table_words: 0,
        lds_bytes: 0,
        mesh: mesh.map(|shape| MeshInterface {
            shape,
            max_threads: shape.lowering.max_threads(function.wave_size),
            launch_binding: FIRST_BUFFER_BINDING + buffers,
            layout: LaunchLayout {
                wave_size: function.wave_size,
                waves: shape.lowering.waves,
            },
        }),
    };
    let mut emitter = Emitter::new(function, interface, bindings, slots);
    emitter.lds_words = lds_bytes / 4;
    emitter.lane_slots = lane_slots;
    if lowering == Some(WaveLowering::Paired) {
        emitter.lanes_per_host = 2;
        // Memory writes and mesh exports write each lane's own result or
        // address. Emit them per slot even when all operands are uniform.
        emitter.varying = crate::opt::uniform::uniform_values(function)
            .into_iter()
            .zip(&function.values)
            .map(|(uniform, data)| !uniform || per_lane_write(data.op))
            .collect();
        emitter.second = vec![0; function.values.len()];
    }
    emitter.run()
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum TypeKey {
    Void,
    Data(Type),
    /// `{T, T}`, the result of the extended arithmetic instructions.
    Pair(Type),
    Words,
    Buffer,
    /// `element[n]`: the LDS array and the per-vertex inputs.
    Array(Type, u32),
    Pointer(u32, u32),
    Function,
}

/// Builtin input values, loaded once in the entry block.
struct Builtins {
    /// The host lane, `SubgroupLocalInvocationId`.
    lane: u32,
    /// The guest lane of each slot: the host lane, and for `Paired` the host
    /// lane + 32 in slot 1.
    lanes: [u32; 2],
    /// Graphics: the lanes the host launched in this subgroup, as a `u32x2`
    /// mask. Compute launches every lane.
    launched: Option<u32>,
    /// Those of a compute module.
    compute: Option<ComputeBuiltins>,
}

/// The guest's launch values, derived from the subgroup built-ins (see
/// [`emit_compute_lowered`]); 0 in an absent lane.
struct ComputeBuiltins {
    /// Per slot, as the slot's guest lane sees them.
    local_id: [u32; 2],
    workgroup_id: u32,
    global_id: [u32; 2],
    local_index: [u32; 2],
    /// The guest wave: `SubgroupId`.
    wave: u32,
    /// Per slot: whether the lane holds a thread (a bool).
    present: [u32; 2],
}

struct Emitter<'f> {
    f: &'f Function,
    interface: Interface,
    bindings: HashMap<u32, u32>,
    /// Flattened-table slot of each host-performed scalar load, by
    /// `(pc, dword)`.
    slots: HashMap<(u32, u32), u32>,
    next: u32,
    labels: u32,
    capabilities: BTreeSet<u32>,
    decorations: Vec<u32>,
    globals: Vec<u32>,
    body: Vec<u32>,
    types: HashMap<TypeKey, u32>,
    constants: HashMap<(Type, u64), u32>,
    emitted: HashSet<Value>,
    variables: Vec<u32>,
    glsl: u32,
    control: u32,
    buffers: Vec<u32>,
    status: u32,
    /// This invocation's loop iterations so far.
    iterations: u32,
    /// Words of LDS the dispatch allocated, and the workgroup array that
    /// holds them once an access declares it.
    lds_words: u32,
    lds: Option<u32>,
    builtins: Option<Builtins>,
    current: u32,
    end_labels: Vec<u32>,
    /// Word positions of phi parent labels, patched with the predecessor's
    /// last label once every block is emitted.
    phi_parents: Vec<(usize, u32)>,
    /// Builtin input variables, by builtin.
    inputs: HashMap<u32, u32>,
    /// Export output variables, by export target.
    outputs: HashMap<u8, u32>,
    /// Per export target, a bool variable: whether an export with EXEC set
    /// wrote it (ordered, so modules are deterministic).
    written: BTreeMap<u8, u32>,
    /// Per-vertex attribute input variables, by attribute.
    vertices: HashMap<u8, u32>,
    /// Whether the last position (vertex) or pixel export sent DONE.
    export_done: u32,
    /// Pixel: whether any export sent VM.
    valid_mask_written: u32,
    /// Pixel: whether the last VM export had EXEC set.
    alive: u32,
    /// Guest lanes per invocation: 2 for `Paired`, else 1.
    lanes_per_host: usize,
    /// The slot being emitted.
    slot: usize,
    /// `Paired`: per value, whether it varies between lanes
    /// (`opt::uniform`); such values are emitted once per slot.
    varying: Vec<bool>,
    /// `Paired`: slot 1's id of each varying value (0 until first used);
    /// slot 0 keeps `1 + v.0`.
    second: Vec<u32>,
    /// Pixel: the private slot of each LDS access, and each slot's
    /// function variable once the prologue declares it.
    lane_slots: Option<lane_slots::LaneSlots>,
    slot_variables: Vec<u32>,
    /// A mesh module's own variables ([`emit_mesh`]).
    mesh: Option<mesh::MeshState>,
}

impl<'f> Emitter<'f> {
    fn new(
        f: &'f Function,
        interface: Interface,
        bindings: HashMap<u32, u32>,
        slots: HashMap<(u32, u32), u32>,
    ) -> Self {
        let values = f.values.len() as u32;
        Emitter {
            f,
            interface,
            bindings,
            slots,
            next: 1 + values + f.blocks.len() as u32,
            labels: 1 + values,
            capabilities: BTreeSet::from([capability::SHADER]),
            decorations: Vec::new(),
            globals: Vec::new(),
            body: Vec::new(),
            types: HashMap::default(),
            constants: HashMap::default(),
            emitted: HashSet::default(),
            variables: Vec::new(),
            glsl: 0,
            control: 0,
            buffers: Vec::new(),
            status: 0,
            iterations: 0,
            lds_words: 0,
            lds: None,
            builtins: None,
            current: 0,
            end_labels: vec![0; f.blocks.len()],
            phi_parents: Vec::new(),
            inputs: HashMap::default(),
            outputs: HashMap::default(),
            written: BTreeMap::new(),
            vertices: HashMap::default(),
            export_done: 0,
            valid_mask_written: 0,
            alive: 0,
            lanes_per_host: 1,
            slot: 0,
            varying: Vec::new(),
            second: Vec::new(),
            lane_slots: None,
            slot_variables: Vec::new(),
            mesh: None,
        }
    }

    /// A new id. Past [`words::MAX_ID_BOUND`] `run` rejects the module.
    fn fresh(&mut self) -> u32 {
        let id = self.next;
        self.next = self.next.saturating_add(1);
        id
    }

    fn label(&self, block: crate::ssa::Block) -> u32 {
        self.labels + block.0
    }

    // ---- types and constants ----

    fn type_key(&mut self, key: TypeKey) -> Result<u32, Error> {
        if let Some(&id) = self.types.get(&key) {
            return Ok(id);
        }
        let operands = match key {
            TypeKey::Void => vec![],
            TypeKey::Data(t) => return self.data_type(t),
            TypeKey::Pair(t) => {
                let t = self.ty(t)?;
                vec![t, t]
            }
            TypeKey::Words => vec![self.ty(Type::U32)?],
            TypeKey::Array(element, n) => vec![self.ty(element)?, self.u32(n)?],
            TypeKey::Buffer => vec![self.type_key(TypeKey::Words)?],
            TypeKey::Pointer(class, pointee) => vec![class, pointee],
            TypeKey::Function => vec![self.type_key(TypeKey::Void)?],
        };
        let id = self.fresh();
        let opcode = match key {
            TypeKey::Void => op::TYPE_VOID,
            TypeKey::Pair(_) | TypeKey::Buffer => op::TYPE_STRUCT,
            TypeKey::Words => op::TYPE_RUNTIME_ARRAY,
            TypeKey::Array(..) => op::TYPE_ARRAY,
            TypeKey::Pointer(..) => op::TYPE_POINTER,
            TypeKey::Function => op::TYPE_FUNCTION,
            TypeKey::Data(_) => unreachable!(),
        };
        let mut words = vec![id];
        words.extend(operands);
        inst(&mut self.globals, opcode, &words);
        match key {
            TypeKey::Words => inst(
                &mut self.decorations,
                op::DECORATE,
                &[id, decoration::ARRAY_STRIDE, 4],
            ),
            TypeKey::Buffer => {
                inst(
                    &mut self.decorations,
                    op::DECORATE,
                    &[id, decoration::BLOCK],
                );
                inst(
                    &mut self.decorations,
                    op::MEMBER_DECORATE,
                    &[id, 0, decoration::OFFSET, 0],
                );
            }
            _ => {}
        }
        self.types.insert(key, id);
        Ok(id)
    }

    fn data_type(&mut self, t: Type) -> Result<u32, Error> {
        let key = TypeKey::Data(t);
        if let Some(&id) = self.types.get(&key) {
            return Ok(id);
        }
        let operands = match t {
            Type::Void => return self.type_key(TypeKey::Void),
            Type::Scalar(Scalar::Bool) => (op::TYPE_BOOL, vec![]),
            // 16-bit integers would need `shaderInt16` and, in lane reads,
            // extended subgroup types; no supported program uses them.
            Type::Scalar(s @ (Scalar::U32 | Scalar::U64)) => {
                if s == Scalar::U64 {
                    self.capabilities.insert(capability::INT64);
                    self.interface.int64 = true;
                }
                (op::TYPE_INT, vec![s.bits(), 0])
            }
            Type::Vector(s @ (Scalar::Bool | Scalar::U32 | Scalar::U64 | Scalar::F32), n) => {
                let component = self.ty(Type::Scalar(s))?;
                (op::TYPE_VECTOR, vec![component, u32::from(n)])
            }
            Type::Scalar(Scalar::F32) => {
                self.capabilities.extend([
                    capability::ROUNDING_MODE_RTE,
                    capability::SIGNED_ZERO_INF_NAN_PRESERVE,
                ]);
                self.interface.float32 = true;
                (op::TYPE_FLOAT, vec![32])
            }
            _ => return Err(Error::UnsupportedType(t)),
        };
        let id = self.fresh();
        let mut words = vec![id];
        words.extend(operands.1);
        inst(&mut self.globals, operands.0, &words);
        self.types.insert(key, id);
        Ok(id)
    }

    fn ty(&mut self, t: Type) -> Result<u32, Error> {
        self.data_type(t)
    }

    fn pointer(&mut self, class: u32, pointee: u32) -> Result<u32, Error> {
        self.type_key(TypeKey::Pointer(class, pointee))
    }

    /// A scalar constant made by the emitter itself.
    fn constant(&mut self, t: Type, bits: u64) -> Result<u32, Error> {
        if let Some(&id) = self.constants.get(&(t, bits)) {
            return Ok(id);
        }
        let id = self.fresh();
        self.define_constant(id, t, bits)?;
        self.constants.insert((t, bits), id);
        Ok(id)
    }

    fn u32(&mut self, x: u32) -> Result<u32, Error> {
        self.constant(Type::U32, u64::from(x))
    }

    fn define_constant(&mut self, id: u32, t: Type, bits: u64) -> Result<(), Error> {
        let type_id = self.ty(t)?;
        match t {
            Type::Scalar(Scalar::Bool) => {
                let opcode = if bits != 0 {
                    op::CONSTANT_TRUE
                } else {
                    op::CONSTANT_FALSE
                };
                inst(&mut self.globals, opcode, &[type_id, id]);
            }
            Type::Scalar(Scalar::U32 | Scalar::F32) => {
                inst(&mut self.globals, op::CONSTANT, &[type_id, id, bits as u32]);
            }
            Type::Scalar(Scalar::U64) => inst(
                &mut self.globals,
                op::CONSTANT,
                &[type_id, id, bits as u32, (bits >> 32) as u32],
            ),
            _ => return Err(Error::UnsupportedType(t)),
        }
        Ok(())
    }

    /// Whether `v` is emitted once per slot (`Paired` only).
    fn is_varying(&self, v: Value) -> bool {
        self.lanes_per_host == 2 && self.varying[v.index()]
    }

    /// The id `v` has in slot `slot`.
    fn slot_id(&mut self, v: Value, slot: usize) -> u32 {
        if slot == 0 || !self.is_varying(v) {
            return 1 + v.0;
        }
        if self.second[v.index()] == 0 {
            self.second[v.index()] = self.fresh();
        }
        self.second[v.index()]
    }

    /// The id the value `v` defines in the slot being emitted.
    fn def_id(&mut self, v: Value) -> u32 {
        self.slot_id(v, self.slot)
    }

    /// The id of an operand in the slot being emitted.
    fn arg(&mut self, v: Value) -> Result<u32, Error> {
        self.slot_arg(v, self.slot)
    }

    /// The id of an operand in slot `slot`, defining it first if it is a
    /// constant or undef (shared by the slots).
    fn slot_arg(&mut self, v: Value, slot: usize) -> Result<u32, Error> {
        let data = self.f.value(v);
        if let (None, Op::Const(bits)) = (data.block, data.op) {
            // Shared with the emitter's own constants.
            return self.constant(data.ty, bits);
        }
        if data.block.is_none() && self.emitted.insert(v) {
            match data.op {
                // The interpreter reads undefined values as zero.
                Op::Undef => {
                    let t = self.ty(data.ty)?;
                    inst(&mut self.globals, op::CONSTANT_NULL, &[t, 1 + v.0]);
                }
                other => {
                    return Err(Error::Unsupported {
                        value: v.0,
                        op: other.name(),
                    });
                }
            }
        }
        Ok(self.slot_id(v, slot))
    }

    // ---- instruction helpers ----

    fn emit(&mut self, opcode: u16, t: Type, operands: &[u32]) -> Result<u32, Error> {
        let type_id = self.ty(t)?;
        let id = self.fresh();
        self.emit_to(opcode, type_id, id, operands);
        Ok(id)
    }

    fn emit_to(&mut self, opcode: u16, type_id: u32, id: u32, operands: &[u32]) {
        let mut words = Vec::with_capacity(operands.len() + 2);
        words.push(type_id);
        words.push(id);
        words.extend_from_slice(operands);
        inst(&mut self.body, opcode, &words);
    }

    fn and(&mut self, a: u32, b: u32) -> Result<u32, Error> {
        self.emit(op::LOGICAL_AND, Type::BOOL, &[a, b])
    }

    fn select(&mut self, t: Type, c: u32, a: u32, b: u32) -> Result<u32, Error> {
        self.emit(op::SELECT, t, &[c, a, b])
    }

    fn icmp(&mut self, opcode: u16, a: u32, b: u32) -> Result<u32, Error> {
        self.emit(opcode, Type::BOOL, &[a, b])
    }

    fn iop(&mut self, opcode: u16, a: u32, b: u32) -> Result<u32, Error> {
        self.emit(opcode, Type::U32, &[a, b])
    }

    fn iop_imm(&mut self, opcode: u16, a: u32, b: u32) -> Result<u32, Error> {
        let b = self.u32(b)?;
        self.iop(opcode, a, b)
    }

    /// Bits `offset..offset + count` of the u32 `x`.
    fn field(&mut self, x: u32, offset: u32, count: u32) -> Result<u32, Error> {
        let offset = self.u32(offset)?;
        let count = self.u32(count)?;
        self.emit(op::BIT_FIELD_U_EXTRACT, Type::U32, &[x, offset, count])
    }

    fn extract(&mut self, t: Type, composite: u32, index: u32) -> Result<u32, Error> {
        self.emit(op::COMPOSITE_EXTRACT, t, &[composite, index])
    }

    /// Starts a new block and makes it current.
    fn start_block(&mut self, label: u32) {
        inst(&mut self.body, op::LABEL, &[label]);
        self.current = label;
    }

    /// Runs `body` only where `condition` holds, as its own selection
    /// construct, leaving a new block current.
    fn guarded(
        &mut self,
        condition: u32,
        body: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let then_label = self.fresh();
        let merge = self.fresh();
        inst(
            &mut self.body,
            op::SELECTION_MERGE,
            &[merge, words::CONTROL_NONE],
        );
        inst(
            &mut self.body,
            op::BRANCH_CONDITIONAL,
            &[condition, then_label, merge],
        );
        self.start_block(then_label);
        body(self)?;
        inst(&mut self.body, op::BRANCH, &[merge]);
        self.start_block(merge);
        Ok(())
    }

    /// ORs `bit` into this invocation's status where `condition` holds.
    fn flag(&mut self, condition: u32, bit: u32) -> Result<(), Error> {
        let u32_type = self.ty(Type::U32)?;
        let old = self.fresh();
        self.emit_to(op::LOAD, u32_type, old, &[self.status]);
        let bit = self.u32(bit)?;
        let zero = self.u32(0)?;
        let add = self.select(Type::U32, condition, bit, zero)?;
        let new = self.iop(op::BITWISE_OR, old, add)?;
        inst(&mut self.body, op::STORE, &[self.status, new]);
        Ok(())
    }

    /// A pointer to word `index` of the storage buffer `variable`.
    fn word_pointer(&mut self, variable: u32, index: u32) -> Result<u32, Error> {
        let u32_type = self.ty(Type::U32)?;
        let pointer = self.pointer(storage::STORAGE_BUFFER, u32_type)?;
        let zero = self.u32(0)?;
        let id = self.fresh();
        self.emit_to(op::ACCESS_CHAIN, pointer, id, &[variable, zero, index]);
        Ok(id)
    }

    fn load_word(&mut self, variable: u32, index: u32) -> Result<u32, Error> {
        let pointer = self.word_pointer(variable, index)?;
        let u32_type = self.ty(Type::U32)?;
        let id = self.fresh();
        self.emit_to(op::LOAD, u32_type, id, &[pointer]);
        Ok(id)
    }

    fn control_word(&mut self, word: u32) -> Result<u32, Error> {
        let index = self.u32(word)?;
        self.load_word(self.control, index)
    }

    /// Whether lane `lane` of a `u32x2` lane mask is set.
    fn mask_bit(&mut self, mask: u32, lane: u32) -> Result<u32, Error> {
        let lo = self.extract(Type::U32, mask, 0)?;
        let hi = self.extract(Type::U32, mask, 1)?;
        let thirty_two = self.u32(32)?;
        let low = self.icmp(op::U_LESS_THAN, lane, thirty_two)?;
        let word = self.select(Type::U32, low, lo, hi)?;
        let shift = self.iop_imm(op::BITWISE_AND, lane, 31)?;
        let shifted = self.iop(op::SHIFT_RIGHT_LOGICAL, word, shift)?;
        let bit = self.iop_imm(op::BITWISE_AND, shifted, 1)?;
        let zero = self.u32(0)?;
        self.icmp(op::I_NOT_EQUAL, bit, zero)
    }

    // ---- module structure ----

    fn variable(&mut self, class: u32, pointee: u32) -> Result<u32, Error> {
        let pointer = self.pointer(class, pointee)?;
        let id = self.fresh();
        inst(&mut self.globals, op::VARIABLE, &[pointer, id, class]);
        self.variables.push(id);
        Ok(id)
    }

    fn storage_buffer(&mut self, binding: u32, aliased: bool) -> Result<u32, Error> {
        let block = self.type_key(TypeKey::Buffer)?;
        let id = self.variable(storage::STORAGE_BUFFER, block)?;
        inst(
            &mut self.decorations,
            op::DECORATE,
            &[
                id,
                decoration::DESCRIPTOR_SET,
                self.interface.descriptor_set(),
            ],
        );
        inst(
            &mut self.decorations,
            op::DECORATE,
            &[id, decoration::BINDING, binding],
        );
        if aliased {
            inst(
                &mut self.decorations,
                op::DECORATE,
                &[id, decoration::ALIASED],
            );
        }
        Ok(id)
    }

    /// Loads a builtin input, declaring it on its first use.
    fn builtin(&mut self, which: u32, t: Type) -> Result<u32, Error> {
        let type_id = self.ty(t)?;
        let variable = match self.inputs.get(&which) {
            Some(&variable) => variable,
            None => {
                let variable = self.variable(storage::INPUT, type_id)?;
                self.decorate(variable, &[decoration::BUILT_IN, which]);
                if self.interface.stage == Stage::Pixel {
                    self.interface.pixel_builtin_components += t.components();
                    // Vulkan requires integer fragment inputs to be flat.
                    if t.is_int() {
                        self.decorate(variable, &[decoration::FLAT]);
                    }
                }
                self.inputs.insert(which, variable);
                variable
            }
        };
        let id = self.fresh();
        self.emit_to(op::LOAD, type_id, id, &[variable]);
        Ok(id)
    }

    fn decorate(&mut self, id: u32, operands: &[u32]) {
        let mut words_ = vec![id];
        words_.extend(operands);
        inst(&mut self.decorations, op::DECORATE, &words_);
    }

    /// Whether this pixel invocation is a helper: the `HelperInvocation`
    /// built-in, Volatile, as SPIR-V 1.6 requires of it in a module that can
    /// demote. Every read is before the module's demotion.
    fn helper_invocation(&mut self) -> Result<u32, Error> {
        let fresh = !self.inputs.contains_key(&builtin::HELPER_INVOCATION);
        let helper = self.builtin(builtin::HELPER_INVOCATION, Type::BOOL)?;
        if fresh {
            let variable = self.inputs[&builtin::HELPER_INVOCATION];
            self.decorate(variable, &[decoration::VOLATILE]);
        }
        Ok(helper)
    }

    /// A vertex or pixel system value as u32 bits (see `stage_supports`).
    fn graphics_system_value(&mut self, s: SystemValue) -> Result<u32, Error> {
        let (which, vector, component) = match s {
            SystemValue::VertexIndex => return self.builtin(builtin::VERTEX_INDEX, Type::U32),
            SystemValue::InstanceIndex => {
                return self.builtin(builtin::INSTANCE_INDEX, Type::U32);
            }
            SystemValue::FragCoord(c) => (builtin::FRAG_COORD, Type::F32X4, c),
            // The initial EXEC reads it in the entry block.
            SystemValue::HelperInvocation => {
                let helper = self.helper_invocation()?;
                let one = self.u32(1)?;
                let zero = self.u32(0)?;
                return self.select(Type::U32, helper, one, zero);
            }
            // The guest's i and j weight vertices 1 and 2 (`InterpParam`).
            SystemValue::Barycentric(n) => {
                self.capabilities
                    .insert(capability::FRAGMENT_BARYCENTRIC_KHR);
                let which = if n < 2 {
                    builtin::BARY_COORD_KHR
                } else {
                    builtin::BARY_COORD_NO_PERSP_KHR
                };
                (which, Type::Vector(Scalar::F32, 3), 1 + (n & 1))
            }
            _ => unreachable!("stage_supports admits these graphics values only"),
        };
        let all = self.builtin(which, vector)?;
        let value = self.extract(Type::F32, all, component.into())?;
        self.emit(op::BITCAST, Type::U32, &[value])
    }

    /// `InterpParam`: from attribute `attr`'s per-vertex input, vertex 0's
    /// `chan`, or vertex 1's or 2's less vertex 0's in f32.
    fn interp_param(
        &mut self,
        id: u32,
        attr: u8,
        chan: u8,
        param: InterpParam,
    ) -> Result<(), Error> {
        let array_type = self.type_key(TypeKey::Array(Type::U32X4, 3))?;
        let variable = match self.vertices.get(&attr) {
            Some(&variable) => variable,
            None => {
                self.capabilities
                    .insert(capability::FRAGMENT_BARYCENTRIC_KHR);
                let variable = self.variable(storage::INPUT, array_type)?;
                self.decorate(variable, &[decoration::LOCATION, attr.into()]);
                self.decorate(variable, &[decoration::PER_VERTEX_KHR]);
                self.vertices.insert(attr, variable);
                variable
            }
        };
        let u32_type = self.ty(Type::U32)?;
        let pointer_type = self.pointer(storage::INPUT, u32_type)?;
        // Vertex k's channel, through an access chain to it alone.
        let vertex = |e: &mut Self, k: u32| -> Result<u32, Error> {
            let index = e.u32(k)?;
            let component = e.u32(chan.into())?;
            let pointer = e.fresh();
            e.emit_to(
                op::ACCESS_CHAIN,
                pointer_type,
                pointer,
                &[variable, index, component],
            );
            let id = e.fresh();
            e.emit_to(op::LOAD, u32_type, id, &[pointer]);
            Ok(id)
        };
        let first = vertex(self, 0)?;
        let bits = match param {
            InterpParam::P0 => first,
            InterpParam::P10 | InterpParam::P20 => {
                let other = vertex(self, if param == InterpParam::P10 { 1 } else { 2 })?;
                self.float_arithmetic_bits(Op::FSub, other, first)?
            }
            _ => unreachable!("stage_supports admits f32 parameters only"),
        };
        let type_id = self.ty(Type::F32)?;
        self.emit_to(op::BITCAST, type_id, id, &[bits]);
        Ok(())
    }

    /// The output variable of export target `target`: the position (pos0,
    /// f32x4) or a `u32x4` at the param's or color target's location.
    fn output(&mut self, target: u8) -> Result<(u32, Type), Error> {
        let t = if target == 12 {
            Type::F32X4
        } else {
            Type::U32X4
        };
        if let Some(&variable) = self.outputs.get(&target) {
            return Ok((variable, t));
        }
        let type_id = self.ty(t)?;
        let variable = self.variable(storage::OUTPUT, type_id)?;
        match target {
            12 => self.decorate(variable, &[decoration::BUILT_IN, builtin::POSITION]),
            32.. => self.decorate(variable, &[decoration::LOCATION, u32::from(target - 32)]),
            _ => self.decorate(variable, &[decoration::LOCATION, target.into()]),
        }
        self.outputs.insert(target, variable);
        Ok((variable, t))
    }

    /// `Export` `(x, y, z, w, exec)` of all four components (`stage_supports`):
    /// lanes with EXEC set write them and mark the target written; a pixel's
    /// last VM export decides whether it is written at all (see `exit`).
    /// The null target writes nothing.
    fn export(&mut self, attr: ExportAttr, args: &[u32]) -> Result<(), Error> {
        let exec = args[4];
        if attr.target != 9 {
            let written = self.written[&attr.target];
            let true_id = self.constant(Type::BOOL, 1)?;
            let (variable, t) = self.output(attr.target)?;
            let component = t.scalar().map(Type::Scalar).expect("a vector output");
            let component_type = self.ty(component)?;
            let pointer_type = self.pointer(storage::OUTPUT, component_type)?;
            self.guarded(exec, |e| {
                for (c, &value) in args[..4].iter().enumerate() {
                    if attr.enable & (1 << c) == 0 {
                        continue;
                    }
                    let index = e.u32(c as u32)?;
                    let pointer = e.fresh();
                    e.emit_to(op::ACCESS_CHAIN, pointer_type, pointer, &[variable, index]);
                    let value = if component == Type::F32 {
                        e.emit(op::BITCAST, Type::F32, &[value])?
                    } else {
                        value
                    };
                    inst(&mut e.body, op::STORE, &[pointer, value]);
                }
                inst(&mut e.body, op::STORE, &[written, true_id]);
                Ok(())
            })?;
        }
        if self.interface.stage == Stage::Pixel || attr.target == 12 {
            let done = self.constant(Type::BOOL, u64::from(attr.done))?;
            inst(&mut self.body, op::STORE, &[self.export_done, done]);
        }
        if self.interface.stage == Stage::Pixel && attr.valid_mask {
            let true_id = self.constant(Type::BOOL, 1)?;
            inst(
                &mut self.body,
                op::STORE,
                &[self.valid_mask_written, true_id],
            );
            inst(&mut self.body, op::STORE, &[self.alive, exec]);
        }
        Ok(())
    }

    /// The function's own entry block: the status variable, builtin loads and
    /// the wave layout check.
    fn prologue(&mut self) -> Result<(), Error> {
        let entry = self.fresh();
        self.start_block(entry);
        let u32_type = self.ty(Type::U32)?;
        let status_pointer = self.pointer(storage::FUNCTION, u32_type)?;
        let zero = self.u32(0)?;
        // A mesh module's status is private: `main` flushes it after the
        // guest function returns.
        if self.mesh.is_none() {
            self.status = self.fresh();
            inst(
                &mut self.body,
                op::VARIABLE,
                &[status_pointer, self.status, storage::FUNCTION, zero],
            );
        }
        self.iterations = self.fresh();
        inst(
            &mut self.body,
            op::VARIABLE,
            &[status_pointer, self.iterations, storage::FUNCTION, zero],
        );
        if matches!(self.interface.stage, Stage::Vertex | Stage::Pixel) {
            let bool_type = self.ty(Type::BOOL)?;
            let pointer = self.pointer(storage::FUNCTION, bool_type)?;
            let false_id = self.constant(Type::BOOL, 0)?;
            let flag = |e: &mut Self| {
                let id = e.fresh();
                inst(
                    &mut e.body,
                    op::VARIABLE,
                    &[pointer, id, storage::FUNCTION, false_id],
                );
                id
            };
            self.export_done = flag(self);
            if self.interface.stage == Stage::Pixel {
                self.valid_mask_written = flag(self);
                self.alive = flag(self);
                // Each LDS key's dword of this lane, zero as the
                // interpreter's LDS starts.
                let keys = self.lane_slots.as_ref().map_or(0, |s| s.keys.len());
                let slot_pointer = self.pointer(storage::FUNCTION, u32_type)?;
                for _ in 0..keys {
                    let id = self.fresh();
                    inst(
                        &mut self.body,
                        op::VARIABLE,
                        &[slot_pointer, id, storage::FUNCTION, zero],
                    );
                    self.slot_variables.push(id);
                }
            }
            let f = self.f;
            for &block in &f.order {
                for &v in &f.block(block).insts {
                    if let Op::Export(e) = f.op(v)
                        && e.target != 9
                        && e.target != PRIM_TARGET
                        && !self.written.contains_key(&e.target)
                    {
                        let id = flag(self);
                        self.written.insert(e.target, id);
                    }
                }
            }
        }
        if self.quad_wave() {
            // Each quad is a guest wave whose lanes 0-3 are its four
            // invocations, in the guest's order; RequireFullQuadsKHR launches
            // all four, so lanes 4 and up are the absent ones. Nothing about
            // the host subgroup is checked.
            self.capabilities.insert(capability::GROUP_NON_UNIFORM);
            self.capabilities.insert(capability::GROUP_NON_UNIFORM_QUAD);
            self.capabilities.insert(capability::QUAD_CONTROL_KHR);
            let host = self.builtin(builtin::SUBGROUP_LOCAL_INVOCATION_ID, Type::U32)?;
            let lane = self.iop_imm(op::BITWISE_AND, host, 3)?;
            let quad = self.u32(0xF)?;
            let zero = self.u32(0)?;
            let launched = self.emit(op::COMPOSITE_CONSTRUCT, Type::U32X2, &[quad, zero])?;
            self.builtins = Some(Builtins {
                lane,
                lanes: [lane, lane],
                launched: Some(launched),
                compute: None,
            });
            let first = self.label(self.f.entry);
            inst(&mut self.body, op::BRANCH, &[first]);
            return Ok(());
        }
        if self.lane_wave() {
            // Lane 0 of a one-lane wave: nothing to check, and no subgroup
            // operation in the module.
            let lane = self.u32(0)?;
            let one = self.u32(1)?;
            let launched = self.emit(op::COMPOSITE_CONSTRUCT, Type::U32X2, &[one, lane])?;
            self.builtins = Some(Builtins {
                lane,
                lanes: [lane, lane],
                launched: Some(launched),
                compute: None,
            });
            let first = self.label(self.f.entry);
            inst(&mut self.body, op::BRANCH, &[first]);
            return Ok(());
        }
        self.capabilities.insert(capability::GROUP_NON_UNIFORM);
        let lane = self.builtin(builtin::SUBGROUP_LOCAL_INVOCATION_ID, Type::U32)?;
        let size = self.builtin(builtin::SUBGROUP_SIZE, Type::U32)?;
        // Compute: graphics modules returned above.
        let lowering = self
            .interface
            .wave_lowering
            .ok_or(Error::Stage(self.interface.stage))?;
        let bad = if self.mesh.is_some() {
            // A mesh invocation's slots are its guest threads, whose count
            // and launch inputs come from this workgroup's record.
            let launch = self.mesh_launch()?;
            let workgroup_id = self.builtin(builtin::WORKGROUP_ID, Type::U32X3)?;
            let zero = self.u32(0)?;
            let none = self.emit(op::COMPOSITE_CONSTRUCT, Type::U32X3, &[zero, zero, zero])?;
            let upper = if self.lanes_per_host == 2 {
                self.iop_imm(op::I_ADD, lane, 32)?
            } else {
                lane
            };
            self.builtins = Some(Builtins {
                lane,
                lanes: [lane, upper],
                launched: None,
                compute: Some(ComputeBuiltins {
                    local_id: [none; 2],
                    workgroup_id,
                    global_id: [none; 2],
                    local_index: launch.thread,
                    wave: launch.wave,
                    present: launch.present,
                }),
            });
            let subgroup = lowering
                .required_subgroup()
                .ok_or(Error::WaveLowering(lowering))?;
            let subgroup = self.u32(subgroup)?;
            self.icmp(op::I_NOT_EQUAL, size, subgroup)?
        } else {
            // Full subgroups of the required size S, with X = S and
            // ceil(T / W) of them, so the pair (SubgroupId,
            // SubgroupLocalInvocationId) is a dense index of the
            // workgroup's invocations: guest thread f = W * wave + lane,
            // and for `Paired` also lane + 32. A conforming driver never
            // sets the bit.
            let wave = self.builtin(builtin::SUBGROUP_ID, Type::U32)?;
            let workgroup_id = self.builtin(builtin::WORKGROUP_ID, Type::U32X3)?;
            let upper = if self.lanes_per_host == 2 {
                self.iop_imm(op::I_ADD, lane, 32)?
            } else {
                lane
            };
            let lanes = [lane, upper];
            let compute = self.guest_launch(lanes, wave, workgroup_id)?;
            self.builtins = Some(Builtins {
                lane,
                lanes,
                launched: None,
                compute: Some(compute),
            });
            let subgroup = lowering
                .required_subgroup()
                .ok_or(Error::WaveLowering(lowering))?;
            let subgroup = self.u32(subgroup)?;
            self.icmp(op::I_NOT_EQUAL, size, subgroup)?
        };
        self.flag(bad, status::WAVE_LAYOUT)?;
        let first = self.label(self.f.entry);
        inst(&mut self.body, op::BRANCH, &[first]);
        Ok(())
    }

    /// The guest launch values of the compute lanes `lanes` (one per slot) of
    /// guest wave `wave` (see [`emit_compute_lowered`]).
    fn guest_launch(
        &mut self,
        lanes: [u32; 2],
        wave: u32,
        workgroup_id: u32,
    ) -> Result<ComputeBuiltins, Error> {
        let base = self.iop_imm(op::I_MUL, wave, self.interface.wave_size)?;
        let mut slots = [(); 2].map(|_| None);
        for (s, &lane) in lanes.iter().enumerate().take(self.lanes_per_host) {
            slots[s] = Some(self.slot_launch(base, lane, workgroup_id)?);
        }
        let [first, second] = slots;
        let first = first.expect("every module has slot 0");
        let second = second.unwrap_or(first);
        Ok(ComputeBuiltins {
            local_id: [first.0, second.0],
            workgroup_id,
            global_id: [first.1, second.1],
            local_index: [first.2, second.2],
            wave,
            present: [first.3, second.3],
        })
    }

    /// The local id, global id, local index and presence of guest lane
    /// `lane` of the wave whose first thread is `base`.
    fn slot_launch(
        &mut self,
        base: u32,
        lane: u32,
        workgroup_id: u32,
    ) -> Result<(u32, u32, u32, u32), Error> {
        let [x, y, z] = self.interface.local_size;
        let threads = x * y * z;
        let wave_size = self.interface.wave_size;
        let thread = self.iop(op::I_ADD, base, lane)?;
        let present = if threads.is_multiple_of(wave_size) {
            self.constant(Type::BOOL, 1)?
        } else {
            let limit = self.u32(threads)?;
            self.icmp(op::U_LESS_THAN, thread, limit)?
        };
        let zero = self.u32(0)?;
        // Launch values of an absent lane are 0 (docs/WAVE_LOWERING.md).
        let launch = |e: &mut Self, value: u32| e.select(Type::U32, present, value, zero);
        let id_x = self.iop_imm(op::U_MOD, thread, x)?;
        let row = self.iop_imm(op::U_DIV, thread, x)?;
        let id_y = self.iop_imm(op::U_MOD, row, y)?;
        let id_z = self.iop_imm(op::U_DIV, thread, x * y)?;
        let mut local = [0; 3];
        let mut global = [0; 3];
        for (c, id) in [id_x, id_y, id_z].into_iter().enumerate() {
            local[c] = launch(self, id)?;
            let group = self.extract(Type::U32, workgroup_id, c as u32)?;
            let first = self.iop_imm(op::I_MUL, group, self.interface.local_size[c])?;
            let id = self.iop(op::I_ADD, first, id)?;
            global[c] = launch(self, id)?;
        }
        let local_id = self.emit(op::COMPOSITE_CONSTRUCT, Type::U32X3, &local)?;
        let global_id = self.emit(op::COMPOSITE_CONSTRUCT, Type::U32X3, &global)?;
        let local_index = launch(self, thread)?;
        Ok((local_id, global_id, local_index, present))
    }

    /// Compute: the EXEC operand `exec` of a per-lane memory write with
    /// absent lanes removed; an absent lane whose bit is set sets
    /// [`status::ABSENT_ACCESS`]. Pixel: `exec`, and a helper whose bit is
    /// set sets [`status::HELPER_WRITE`]. Other stages, and groups of full
    /// waves: `exec`.
    fn present_exec(&mut self, exec: u32) -> Result<u32, Error> {
        if self.quad_wave() {
            let helper = self.helper_invocation()?;
            let helper_active = self.and(exec, helper)?;
            self.flag(helper_active, status::HELPER_WRITE)?;
            return Ok(exec);
        }
        let Some(compute) = &self.builtins().compute else {
            return Ok(exec);
        };
        let present = compute.present[self.slot];
        let threads: u32 = self.interface.local_size.iter().product();
        // A mesh subgroup's T is known only at run time.
        if self.mesh.is_none() && threads.is_multiple_of(self.interface.wave_size) {
            return Ok(exec);
        }
        let absent = self.emit(op::LOGICAL_NOT, Type::BOOL, &[present])?;
        let absent_active = self.and(exec, absent)?;
        self.flag(absent_active, status::ABSENT_ACCESS)?;
        self.and(exec, present)
    }

    fn ballot(&mut self, condition: u32) -> Result<u32, Error> {
        self.capabilities
            .insert(capability::GROUP_NON_UNIFORM_BALLOT);
        let scope = self.u32(words::SCOPE_SUBGROUP)?;
        let mask = self.emit(
            op::GROUP_NON_UNIFORM_BALLOT,
            Type::U32X4,
            &[scope, condition],
        )?;
        self.emit(op::VECTOR_SHUFFLE, Type::U32X2, &[mask, mask, 0, 1])
    }

    fn run(mut self) -> Result<Module, Error> {
        let import = words::string("GLSL.std.450");
        self.glsl = self.fresh();
        let mut words_ = vec![self.glsl];
        words_.extend(import);
        let mut imports = Vec::new();
        inst(&mut imports, op::EXT_INST_IMPORT, &words_);

        self.control = self.storage_buffer(CONTROL_BINDING, false)?;
        for i in 0..self.interface.buffers {
            let id = self.storage_buffer(FIRST_BUFFER_BINDING + i, true)?;
            self.buffers.push(id);
        }
        if let Some(mesh) = self.interface.mesh {
            self.capabilities.insert(capability::MESH_SHADING_EXT);
            self.mesh_declare(mesh.shape, mesh.launch_binding)?;
        }

        let void = self.type_key(TypeKey::Void)?;
        let function_type = self.type_key(TypeKey::Function)?;
        let main = self.fresh();
        // A mesh module runs the guest program as a function of its own,
        // which every exit returns from, and its epilogue in `main`.
        let guest = if self.mesh.is_some() {
            self.fresh()
        } else {
            main
        };
        inst(
            &mut self.body,
            op::FUNCTION,
            &[void, guest, words::CONTROL_NONE, function_type],
        );
        self.prologue()?;
        for &block in &self.f.order {
            self.block(block)?;
        }
        for &(position, pred) in &self.phi_parents {
            self.body[position] = self.end_labels[pred as usize];
        }
        inst(&mut self.body, op::FUNCTION_END, &[]);
        if self.mesh.is_some() {
            self.mesh_main(main, guest)?;
        }

        if self.next > words::MAX_ID_BOUND {
            return Err(Error::TooLarge);
        }
        let mut header = Vec::new();
        for &c in &self.capabilities {
            inst(&mut header, op::CAPABILITY, &[c]);
        }
        // Lanes that leave a divergent selection run its merge together, as
        // the interpreter's do, so later lane operations see the whole wave.
        // A one-lane wave has no other lane to wait for.
        let reconverge = !self.lane_wave();
        if reconverge {
            inst(
                &mut header,
                op::EXTENSION,
                &words::string("SPV_KHR_maximal_reconvergence"),
            );
        }
        if self.interface.barycentric {
            inst(
                &mut header,
                op::EXTENSION,
                &words::string("SPV_KHR_fragment_shader_barycentric"),
            );
        }
        let quads = self.quad_wave();
        if quads {
            inst(
                &mut header,
                op::EXTENSION,
                &words::string("SPV_KHR_quad_control"),
            );
        }
        if self.mesh.is_some() {
            inst(
                &mut header,
                op::EXTENSION,
                &words::string("SPV_EXT_mesh_shader"),
            );
        }
        header.extend(imports);
        inst(
            &mut header,
            op::MEMORY_MODEL,
            &[words::ADDRESSING_LOGICAL, words::MEMORY_MODEL_GLSL450],
        );
        let model = match self.interface.stage {
            Stage::Vertex => words::EXECUTION_MODEL_VERTEX,
            Stage::Pixel => words::EXECUTION_MODEL_FRAGMENT,
            Stage::Geometry => words::EXECUTION_MODEL_MESH_EXT,
            _ => words::EXECUTION_MODEL_GL_COMPUTE,
        };
        let mut entry = vec![model, main];
        entry.extend(words::string("main"));
        entry.extend(&self.variables);
        if entry.len() > words::MAX_OPERANDS {
            return Err(Error::TooLarge);
        }
        inst(&mut header, op::ENTRY_POINT, &entry);
        match self.interface.stage {
            Stage::Compute | Stage::Geometry => {
                let [x, y, z] = self.interface.host_local_size;
                inst(
                    &mut header,
                    op::EXECUTION_MODE,
                    &[main, words::EXECUTION_MODE_LOCAL_SIZE, x, y, z],
                );
                if let Some(mesh) = self.interface.mesh {
                    let n = mesh.max_threads;
                    let primitive = match mesh.shape.primitive {
                        crate::mesh::MeshPrimitive::Lines => words::EXECUTION_MODE_OUTPUT_LINES_EXT,
                        crate::mesh::MeshPrimitive::Triangles => {
                            words::EXECUTION_MODE_OUTPUT_TRIANGLES_EXT
                        }
                    };
                    for mode in [
                        &[main, words::EXECUTION_MODE_OUTPUT_VERTICES, n][..],
                        &[main, words::EXECUTION_MODE_OUTPUT_PRIMITIVES_EXT, n],
                        &[main, primitive],
                    ] {
                        inst(&mut header, op::EXECUTION_MODE, mode);
                    }
                }
            }
            Stage::Pixel => inst(
                &mut header,
                op::EXECUTION_MODE,
                &[main, words::EXECUTION_MODE_ORIGIN_UPPER_LEFT],
            ),
            _ => {}
        }
        if reconverge {
            inst(
                &mut header,
                op::EXECUTION_MODE,
                &[main, words::EXECUTION_MODE_MAXIMALLY_RECONVERGES],
            );
        }
        // Derivatives and quad operations need only quad-uniform control
        // flow, and every quad starts with four invocations (helpers).
        if quads {
            for mode in [
                words::EXECUTION_MODE_QUAD_DERIVATIVES,
                words::EXECUTION_MODE_REQUIRE_FULL_QUADS,
            ] {
                inst(&mut header, op::EXECUTION_MODE, &[main, mode]);
            }
        }
        if self.interface.float32 {
            for mode in [
                words::EXECUTION_MODE_ROUNDING_MODE_RTE,
                words::EXECUTION_MODE_SIGNED_ZERO_INF_NAN_PRESERVE,
            ] {
                inst(&mut header, op::EXECUTION_MODE, &[main, mode, 32]);
            }
        }
        if self.interface.denorm_preserve32 {
            let mode = words::EXECUTION_MODE_DENORM_PRESERVE;
            inst(&mut header, op::EXECUTION_MODE, &[main, mode, 32]);
        }

        let mut out = vec![words::MAGIC, words::VERSION_1_6, 0, self.next, 0];
        out.extend(header);
        out.extend(self.decorations);
        out.extend(self.globals);
        out.extend(self.body);
        Ok(Module {
            words: out,
            interface: self.interface,
        })
    }

    fn block(&mut self, block: crate::ssa::Block) -> Result<(), Error> {
        let f = self.f;
        let data = f.block(block);
        self.start_block(self.label(block));
        let insts = &data.insts;
        let phis = insts
            .iter()
            .take_while(|&&v| self.f.op(v) == Op::Phi)
            .count();
        for &v in &insts[..phis] {
            self.phi(v, block)?;
        }
        let rest = &insts[phis..];
        if let Merge::Loop {
            merge,
            continue_block,
        } = data.merge
        {
            // Every iteration starts here, so the loop bound counts here. Its
            // check, like a guarded access, starts a selection construct,
            // which a loop header cannot hold: the header's values move to a
            // block of their own. A conditional header branch would then need
            // a merge of its own, so that case (which the translator never
            // builds) is rejected.
            if matches!(data.term, Terminator::CondBranch { .. }) {
                return Err(Error::Unstructured { block: block.0 });
            }
            let body = self.fresh();
            self.loop_merge(merge, continue_block);
            inst(&mut self.body, op::BRANCH, &[body]);
            self.start_block(body);
            self.count_iteration()?;
            self.values(rest)?;
        } else {
            self.values(rest)?;
            if let Merge::Selection { merge } = data.merge {
                let merge = self.label(merge);
                inst(
                    &mut self.body,
                    op::SELECTION_MERGE,
                    &[merge, words::CONTROL_NONE],
                );
            }
        }
        match data.term {
            Terminator::Branch(target) => {
                let target = self.label(target);
                inst(&mut self.body, op::BRANCH, &[target]);
            }
            Terminator::CondBranch {
                cond,
                then_block,
                else_block,
            } => {
                // Control flow is wave-uniform in this IR; a lane-varying
                // condition can't be one branch of a paired invocation.
                if self.is_varying(cond) {
                    return Err(self.unsupported(cond));
                }
                let cond = self.arg(cond)?;
                let (a, b) = (self.label(then_block), self.label(else_block));
                inst(&mut self.body, op::BRANCH_CONDITIONAL, &[cond, a, b]);
            }
            Terminator::Return => self.exit()?,
            // The interpreter stops here, and so does the invocation, rather
            // than reach undefined behaviour.
            Terminator::Unreachable => {
                let always = self.constant(Type::BOOL, 1)?;
                self.flag(always, status::UNDEFINED)?;
                self.exit()?;
            }
            Terminator::None => return Err(Error::Unstructured { block: block.0 }),
        }
        self.end_labels[block.index()] = self.current;
        Ok(())
    }

    /// Flushes this invocation's status to the control word and returns. A
    /// mesh module's guest function only returns: `main` runs the epilogue
    /// and flushes the status.
    fn exit(&mut self) -> Result<(), Error> {
        if self.mesh.is_some() {
            inst(&mut self.body, op::RETURN, &[]);
            return Ok(());
        }
        if self.interface.stage != Stage::Compute {
            self.require_export(self.export_done)?;
        }
        // An output a vertex, or a pixel that is written, leaves unwritten is
        // undefined in Vulkan, while the guest's is whatever its export
        // buffer held. A helper writes nothing, on the guest too, even when
        // its EXEC bit was set at the valid-mask export (whole-quad mode).
        let (alive, writes) = if self.interface.stage == Stage::Pixel {
            self.require_export(self.valid_mask_written)?;
            let bool_type = self.ty(Type::BOOL)?;
            let alive = self.fresh();
            self.emit_to(op::LOAD, bool_type, alive, &[self.alive]);
            let helper = self.helper_invocation()?;
            let live = self.emit(op::LOGICAL_NOT, Type::BOOL, &[helper])?;
            let writes = self.and(alive, live)?;
            (Some(alive), Some(writes))
        } else {
            (None, None)
        };
        let flags: Vec<u32> = self.written.values().copied().collect();
        for written in flags {
            let bool_type = self.ty(Type::BOOL)?;
            let done = self.fresh();
            self.emit_to(op::LOAD, bool_type, done, &[written]);
            let missing = self.emit(op::LOGICAL_NOT, Type::BOOL, &[done])?;
            let missing = match writes {
                Some(writes) => self.and(missing, writes)?,
                None => missing,
            };
            self.flag(missing, status::UNDEFINED)?;
        }
        self.flush_status()?;
        // A pixel whose last VM export had EXEC off writes no target.
        if let Some(alive) = alive {
            let killed = self.emit(op::LOGICAL_NOT, Type::BOOL, &[alive])?;
            self.capabilities
                .insert(capability::DEMOTE_TO_HELPER_INVOCATION);
            self.guarded(killed, |e| {
                inst(&mut e.body, op::DEMOTE_TO_HELPER_INVOCATION, &[]);
                Ok(())
            })?;
        }
        inst(&mut self.body, op::RETURN, &[]);
        Ok(())
    }

    /// ORs this invocation's status, if not zero, into the control word.
    fn flush_status(&mut self) -> Result<(), Error> {
        let u32_type = self.ty(Type::U32)?;
        let mut status = self.fresh();
        self.emit_to(op::LOAD, u32_type, status, &[self.status]);
        // A quad is one guest wave: each invocation reports the quad's
        // status, so a failure in a helper lane, whose atomic has no
        // effect, is reported by the live ones.
        if self.quad_wave() {
            let own = status;
            for k in 0..4 {
                let lane = self.quad_broadcast(own, k)?;
                status = self.iop(op::BITWISE_OR, status, lane)?;
            }
        }
        let zero = self.u32(0)?;
        let failed = self.icmp(op::I_NOT_EQUAL, status, zero)?;
        self.guarded(failed, |e| {
            let index = e.u32(Interface::STATUS_WORD)?;
            let pointer = e.word_pointer(e.control, index)?;
            let scope = e.u32(words::SCOPE_DEVICE)?;
            let semantics = e.u32(words::SEMANTICS_RELAXED)?;
            e.emit(
                op::ATOMIC_OR,
                Type::U32,
                &[pointer, scope, semantics, status],
            )?;
            Ok(())
        })
    }

    /// An invocation reaching an exit without a required export fails.
    fn require_export(&mut self, flag: u32) -> Result<(), Error> {
        let bool_type = self.ty(Type::BOOL)?;
        let written = self.fresh();
        self.emit_to(op::LOAD, bool_type, written, &[flag]);
        let missing = self.emit(op::LOGICAL_NOT, Type::BOOL, &[written])?;
        self.flag(missing, status::UNDEFINED)
    }

    /// Counts a loop iteration, and returns once this invocation has started
    /// more than [`MAX_LOOP_ITERATIONS`] of them, over all loops, so guest
    /// loops are bounded. Returning adds no edge into an existing block, so
    /// the program's dominance is unchanged.
    fn count_iteration(&mut self) -> Result<(), Error> {
        let u32_type = self.ty(Type::U32)?;
        let count = self.fresh();
        self.emit_to(op::LOAD, u32_type, count, &[self.iterations]);
        let count = self.iop_imm(op::I_ADD, count, 1)?;
        inst(&mut self.body, op::STORE, &[self.iterations, count]);
        let limit = self.u32(MAX_LOOP_ITERATIONS)?;
        let over = self.icmp(op::U_GREATER_THAN, count, limit)?;
        let (leave, stay) = (self.fresh(), self.fresh());
        inst(
            &mut self.body,
            op::SELECTION_MERGE,
            &[stay, words::CONTROL_NONE],
        );
        inst(&mut self.body, op::BRANCH_CONDITIONAL, &[over, leave, stay]);
        self.start_block(leave);
        let always = self.constant(Type::BOOL, 1)?;
        self.flag(always, status::LOOP_LIMIT)?;
        self.exit()?;
        self.start_block(stay);
        Ok(())
    }

    fn loop_merge(&mut self, merge: crate::ssa::Block, continue_block: crate::ssa::Block) {
        let (m, c) = (self.label(merge), self.label(continue_block));
        inst(&mut self.body, op::LOOP_MERGE, &[m, c, words::CONTROL_NONE]);
    }

    /// A phi of `block`, once per slot if it varies. Its parent labels are
    /// patched once every block is emitted.
    fn phi(&mut self, v: Value, block: crate::ssa::Block) -> Result<(), Error> {
        let slots = if self.is_varying(v) {
            self.lanes_per_host
        } else {
            1
        };
        for slot in 0..slots {
            self.slot = slot;
            let emitted = self.phi_in_slot(v, block);
            self.slot = 0;
            emitted?;
        }
        Ok(())
    }

    fn phi_in_slot(&mut self, v: Value, block: crate::ssa::Block) -> Result<(), Error> {
        let f = self.f;
        let args = f.args(v);
        let preds = &f.block(block).preds;
        if args.len() != preds.len() {
            return Err(Error::Unstructured { block: block.0 });
        }
        if 2 * args.len() + 2 > words::MAX_OPERANDS {
            return Err(Error::TooLarge);
        }
        let type_id = self.ty(f.ty(v))?;
        let id = self.def_id(v);
        let mut operands = vec![type_id, id];
        for (&arg, &pred) in args.iter().zip(preds) {
            operands.push(self.arg(arg)?);
            operands.push(0);
            // The label word's position once the opcode word is written.
            self.phi_parents
                .push((self.body.len() + operands.len(), pred.0));
        }
        inst(&mut self.body, op::PHI, &operands);
        Ok(())
    }

    fn values(&mut self, values: &[Value]) -> Result<(), Error> {
        values.iter().try_for_each(|&v| self.value(v))
    }

    fn unsupported(&self, v: Value) -> Error {
        Error::Unsupported {
            value: v.0,
            op: self.f.op(v).name(),
        }
    }

    /// Sets [`status::UNDEFINED`] where `op` gets operands the interpreter
    /// stops at: a zero divisor, a shift amount of at least the width, or a bit
    /// field past 32 bits. Constant operands that are in range need no check.
    /// A zero divisor is also replaced by one: SPIR-V leaves dividing by zero
    /// undefined behaviour, not just an undefined result.
    fn flag_undefined(
        &mut self,
        op_: Op,
        t: Type,
        values: &[Value],
        args: &mut [u32],
    ) -> Result<(), Error> {
        let constant = |i: usize| match self.f.op(values[i]) {
            Op::Const(c) => Some(c),
            _ => None,
        };
        let bad = match op_ {
            // NaN, or a truncated value outside the 32-bit range; converted
            // as 0 instead.
            Op::FToS | Op::FToU => {
                let f = Type::F32;
                let (lo, hi) = if op_ == Op::FToS {
                    (-2f32.powi(31), 2f32.powi(31))
                } else {
                    (0.0, 2f32.powi(32))
                };
                let lo = self.constant(f, u64::from(lo.to_bits()))?;
                let hi = self.constant(f, u64::from(hi.to_bits()))?;
                let type_id = self.ty(f)?;
                let whole = self.fresh();
                self.emit_to(
                    op::EXT_INST,
                    type_id,
                    whole,
                    &[self.glsl, glsl::TRUNC, args[0]],
                );
                let above = self.emit(op::F_ORD_GREATER_THAN_EQUAL, Type::BOOL, &[whole, lo])?;
                let below = self.emit(op::F_ORD_LESS_THAN, Type::BOOL, &[whole, hi])?;
                let fits = self.and(above, below)?;
                let zero = self.constant(f, 0)?;
                args[0] = self.select(f, fits, args[0], zero)?;
                self.emit(op::LOGICAL_NOT, Type::BOOL, &[fits])?
            }
            Op::UDiv | Op::UMod => {
                if constant(1).is_some_and(|c| c != 0) {
                    return Ok(());
                }
                let zero = self.constant(t, 0)?;
                let one = self.constant(t, 1)?;
                let is_zero = self.icmp(op::I_EQUAL, args[1], zero)?;
                args[1] = self.select(t, is_zero, one, args[1])?;
                is_zero
            }
            Op::Shl | Op::LShr | Op::AShr => {
                let width = u64::from(t.bits());
                if constant(1).is_some_and(|c| c < width) {
                    return Ok(());
                }
                let width = self.constant(self.f.ty(values[1]), width)?;
                self.icmp(op::U_GREATER_THAN_EQUAL, args[1], width)?
            }
            Op::BitFieldUExtract | Op::BitFieldSExtract | Op::BitFieldInsert => {
                let at = if op_ == Op::BitFieldInsert { 2 } else { 1 };
                if let (Some(offset), Some(count)) = (constant(at), constant(at + 1))
                    && offset + count <= 32
                {
                    return Ok(());
                }
                let (offset, count) = (args[at], args[at + 1]);
                let width = self.u32(32)?;
                let past = self.icmp(op::U_GREATER_THAN, offset, width)?;
                let room = self.iop(op::I_SUB, width, offset)?;
                let long = self.icmp(op::U_GREATER_THAN, count, room)?;
                self.emit(op::LOGICAL_OR, Type::BOOL, &[past, long])?
            }
            _ => return Ok(()),
        };
        self.flag(bad, status::UNDEFINED)
    }

    /// Emits `v`: once per slot if it varies, else once. A wave-uniform
    /// value reads only wave-uniform operands, except a ballot's condition
    /// and a lane read's value, which it reads from every slot.
    fn value(&mut self, v: Value) -> Result<(), Error> {
        self.check_types(v)?;
        let op_ = self.f.op(v);
        if let Op::LdsAtomic { op } = op_ {
            return self.lds_atomic_value(v, op);
        }
        if self.is_varying(v) {
            for slot in 0..self.lanes_per_host {
                self.slot = slot;
                let emitted = self.value_in_slot(v);
                self.slot = 0;
                emitted?;
            }
            return Ok(());
        }
        if self.lanes_per_host > 1 {
            let args = self.f.args(v);
            let read_by_slot = match op_ {
                Op::Ballot | Op::ReadLane => 1,
                _ => 0,
            };
            if args[read_by_slot..].iter().any(|&a| self.is_varying(a)) {
                return Err(self.unsupported(v));
            }
        }
        self.value_in_slot(v)
    }

    /// Rejects value types the emitter has no lowering for.
    fn check_types(&self, v: Value) -> Result<(), Error> {
        let f = self.f;
        let data = f.value(v);
        let arg_types: Vec<Type> = data.args.iter().map(|&a| f.ty(a)).collect();
        // Only f32 has its float controls checked on the device.
        let f32_only = |x: &Type| !x.is_float() || x.scalar() == Some(Scalar::F32);
        if !f32_only(&data.ty)
            || !arg_types.iter().all(f32_only)
            || !types_supported(data.op, data.ty, &arg_types)
        {
            return Err(self.unsupported(v));
        }
        Ok(())
    }

    /// The operands of `v` in the slot being emitted, with undefined inputs
    /// flagged and absent lanes removed from a memory write's EXEC bit.
    fn prepared_args(&mut self, v: Value) -> Result<Vec<u32>, Error> {
        let data = self.f.value(v);
        let mut args = Vec::with_capacity(data.args.len());
        for &a in &data.args {
            args.push(self.arg(a)?);
        }
        self.flag_undefined(data.op, data.ty, &data.args, &mut args)?;
        // Every per-lane memory write's last operand is its EXEC bit. Loads
        // have no side effect: an absent lane loads what its registers
        // address, as on the hardware.
        // A pixel lane's LDS slot is its own private storage, which helper
        // invocations write as the guest's helpers write LDS.
        let private = self.lane_slots.is_some() && matches!(data.op, Op::LdsStore { .. });
        if !private
            && matches!(
                data.op,
                Op::BufferStore { .. } | Op::LdsStore { .. } | Op::LdsAtomic { .. }
            )
            && let Some(exec) = args.last_mut()
        {
            *exec = self.present_exec(*exec)?;
        }
        Ok(args)
    }

    /// `LdsAtomic` for every slot at once (lanes of both slots take part in
    /// one lane order), defining each slot's result.
    fn lds_atomic_value(&mut self, v: Value, op_: AtomicOp) -> Result<(), Error> {
        let mut slot_args = Vec::with_capacity(self.lanes_per_host);
        for slot in 0..self.lanes_per_host {
            self.slot = slot;
            let args = self.prepared_args(v);
            self.slot = 0;
            slot_args.push(args?);
        }
        let n = self.lanes_per_host;
        let results = self.ordered_lds(n, |e| e.lds_atomic(v, op_, &slot_args))?;
        let type_id = self.ty(self.f.ty(v))?;
        for (slot, result) in results.into_iter().enumerate() {
            let id = self.slot_id(v, slot);
            self.emit_to(op::COPY_OBJECT, type_id, id, &[result]);
        }
        Ok(())
    }

    /// Emits `v` for the slot being emitted.
    fn value_in_slot(&mut self, v: Value) -> Result<(), Error> {
        let f = self.f;
        let data = f.value(v);
        let t = data.ty;
        let id = self.def_id(v);
        let int = |x: Type| x.is_int();
        let arg_types: Vec<Type> = data.args.iter().map(|&a| f.ty(a)).collect();
        let args = self.prepared_args(v)?;
        // A ballot's condition and a lane read's value, in every slot.
        let by_slot = |e: &mut Self, a: Value| -> Result<Vec<u32>, Error> {
            (0..e.lanes_per_host).map(|s| e.slot_arg(a, s)).collect()
        };
        let simple = match data.op {
            Op::IAdd => Some(op::I_ADD),
            Op::ISub => Some(op::I_SUB),
            Op::IMul => Some(op::I_MUL),
            Op::UDiv => Some(op::U_DIV),
            Op::UMod => Some(op::U_MOD),
            Op::INeg => Some(op::S_NEGATE),
            Op::Shl => Some(op::SHIFT_LEFT_LOGICAL),
            Op::LShr => Some(op::SHIFT_RIGHT_LOGICAL),
            Op::AShr => Some(op::SHIFT_RIGHT_ARITHMETIC),
            Op::And if t.is_bool() => Some(op::LOGICAL_AND),
            Op::Or if t.is_bool() => Some(op::LOGICAL_OR),
            Op::Xor if t.is_bool() => Some(op::LOGICAL_NOT_EQUAL),
            Op::Not if t.is_bool() => Some(op::LOGICAL_NOT),
            Op::And => Some(op::BITWISE_AND),
            Op::Or => Some(op::BITWISE_OR),
            Op::Xor => Some(op::BITWISE_XOR),
            Op::Not => Some(op::NOT),
            Op::Select if t != Type::F32 => Some(op::SELECT),
            Op::FToS => Some(op::CONVERT_F_TO_S),
            Op::FToU => Some(op::CONVERT_F_TO_U),
            Op::SToF(Rounding::Rte) => Some(op::CONVERT_S_TO_F),
            Op::UToF(Rounding::Rte) => Some(op::CONVERT_U_TO_F),
            Op::Construct => Some(op::COMPOSITE_CONSTRUCT),
            _ => None,
        };
        let type_id = self.ty(t)?;
        if let Some(opcode) = simple {
            self.emit_to(opcode, type_id, id, &args);
            return Ok(());
        }
        let bits32 = |x: Type| x == Type::U32;
        match data.op {
            Op::FAdd | Op::FSub | Op::FMul => {
                self.float_arithmetic(id, data.op, args[0], args[1])?
            }
            Op::FFma => {
                let [a, b, c] =
                    [args[0], args[1], args[2]].map(|x| self.emit(op::BITCAST, Type::U32, &[x]));
                let bits = self.fma_float_bits(a?, b?, c?)?;
                self.emit_to(op::BITCAST, type_id, id, &[bits]);
            }
            // Selected as u32 bits: without float controls, a driver may
            // assume that an f32 a select yields is not a denormal, and drop
            // a later flush of it on the bits.
            Op::Select => {
                let a = self.emit(op::BITCAST, Type::U32, &[args[1]])?;
                let b = self.emit(op::BITCAST, Type::U32, &[args[2]])?;
                let r = self.select(Type::U32, args[0], a, b)?;
                self.emit_to(op::BITCAST, type_id, id, &[r]);
            }
            Op::Bitcast if arg_types[0] == t => self.emit_to(op::COPY_OBJECT, type_id, id, &args),
            Op::Bitcast if !t.is_bool() && !arg_types[0].is_bool() => {
                self.emit_to(op::BITCAST, type_id, id, &args)
            }
            Op::UConvert | Op::SConvert if int(t) && int(arg_types[0]) => {
                let opcode = if arg_types[0].bits() == t.bits() {
                    op::COPY_OBJECT
                } else if data.op == Op::UConvert {
                    op::U_CONVERT
                } else {
                    op::S_CONVERT
                };
                self.emit_to(opcode, type_id, id, &args);
            }
            Op::Extract(i) => {
                self.emit_to(op::COMPOSITE_EXTRACT, type_id, id, &[args[0], i.into()])
            }
            Op::Insert(i) => self.emit_to(
                op::COMPOSITE_INSERT,
                type_id,
                id,
                &[args[1], args[0], i.into()],
            ),
            Op::Pick => {
                // (index, v0..vN-1, fallback): a select chain from the end.
                let (index, rest) = args.split_first().ok_or(self.unsupported(v))?;
                let (&fallback, window) = rest.split_last().ok_or(self.unsupported(v))?;
                let mut result = fallback;
                for (i, &candidate) in window.iter().enumerate().rev() {
                    let n = self.u32(i as u32)?;
                    let hit = self.icmp(op::I_EQUAL, *index, n)?;
                    result = if i == 0 {
                        self.emit_to(op::SELECT, type_id, id, &[hit, candidate, result]);
                        id
                    } else {
                        self.select(t, hit, candidate, result)?
                    };
                }
                if window.is_empty() {
                    self.emit_to(op::COPY_OBJECT, type_id, id, &[fallback]);
                }
            }
            Op::UMulHi | Op::SMulHi if int(t) && !t.is_vector() => {
                let pair = self.type_key(TypeKey::Pair(t))?;
                let wide = self.fresh();
                let opcode = if data.op == Op::UMulHi {
                    op::U_MUL_EXTENDED
                } else {
                    op::S_MUL_EXTENDED
                };
                self.emit_to(opcode, pair, wide, &args);
                self.emit_to(op::COMPOSITE_EXTRACT, type_id, id, &[wide, 1]);
            }
            Op::IAddCarry | Op::ISubBorrow if t == Type::U32X2 => {
                let pair = self.type_key(TypeKey::Pair(Type::U32))?;
                let wide = self.fresh();
                let opcode = if data.op == Op::IAddCarry {
                    op::I_ADD_CARRY
                } else {
                    op::I_SUB_BORROW
                };
                self.emit_to(opcode, pair, wide, &args);
                let lo = self.extract(Type::U32, wide, 0)?;
                let hi = self.extract(Type::U32, wide, 1)?;
                self.emit_to(op::COMPOSITE_CONSTRUCT, type_id, id, &[lo, hi]);
            }
            Op::SMin | Op::SMax | Op::UMin | Op::UMax if int(t) => {
                let instruction = match data.op {
                    Op::SMin => glsl::S_MIN,
                    Op::SMax => glsl::S_MAX,
                    Op::UMin => glsl::U_MIN,
                    _ => glsl::U_MAX,
                };
                let mut operands = vec![self.glsl, instruction];
                operands.extend(&args);
                self.emit_to(op::EXT_INST, type_id, id, &operands);
            }
            Op::FFloor | Op::FCeil | Op::FTrunc | Op::FRoundEven => {
                let (instruction, negative, positive) = match data.op {
                    Op::FFloor => (glsl::FLOOR, -1f32, 0f32),
                    Op::FCeil => (glsl::CEIL, -0.0, 1.0),
                    Op::FTrunc => (glsl::TRUNC, -0.0, 0.0),
                    _ => (glsl::ROUND_EVEN, -0.0, 0.0),
                };
                let rounded = self.fresh();
                self.emit_to(
                    op::EXT_INST,
                    type_id,
                    rounded,
                    &[self.glsl, instruction, args[0]],
                );
                // Without optional denormal controls a device may flush the
                // input. Handle denormals on the bits: their sign decides it.
                let bits = self.emit(op::BITCAST, Type::U32, &args)?;
                let magnitude = self.iop_imm(op::BITWISE_AND, bits, 0x7FFF_FFFF)?;
                let below = self.iop_imm(op::I_SUB, magnitude, 1)?;
                let limit = self.u32(0x007F_FFFF)?;
                let denormal = self.emit(op::U_LESS_THAN, Type::BOOL, &[below, limit])?;
                let signed = self.u32(0x7FFF_FFFF)?;
                let sign = self.emit(op::U_LESS_THAN, Type::BOOL, &[signed, bits])?;
                let negative = self.constant(t, u64::from(negative.to_bits()))?;
                let positive = self.constant(t, u64::from(positive.to_bits()))?;
                let tiny = self.select(t, sign, negative, positive)?;
                self.emit_to(op::SELECT, type_id, id, &[denormal, tiny, rounded]);
            }
            // As in `interp`, on the bits, so that a NaN keeps its payload.
            Op::FNeg | Op::FAbs => {
                let bits = self.emit(op::BITCAST, Type::U32, &args)?;
                let bits = if data.op == Op::FNeg {
                    self.iop_imm(op::BITWISE_XOR, bits, 0x8000_0000)?
                } else {
                    self.iop_imm(op::BITWISE_AND, bits, 0x7FFF_FFFF)?
                };
                self.emit_to(op::BITCAST, type_id, id, &[bits]);
            }
            Op::FMin | Op::FMax => self.float_min_max(id, data.op == Op::FMax, args[0], args[1])?,
            // On the bits so comparisons need no optional denormal controls:
            // without those a device could compare a denormal operand as 0.
            Op::FCmp(p) => {
                let r = self.float_compare(p, args[0], args[1])?;
                self.emit_to(op::COPY_OBJECT, type_id, id, &[r]);
            }
            // Vulkan allows these on 32-bit integers only.
            Op::BitReverse if bits32(t) => self.emit_to(op::BIT_REVERSE, type_id, id, &args),
            Op::BitCount if bits32(arg_types[0]) => self.emit_to(op::BIT_COUNT, type_id, id, &args),
            Op::BitCount if arg_types[0] == Type::U64 && bits32(t) => {
                let halves = self.emit(op::BITCAST, Type::U32X2, &args)?;
                let lo = self.extract(Type::U32, halves, 0)?;
                let hi = self.extract(Type::U32, halves, 1)?;
                let lo = self.emit(op::BIT_COUNT, Type::U32, &[lo])?;
                let hi = self.emit(op::BIT_COUNT, Type::U32, &[hi])?;
                self.emit_to(op::I_ADD, type_id, id, &[lo, hi]);
            }
            Op::FindLsb | Op::FindUMsb | Op::FindSMsb if bits32(arg_types[0]) && bits32(t) => {
                let instruction = match data.op {
                    Op::FindLsb => glsl::FIND_I_LSB,
                    Op::FindUMsb => glsl::FIND_U_MSB,
                    _ => glsl::FIND_S_MSB,
                };
                self.emit_to(
                    op::EXT_INST,
                    type_id,
                    id,
                    &[self.glsl, instruction, args[0]],
                );
            }
            Op::BitFieldUExtract | Op::BitFieldSExtract | Op::BitFieldInsert if bits32(t) => {
                let opcode = match data.op {
                    Op::BitFieldUExtract => op::BIT_FIELD_U_EXTRACT,
                    Op::BitFieldSExtract => op::BIT_FIELD_S_EXTRACT,
                    _ => op::BIT_FIELD_INSERT,
                };
                self.emit_to(opcode, type_id, id, &args);
            }
            Op::ICmp(predicate) if arg_types[0].is_bool() => {
                let opcode = match predicate {
                    ICmp::Eq => op::LOGICAL_EQUAL,
                    ICmp::Ne => op::LOGICAL_NOT_EQUAL,
                    _ => return Err(self.unsupported(v)),
                };
                self.emit_to(opcode, type_id, id, &args);
            }
            Op::ICmp(predicate) if int(arg_types[0]) => {
                let opcode = match predicate {
                    ICmp::Eq => op::I_EQUAL,
                    ICmp::Ne => op::I_NOT_EQUAL,
                    ICmp::ULt => op::U_LESS_THAN,
                    ICmp::ULe => op::U_LESS_THAN_EQUAL,
                    ICmp::UGt => op::U_GREATER_THAN,
                    ICmp::UGe => op::U_GREATER_THAN_EQUAL,
                    ICmp::SLt => op::S_LESS_THAN,
                    ICmp::SLe => op::S_LESS_THAN_EQUAL,
                    ICmp::SGt => op::S_GREATER_THAN,
                    ICmp::SGe => op::S_GREATER_THAN_EQUAL,
                };
                self.emit_to(opcode, type_id, id, &args);
            }
            Op::LaneId => {
                let lane = self.builtins().lanes[self.slot];
                self.emit_to(op::COPY_OBJECT, type_id, id, &[lane]);
            }
            Op::Ballot => {
                let conditions = by_slot(self, data.args[0])?;
                let mask = self.wave_ballot(&conditions)?;
                self.emit_to(op::COPY_OBJECT, type_id, id, &[mask]);
            }
            Op::InverseBallot => {
                let mask = self.emit(op::COMPOSITE_CONSTRUCT, Type::U32X2, &args)?;
                let lane = self.builtins().lanes[self.slot];
                let bit = self.mask_bit(mask, lane)?;
                self.emit_to(op::COPY_OBJECT, type_id, id, &[bit]);
            }
            // A lane read's lane is a guest value, not a constant, so it is a
            // shuffle too: `OpGroupNonUniformBroadcast` takes a non-constant
            // lane only with `subgroupBroadcastDynamicId`.
            Op::ReadLane | Op::Shuffle => {
                // A lane past the wave is undefined, as the interpreter
                // reports. Graphics: `mask_bit` reads bit `lane & 31` of a
                // word, so a lane at or past the wave would alias a launched
                // one: check it first. Compute launches every lane of the
                // wave, absent ones included.
                let wave = self.u32(self.interface.wave_size)?;
                let in_wave = self.icmp(op::U_LESS_THAN, args[1], wave)?;
                if let Some(launched) = self.builtins().launched {
                    let launched = self.mask_bit(launched, args[1])?;
                    let readable = self.emit(op::LOGICAL_AND, Type::BOOL, &[in_wave, launched])?;
                    let absent = self.emit(op::LOGICAL_NOT, Type::BOOL, &[readable])?;
                    self.flag(absent, status::ABSENT_LANE)?;
                } else {
                    let outside = self.emit(op::LOGICAL_NOT, Type::BOOL, &[in_wave])?;
                    self.flag(outside, status::UNDEFINED)?;
                }
                // Never name a lane past the wave, whose result is undefined.
                let zero = self.u32(0)?;
                let lane = self.select(Type::U32, in_wave, args[1], zero)?;
                let values = by_slot(self, data.args[0])?;
                let value = self.wave_read(&values, lane)?;
                self.emit_to(op::COPY_OBJECT, type_id, id, &[value]);
            }
            Op::UserData(i) if t == Type::U32 => {
                let word = self.interface.user_data_word(i);
                let value = self.control_word(word)?;
                self.emit_to(op::COPY_OBJECT, type_id, id, &[value]);
            }
            // Read only by the primitive export, which emits nothing.
            Op::SystemValue(SystemValue::NggPrimitive) => {
                let zero = self.u32(0)?;
                self.emit_to(op::COPY_OBJECT, type_id, id, &[zero]);
            }
            Op::SystemValue(s) if t == Type::U32 => {
                if matches!(
                    s,
                    SystemValue::GsTgInfo | SystemValue::MergedWaveInfo | SystemValue::NggVgpr(_)
                ) {
                    let value = self.mesh_system_value(s)?;
                    self.emit_to(op::COPY_OBJECT, type_id, id, &[value]);
                    return Ok(());
                }
                if !matches!(self.interface.stage, Stage::Compute | Stage::Geometry) {
                    let value = self.graphics_system_value(s)?;
                    self.emit_to(op::COPY_OBJECT, type_id, id, &[value]);
                    return Ok(());
                }
                let b = self.compute_builtins();
                let slot = self.slot;
                let (vector, component) = match s {
                    SystemValue::LocalInvocationId(c) => (b.local_id[slot], c),
                    SystemValue::WorkgroupId(c) => (b.workgroup_id, c),
                    SystemValue::GlobalInvocationId(c) => (b.global_id[slot], c),
                    SystemValue::LocalInvocationIndex => {
                        let index = b.local_index[slot];
                        self.emit_to(op::COPY_OBJECT, type_id, id, &[index]);
                        return Ok(());
                    }
                    // The host subgroup is the guest wave, by construction.
                    SystemValue::SubgroupId => {
                        let wave = b.wave;
                        self.emit_to(op::COPY_OBJECT, type_id, id, &[wave]);
                        return Ok(());
                    }
                    SystemValue::LanePresent => {
                        let present = b.present[slot];
                        let one = self.u32(1)?;
                        let zero = self.u32(0)?;
                        self.emit_to(op::SELECT, type_id, id, &[present, one, zero]);
                        return Ok(());
                    }
                    _ => return Err(self.unsupported(v)),
                };
                if component > 2 {
                    return Err(self.unsupported(v));
                }
                self.emit_to(
                    op::COMPOSITE_EXTRACT,
                    type_id,
                    id,
                    &[vector, component.into()],
                );
            }
            // A module-scope constant can carry the value's own id.
            Op::CodeAddress if t == Type::U64 => self.define_constant(id, t, f.code_address)?,
            Op::BufferLoad {
                attr,
                data: BufferData::Raw(Access::Dwords(n)),
            } => self.buffer(v, attr, n.into(), None, &args)?,
            Op::BufferStore {
                attr,
                data: BufferData::Raw(Access::Dwords(n)),
            } => self.buffer(v, attr, n.into(), Some(args[4]), &args)?,
            Op::ScalarLoad { pc, dword } | Op::ScalarBufferLoad { pc, dword } => {
                self.scalar_load(v, pc, dword, &args)?
            }
            Op::LdsLoad { .. } if self.lane_slots.is_some() => {
                let variable = self.slot_variable(v);
                self.emit_to(op::LOAD, type_id, id, &[variable]);
            }
            Op::LdsStore { .. } if self.lane_slots.is_some() => {
                let variable = self.slot_variable(v);
                let (data, exec) = (args[1], args[2]);
                self.guarded(exec, |e| {
                    inst(&mut e.body, op::STORE, &[variable, data]);
                    Ok(())
                })?;
            }
            Op::LdsLoad { access } => self.lds_load(v, access, &args)?,
            Op::LdsStore { access } => self.lds_store(v, access, &args)?,
            Op::LdsAtomic { .. } => unreachable!("`value` emits LDS atomics for every slot"),
            Op::LdsAppend { consume } => {
                let result = self.ordered_lds(1, |e| Ok(vec![e.lds_append(consume, &args)?]))?;
                self.emit_to(op::COPY_OBJECT, type_id, id, &[result[0]]);
            }
            Op::Barrier => self.control_barrier(words::SCOPE_WORKGROUP)?,
            Op::Export(attr) if self.mesh.is_some() => self.mesh_export(attr, &args)?,
            Op::SendMessage { .. } if self.mesh.is_some() => self.mesh_allocate(args[0])?,
            // The host allocates the vertex's outputs, and its primitive
            // assembly makes the passthrough primitive (`check_passthrough`).
            Op::SendMessage {
                message: GS_ALLOC_REQ,
            } => {}
            Op::Export(attr) if attr.target == PRIM_TARGET => {}
            Op::Export(attr) => self.export(attr, &args)?,
            Op::InterpParam { attr, chan, param } => self.interp_param(id, attr, chan, param)?,
            // Private slots need no ordering with other lanes.
            Op::SubgroupLdsBarrier if self.lane_slots.is_some() => {}
            Op::SubgroupLdsBarrier => self.control_barrier(words::SCOPE_SUBGROUP)?,
            _ => return Err(self.unsupported(v)),
        }
        Ok(())
    }

    /// A vertex module: each invocation is a one-lane wave.
    fn lane_wave(&self) -> bool {
        self.interface.wave_lowering == Some(WaveLowering::LaneWave)
    }

    /// A pixel module: each quad is a guest wave of four lanes.
    fn quad_wave(&self) -> bool {
        self.interface.wave_lowering == Some(WaveLowering::QuadWave)
    }

    /// `value` (a `u32`) of quad lane `index` (0-3), a constant as the
    /// derivative-group rules of `OpGroupNonUniformQuadBroadcast` allow.
    fn quad_broadcast(&mut self, value: u32, index: u32) -> Result<u32, Error> {
        let scope = self.u32(words::SCOPE_SUBGROUP)?;
        let index = self.u32(index)?;
        self.emit(
            op::GROUP_NON_UNIFORM_QUAD_BROADCAST,
            Type::U32,
            &[scope, value, index],
        )
    }

    fn builtins(&self) -> &Builtins {
        self.builtins.as_ref().expect("prologue loads the builtins")
    }

    /// The compute builtins: only compute modules read compute system
    /// values or synchronize workgroups (see `stage_supports`).
    fn compute_builtins(&self) -> &ComputeBuiltins {
        self.builtins()
            .compute
            .as_ref()
            .expect("stage_supports admits compute values in compute only")
    }

    /// A raw dword buffer load (`data` is `None`) or store of `n` dwords,
    /// following `interp::buffer::{buffer_in_bounds, buffer_byte_address}`.
    /// Operands: `(desc, vindex, voffset, soffset, [data,] exec)`.
    fn buffer(
        &mut self,
        v: Value,
        attr: BufferAttr,
        n: u32,
        data: Option<u32>,
        args: &[u32],
    ) -> Result<(), Error> {
        let binding = match self.bindings.get(&attr.pc) {
            Some(&b) if b < self.interface.buffers => b,
            _ => return Err(Error::Unplanned { pc: attr.pc }),
        };
        if !(1..=4).contains(&n) {
            return Err(self.unsupported(v));
        }
        let (desc, vindex, voffset, soffset) = (args[0], args[1], args[2], args[3]);
        let exec = *args.last().ok_or(self.unsupported(v))?;
        let variable = self.buffers[binding as usize];
        let ty_u32 = Type::U32;
        let zero = self.u32(0)?;

        let d: Vec<u32> = (0..4)
            .map(|i| self.extract(ty_u32, desc, i))
            .collect::<Result<_, _>>()?;
        // V# fields, as `interp::buffer::BufferDescriptor::new` reads them.
        let base_hi = self.iop_imm(op::BITWISE_AND, d[1], 0xFFFF)?;
        let stride = self.field(d[1], 16, 14)?;
        let swizzle_bit = self.iop_imm(op::SHIFT_RIGHT_LOGICAL, d[1], 31)?;
        let records = d[2];
        let oob = self.field(d[3], 28, 2)?;
        let index_stride = self.field(d[3], 21, 2)?;
        let add_tid = self.field(d[3], 23, 1)?;

        // Lane address.
        let index = if attr.idxen { vindex } else { zero };
        let lane = self.builtins().lanes[self.slot];
        let tid = self.iop_imm(op::BITWISE_AND, lane, 63)?;
        let with_tid = self.iop(op::I_ADD, index, tid)?;
        let has_tid = self.icmp(op::I_NOT_EQUAL, add_tid, zero)?;
        let index = self.select(ty_u32, has_tid, with_tid, index)?;
        let offset = if attr.offen { voffset } else { zero };
        let offset = self.iop_imm(op::I_ADD, offset, attr.offset)?;

        // Swizzled, with group = 2^(INDEX_STRIDE + 3) lanes:
        // (index_msb * stride + offset_msb) * group + index_lsb * 4 + offset_lsb.
        let shift = self.iop_imm(op::I_ADD, index_stride, 3)?;
        let one = self.u32(1)?;
        let group = self.iop(op::SHIFT_LEFT_LOGICAL, one, shift)?;
        let index_msb = self.iop(op::SHIFT_RIGHT_LOGICAL, index, shift)?;
        let msb = self.iop(op::I_MUL, index_msb, stride)?;
        let offset_msb = self.iop_imm(op::BITWISE_AND, offset, !3)?;
        let msb = self.iop(op::I_ADD, msb, offset_msb)?;
        let msb = self.iop(op::I_MUL, msb, group)?;
        let group_mask = self.iop_imm(op::I_SUB, group, 1)?;
        let index_lsb = self.iop(op::BITWISE_AND, index, group_mask)?;
        let index_lsb = self.iop_imm(op::SHIFT_LEFT_LOGICAL, index_lsb, 2)?;
        let offset_lsb = self.iop_imm(op::BITWISE_AND, offset, 3)?;
        let lsb = self.iop(op::I_ADD, index_lsb, offset_lsb)?;
        let swizzled = self.iop(op::I_ADD, msb, lsb)?;
        // Linear: index * stride + offset.
        let linear = self.iop(op::I_MUL, index, stride)?;
        let linear = self.iop(op::I_ADD, linear, offset)?;
        let is_swizzled = self.icmp(op::I_NOT_EQUAL, swizzle_bit, zero)?;
        let has_stride = self.icmp(op::I_NOT_EQUAL, stride, zero)?;
        let swizzled_stride = self.and(is_swizzled, has_stride)?;
        let relative = self.select(ty_u32, swizzled_stride, swizzled, linear)?;
        let relative = self.iop(op::I_ADD, relative, soffset)?;

        // Range-check terms shared by every dword.
        let index_in = self.icmp(op::U_LESS_THAN, index, records)?;
        let has_records = self.icmp(op::I_NOT_EQUAL, records, zero)?;
        let soffset_in = self.icmp(op::U_LESS_THAN_EQUAL, soffset, records)?;
        let raw = self.iop(op::I_SUB, records, soffset)?;
        let index_in_raw = self.icmp(op::U_LESS_THAN, index, raw)?;
        let oob_is: Vec<u32> = (0..3)
            .map(|k| {
                let k = self.u32(k)?;
                self.icmp(op::I_EQUAL, oob, k)
            })
            .collect::<Result<_, _>>()?;

        let same_base = self.bound_at(binding, d[0], base_hi)?;
        let wrong_base = self.emit(op::LOGICAL_NOT, Type::BOOL, &[same_base])?;
        let active_wrong = self.and(exec, wrong_base)?;
        self.flag(active_wrong, status::BINDING_BASE)?;

        let length = self.emit(op::ARRAY_LENGTH, ty_u32, &[variable, 0])?;
        let mut loaded = Vec::with_capacity(n as usize);
        for k in 0..n {
            let extra = 4 * k;
            let offset_k = self.iop_imm(op::I_ADD, offset, extra)?;
            let in_stride = self.dword_fits(offset_k, stride)?;
            let in_raw = self.dword_fits(offset_k, raw)?;
            let mode0 = self.and(index_in, in_stride)?;
            let swizzled_raw = self.and(index_in_raw, in_stride)?;
            let raw_case = self.select(Type::BOOL, swizzled_stride, swizzled_raw, in_raw)?;
            let mode3 = self.and(soffset_in, raw_case)?;
            let r = self.select(Type::BOOL, oob_is[2], has_records, mode3)?;
            let r = self.select(Type::BOOL, oob_is[1], index_in, r)?;
            let in_range = self.select(Type::BOOL, oob_is[0], mode0, r)?;

            // Dword accesses drop the low two bits of the relative offset.
            let byte = self.iop_imm(op::I_ADD, relative, extra)?;
            let element = self.iop_imm(op::SHIFT_RIGHT_LOGICAL, byte, 2)?;
            let active = self.and(in_range, exec)?;
            let in_host = self.in_host(element, length, active)?;
            let usable = self.and(in_range, in_host)?;
            let usable = self.and(usable, same_base)?;

            match data {
                None => loaded.push(self.load_usable(variable, element, in_host, usable)?),
                Some(value) => {
                    let word = if n == 1 {
                        value
                    } else {
                        self.extract(ty_u32, value, k)?
                    };
                    let write = self.and(usable, exec)?;
                    self.guarded(write, |e| {
                        let pointer = e.word_pointer(variable, element)?;
                        inst(&mut e.body, op::STORE, &[pointer, word]);
                        Ok(())
                    })?;
                }
            }
        }
        if data.is_none() {
            let t = self.f.ty(v);
            let type_id = self.ty(t)?;
            let opcode = if n == 1 {
                op::COPY_OBJECT
            } else {
                op::COMPOSITE_CONSTRUCT
            };
            let id = self.def_id(v);
            self.emit_to(opcode, type_id, id, &loaded);
        }
        Ok(())
    }

    /// A scalar load: from its flattened-table slot when the host performs
    /// it, else, for `s_buffer_load`, from its planned buffer as
    /// `interp` reads it: the dword at `(base & !3) + offset` if the offset
    /// is aligned and `offset + 4 <= records * max(stride, 1)`, else 0. The
    /// load is wave-uniform, so it ignores EXEC. Operands: `(address)` or
    /// `(desc, offset)`.
    fn scalar_load(&mut self, v: Value, pc: u32, dword: u8, args: &[u32]) -> Result<(), Error> {
        let ty_u32 = Type::U32;
        let u32_type = self.ty(ty_u32)?;
        if let Some(&slot) = self.slots.get(&(pc, u32::from(dword))) {
            self.interface.table_words = self.interface.table_words.max(slot + 1);
            let word = self.control_word(self.interface.table_word(slot))?;
            let id = self.def_id(v);
            self.emit_to(op::COPY_OBJECT, u32_type, id, &[word]);
            return Ok(());
        }
        let binding = match self.bindings.get(&pc) {
            Some(&b) if b < self.interface.buffers && args.len() == 2 => b,
            _ => return Err(Error::Unplanned { pc }),
        };
        let (desc, offset) = (args[0], args[1]);
        let variable = self.buffers[binding as usize];
        let zero = self.u32(0)?;
        let d: Vec<u32> = (0..3)
            .map(|i| self.extract(ty_u32, desc, i))
            .collect::<Result<_, _>>()?;
        let base_hi = self.iop_imm(op::BITWISE_AND, d[1], 0xFFFF)?;
        let stride = self.field(d[1], 16, 14)?;
        let records = d[2];

        // The host bound this binding at the V#'s base, which must be aligned
        // for word k to hold `(base & !3) + 4k`.
        let same_base = self.bound_at(binding, d[0], base_hi)?;
        let base_low = self.iop_imm(op::BITWISE_AND, d[0], 3)?;
        let aligned_base = self.icmp(op::I_EQUAL, base_low, zero)?;
        let same_base = self.and(same_base, aligned_base)?;
        let wrong_base = self.emit(op::LOGICAL_NOT, Type::BOOL, &[same_base])?;
        self.flag(wrong_base, status::BINDING_BASE)?;

        // Without a stride, `records` bytes.
        let in_bytes = self.dword_fits(offset, records)?;
        // With one, in 32 bits: offset = q * stride + r, and the dword ends
        // in record q + ceil((r + 4) / stride) - 1, which must be below
        // records.
        let has_stride = self.icmp(op::I_NOT_EQUAL, stride, zero)?;
        let one = self.u32(1)?;
        let divisor = self.select(ty_u32, has_stride, stride, one)?;
        let q = self.iop(op::U_DIV, offset, divisor)?;
        let r = self.iop(op::U_MOD, offset, divisor)?;
        let end = self.iop_imm(op::I_ADD, r, 3)?;
        let end = self.iop(op::I_ADD, end, divisor)?;
        let span = self.iop(op::U_DIV, end, divisor)?;
        let fits = self.icmp(op::U_LESS_THAN_EQUAL, span, records)?;
        let room = self.iop(op::I_SUB, records, span)?;
        let within = self.icmp(op::U_LESS_THAN_EQUAL, q, room)?;
        let in_records = self.and(fits, within)?;
        let in_range = self.select(Type::BOOL, has_stride, in_records, in_bytes)?;
        let offset_low = self.iop_imm(op::BITWISE_AND, offset, 3)?;
        let aligned = self.icmp(op::I_EQUAL, offset_low, zero)?;
        let in_range = self.and(in_range, aligned)?;

        let element = self.iop_imm(op::SHIFT_RIGHT_LOGICAL, offset, 2)?;
        let length = self.emit(op::ARRAY_LENGTH, ty_u32, &[variable, 0])?;
        let in_host = self.in_host(element, length, in_range)?;
        let usable = self.and(in_range, in_host)?;
        let usable = self.and(usable, same_base)?;
        let value = self.load_usable(variable, element, in_host, usable)?;
        let id = self.def_id(v);
        self.emit_to(op::COPY_OBJECT, u32_type, id, &[value]);
        Ok(())
    }

    /// `interp::eval::float_min_max` into `id`: a NaN operand yields the
    /// other (the first when both are), two zeros combine their signs so
    /// that -0 < +0, else the smaller (or, for `max`, the larger) operand.
    /// Decided on the bits, as [`Self::float_compare`], so a device can't
    /// flush a denormal operand to a zero.
    fn float_min_max(&mut self, id: u32, max: bool, a: u32, b: u32) -> Result<(), Error> {
        // Selected as u32 bits, as an f32 `Op::Select` is.
        let u = Type::U32;
        let a = self.emit(op::BITCAST, u, &[a])?;
        let b = self.emit(op::BITCAST, u, &[b])?;
        let first = if max { FCmp::OGe } else { FCmp::OLt };
        let first = self.float_compare_bits(first, a, b)?;
        let pick = self.select(u, first, a, b)?;
        let either = self.iop(op::BITWISE_OR, a, b)?;
        let zeros = self.is_zero(either)?;
        let signed = if max { op::BITWISE_AND } else { op::BITWISE_OR };
        let signed_zero = self.iop(signed, a, b)?;
        let r = self.select(u, zeros, signed_zero, pick)?;
        let a_nan = self.is_nan(a)?;
        let r = self.select(u, a_nan, b, r)?;
        let b_nan = self.is_nan(b)?;
        let r = self.select(u, b_nan, a, r)?;
        let type_id = self.ty(Type::F32)?;
        self.emit_to(op::BITCAST, type_id, id, &[r]);
        Ok(())
    }

    /// Whether the f32 with `bits` is a NaN: an all-ones exponent and a
    /// nonzero fraction.
    fn is_nan(&mut self, bits: u32) -> Result<u32, Error> {
        let magnitude = self.iop_imm(op::BITWISE_AND, bits, 0x7FFF_FFFF)?;
        let inf = self.u32(0x7F80_0000)?;
        self.emit(op::U_GREATER_THAN, Type::BOOL, &[magnitude, inf])
    }

    /// Whether the f32 with `bits` is +0 or -0. Given two operands' bits
    /// ORed, whether both are.
    fn is_zero(&mut self, bits: u32) -> Result<u32, Error> {
        let magnitude = self.iop_imm(op::BITWISE_AND, bits, 0x7FFF_FFFF)?;
        let zero = self.u32(0)?;
        self.emit(op::I_EQUAL, Type::BOOL, &[magnitude, zero])
    }

    /// The IEEE comparison `p` of f32 `a` and `b` as a bool, on their bits
    /// alone, so that denormals compare as themselves whatever the device's
    /// denormal mode: NaNs are unordered, the zeros equal, and other values
    /// ordered as their sign-magnitude bits mapped to unsigned keys.
    fn float_compare(&mut self, p: FCmp, a: u32, b: u32) -> Result<u32, Error> {
        let a = self.emit(op::BITCAST, Type::U32, &[a])?;
        let b = self.emit(op::BITCAST, Type::U32, &[b])?;
        self.float_compare_bits(p, a, b)
    }

    /// [`Self::float_compare`] of the f32 bits `a` and `b` (u32 ids).
    fn float_compare_bits(&mut self, p: FCmp, a: u32, b: u32) -> Result<u32, Error> {
        let a_nan = self.is_nan(a)?;
        let b_nan = self.is_nan(b)?;
        let unordered = self.emit(op::LOGICAL_OR, Type::BOOL, &[a_nan, b_nan])?;
        let same = self.emit(op::I_EQUAL, Type::BOOL, &[a, b])?;
        let either = self.iop(op::BITWISE_OR, a, b)?;
        let zeros = self.is_zero(either)?;
        let equal = self.emit(op::LOGICAL_OR, Type::BOOL, &[same, zeros])?;
        // A negative value's key is its bits inverted, a positive one's its
        // bits with the sign set: keys then order as the values do.
        let mut key = |bits| -> Result<u32, Error> {
            let sign = self.iop_imm(op::SHIFT_RIGHT_ARITHMETIC, bits, 31)?;
            let mask = self.iop_imm(op::BITWISE_OR, sign, 0x8000_0000)?;
            self.iop(op::BITWISE_XOR, bits, mask)
        };
        let (a_key, b_key) = (key(a)?, key(b)?);
        let not_equal = self.emit(op::LOGICAL_NOT, Type::BOOL, &[equal])?;
        let mut strictly = |opcode, x, y| -> Result<u32, Error> {
            let order = self.emit(opcode, Type::BOOL, &[x, y])?;
            self.and(order, not_equal)
        };
        let relation = match p {
            FCmp::Ord | FCmp::Uno => None,
            FCmp::OEq | FCmp::UEq => Some(equal),
            FCmp::ONe | FCmp::UNe => Some(not_equal),
            FCmp::OLt | FCmp::ULt => Some(strictly(op::U_LESS_THAN, a_key, b_key)?),
            FCmp::OGt | FCmp::UGt => Some(strictly(op::U_GREATER_THAN, a_key, b_key)?),
            FCmp::OLe | FCmp::ULe => {
                let less = strictly(op::U_LESS_THAN, a_key, b_key)?;
                Some(self.emit(op::LOGICAL_OR, Type::BOOL, &[less, equal])?)
            }
            FCmp::OGe | FCmp::UGe => {
                let greater = strictly(op::U_GREATER_THAN, a_key, b_key)?;
                Some(self.emit(op::LOGICAL_OR, Type::BOOL, &[greater, equal])?)
            }
        };
        let ordered = matches!(
            p,
            FCmp::Ord | FCmp::OEq | FCmp::ONe | FCmp::OLt | FCmp::OLe | FCmp::OGt | FCmp::OGe
        );
        match (relation, ordered) {
            (None, true) => self.emit(op::LOGICAL_NOT, Type::BOOL, &[unordered]),
            (None, false) => Ok(unordered),
            (Some(r), true) => {
                let not_unordered = self.emit(op::LOGICAL_NOT, Type::BOOL, &[unordered])?;
                self.and(not_unordered, r)
            }
            (Some(r), false) => self.emit(op::LOGICAL_OR, Type::BOOL, &[unordered, r]),
        }
    }

    /// Whether the host bound buffer `binding` at the base `(lo, hi)`.
    fn bound_at(&mut self, binding: u32, lo: u32, hi: u32) -> Result<u32, Error> {
        let bound_word = self.interface.buffer_base_word(binding);
        let bound_lo = self.control_word(bound_word)?;
        let bound_hi = self.control_word(bound_word + 1)?;
        let same_lo = self.icmp(op::I_EQUAL, bound_lo, lo)?;
        let same_hi = self.icmp(op::I_EQUAL, bound_hi, hi)?;
        self.and(same_lo, same_hi)
    }

    /// Whether a dword at byte `offset` fits in `size` bytes, without
    /// wrapping: `size >= 4 && offset <= size - 4`.
    fn dword_fits(&mut self, offset: u32, size: u32) -> Result<u32, Error> {
        let four = self.u32(4)?;
        let fits = self.icmp(op::U_GREATER_THAN_EQUAL, size, four)?;
        let room = self.iop(op::I_SUB, size, four)?;
        let within = self.icmp(op::U_LESS_THAN_EQUAL, offset, room)?;
        self.and(fits, within)
    }

    /// Whether word `element` is inside a binding of `length` words; where
    /// it is not but `needed` holds, sets `BINDING_RANGE`.
    fn in_host(&mut self, element: u32, length: u32, needed: u32) -> Result<u32, Error> {
        let in_host = self.icmp(op::U_LESS_THAN, element, length)?;
        let not_host = self.emit(op::LOGICAL_NOT, Type::BOOL, &[in_host])?;
        let missing = self.and(needed, not_host)?;
        self.flag(missing, status::BINDING_RANGE)?;
        Ok(in_host)
    }

    /// Word `element` of buffer `variable` where `usable`, else 0, reading
    /// word 0 where it is outside the binding (`in_host` is false).
    fn load_usable(
        &mut self,
        variable: u32,
        element: u32,
        in_host: u32,
        usable: u32,
    ) -> Result<u32, Error> {
        let zero = self.u32(0)?;
        let safe = self.select(Type::U32, in_host, element, zero)?;
        let word = self.load_word(variable, safe)?;
        self.select(Type::U32, usable, word, zero)
    }

    // ---- LDS ----

    /// The private variable of pixel LDS access `v`'s slot.
    fn slot_variable(&self, v: Value) -> u32 {
        let slots = self.lane_slots.as_ref().expect("pixel lane slots");
        self.slot_variables[slots.slot[&v]]
    }

    /// The workgroup array holding the dispatch's LDS, declared on first use
    /// and zero-initialized, as the interpreter's LDS starts. A mesh
    /// module's LDS has no initializer: the guest's LDS is undefined at
    /// launch (contract §9.3), and an initializer would need
    /// `shaderZeroInitializeWorkgroupMemory`.
    fn lds_variable(&mut self) -> Result<u32, Error> {
        if let Some(id) = self.lds {
            return Ok(id);
        }
        let array = self.type_key(TypeKey::Array(Type::U32, self.lds_words))?;
        let pointer = self.pointer(storage::WORKGROUP, array)?;
        let id = self.fresh();
        if self.mesh.is_some() {
            inst(
                &mut self.globals,
                op::VARIABLE,
                &[pointer, id, storage::WORKGROUP],
            );
        } else {
            let zero = self.fresh();
            inst(&mut self.globals, op::CONSTANT_NULL, &[array, zero]);
            inst(
                &mut self.globals,
                op::VARIABLE,
                &[pointer, id, storage::WORKGROUP, zero],
            );
        }
        self.variables.push(id);
        self.interface.lds_bytes = 4 * self.lds_words;
        self.lds = Some(id);
        Ok(id)
    }

    /// Whether the dword holding byte `addr` lies inside the allocation, a
    /// pointer to it (to word 0 when it does not) and its index. The
    /// allocation must not be empty.
    fn lds_word(&mut self, addr: u32) -> Result<(u32, u32, u32), Error> {
        let variable = self.lds_variable()?;
        let index = self.iop_imm(op::SHIFT_RIGHT_LOGICAL, addr, 2)?;
        let words = self.u32(self.lds_words)?;
        let inside = self.icmp(op::U_LESS_THAN, index, words)?;
        let zero = self.u32(0)?;
        let safe = self.select(Type::U32, inside, index, zero)?;
        let u32_type = self.ty(Type::U32)?;
        let pointer_type = self.pointer(storage::WORKGROUP, u32_type)?;
        let pointer = self.fresh();
        self.emit_to(op::ACCESS_CHAIN, pointer_type, pointer, &[variable, safe]);
        Ok((inside, pointer, index))
    }

    /// The dword holding byte `addr`, or 0 past the allocation.
    fn lds_read(&mut self, addr: u32) -> Result<u32, Error> {
        let zero = self.u32(0)?;
        if self.lds_words == 0 {
            return Ok(zero);
        }
        let (inside, pointer, _) = self.lds_word(addr)?;
        let u32_type = self.ty(Type::U32)?;
        let word = self.fresh();
        self.emit_to(op::LOAD, u32_type, word, &[pointer]);
        self.select(Type::U32, inside, word, zero)
    }

    /// `LdsLoad`, as the interpreter's `ds_read`: each dword at `addr + 4k`
    /// (wrapping), or the byte or half-word at `addr` within its dword, zero-
    /// or sign-extended. Every lane reads, whatever EXEC holds.
    fn lds_load(&mut self, v: Value, access: Access, args: &[u32]) -> Result<(), Error> {
        let t = self.f.ty(v);
        let addr = args[0];
        let parts = match access {
            Access::Dwords(n) if (1..=4).contains(&n) && t == Type::u32xn(n.into()) => {
                let mut parts = Vec::with_capacity(n.into());
                for k in 0..u32::from(n) {
                    let at = self.iop_imm(op::I_ADD, addr, 4 * k)?;
                    parts.push(self.lds_read(at)?);
                }
                parts
            }
            Access::U8 | Access::I8 | Access::U16 | Access::I16 if t == Type::U32 => {
                let word = self.lds_read(addr)?;
                let bits = 8 * access.bytes();
                let byte = self.iop_imm(op::BITWISE_AND, addr, 3)?;
                let shift = self.iop_imm(op::SHIFT_LEFT_LOGICAL, byte, 3)?;
                let value = self.iop(op::SHIFT_RIGHT_LOGICAL, word, shift)?;
                let value = self.iop_imm(op::BITWISE_AND, value, (1 << bits) - 1)?;
                let value = if matches!(access, Access::I8 | Access::I16) {
                    let up = self.iop_imm(op::SHIFT_LEFT_LOGICAL, value, 32 - bits)?;
                    self.iop_imm(op::SHIFT_RIGHT_ARITHMETIC, up, 32 - bits)?
                } else {
                    value
                };
                vec![value]
            }
            _ => return Err(self.unsupported(v)),
        };
        let type_id = self.ty(t)?;
        let opcode = if parts.len() == 1 {
            op::COPY_OBJECT
        } else {
            op::COMPOSITE_CONSTRUCT
        };
        let id = self.def_id(v);
        self.emit_to(opcode, type_id, id, &parts);
        Ok(())
    }

    /// `LdsStore`, as the interpreter's `ds_write`, for active lanes: whole
    /// dwords are stored, and a byte or half-word replaces only its bits with
    /// an atomic compare-exchange loop, so that other lanes' bytes of the
    /// same dword survive and a byte that several lanes store ends up as one
    /// lane's. Stores past the allocation are dropped. Subgroup barriers
    /// before and after it order it with the wave's other LDS accesses, as
    /// the guest wave's lockstep does.
    fn lds_store(&mut self, v: Value, access: Access, args: &[u32]) -> Result<(), Error> {
        let (addr, data, exec) = (args[0], args[1], args[2]);
        let data_type = self.f.ty(self.f.args(v)[1]);
        let n = match access {
            Access::Dwords(n) if (1..=4).contains(&n) && data_type == Type::u32xn(n.into()) => n,
            Access::U8 | Access::I8 | Access::U16 | Access::I16 if data_type == Type::U32 => 0,
            _ => return Err(self.unsupported(v)),
        };
        if self.lds_words == 0 {
            return Ok(());
        }
        self.control_barrier(words::SCOPE_SUBGROUP)?;
        if n == 0 {
            let (inside, pointer, _) = self.lds_word(addr)?;
            let write = self.and(inside, exec)?;
            let bits = 8 * access.bytes();
            self.guarded(write, |e| {
                let byte = e.iop_imm(op::BITWISE_AND, addr, 3)?;
                let shift = e.iop_imm(op::SHIFT_LEFT_LOGICAL, byte, 3)?;
                let ones = e.u32((1 << bits) - 1)?;
                let mask = e.iop(op::SHIFT_LEFT_LOGICAL, ones, shift)?;
                let keep = e.emit(op::NOT, Type::U32, &[mask])?;
                let moved = e.iop(op::SHIFT_LEFT_LOGICAL, data, shift)?;
                let value = e.iop(op::BITWISE_AND, moved, mask)?;
                e.replace_bits(pointer, keep, value)
            })?;
        }
        for k in 0..u32::from(n) {
            let word = if n == 1 {
                data
            } else {
                self.extract(Type::U32, data, k)?
            };
            let at = self.iop_imm(op::I_ADD, addr, 4 * k)?;
            let (inside, pointer, _) = self.lds_word(at)?;
            let write = self.and(inside, exec)?;
            self.guarded(write, |e| {
                inst(&mut e.body, op::STORE, &[pointer, word]);
                Ok(())
            })?;
        }
        self.control_barrier(words::SCOPE_SUBGROUP)
    }

    /// `LdsAtomic` on a dword, as the interpreter's: active lanes whose dword
    /// lies inside the allocation apply the operation in lane order, each
    /// getting the value it replaced; other lanes get 0. `ordered_lds` keeps
    /// the whole instruction in one wavefront-wide order across addresses.
    /// Within the selected wave, the lanes of a dword, lowest first, fold
    /// their operations from its value, and the lowest of them stores the
    /// result with a compare-exchange. The retained retry is conservative:
    /// ordered phases prevent other waves from changing the dword during it.
    /// Subgroup barriers order it with the wave's other LDS accesses.
    ///
    /// `slot_args` holds the operands of each slot; the lanes of every slot
    /// take part in one guest lane order, and each slot gets its results.
    /// Under `Paired` the leader is a guest lane, its host invocation (the
    /// host lane `leader & 31`) performs the memory accesses, through a
    /// pointer built from the dword index every lane shares.
    fn lds_atomic(
        &mut self,
        v: Value,
        op_: AtomicOp,
        slot_args: &[Vec<u32>],
    ) -> Result<Vec<u32>, Error> {
        let n = slot_args.len();
        let mut addrs = Vec::with_capacity(n);
        let mut data = Vec::with_capacity(n);
        let mut cmps = Vec::with_capacity(n);
        let mut execs = Vec::with_capacity(n);
        for args in slot_args {
            let (cmp, exec) = match args[..] {
                [_, _, cmp, exec] => (Some(cmp), exec),
                [_, _, exec] => (None, exec),
                _ => return Err(self.unsupported(v)),
            };
            addrs.push(args[0]);
            data.push(args[1]);
            cmps.push(cmp);
            execs.push(exec);
        }
        let cmps: Option<Vec<u32>> = cmps.into_iter().collect();
        let zero = self.u32(0)?;
        if self.lds_words == 0 {
            return Ok(vec![zero; n]);
        }
        self.control_barrier(words::SCOPE_SUBGROUP)?;
        let (mut pointers, mut indices, mut writes) = (Vec::new(), Vec::new(), Vec::new());
        for (&addr, &exec) in addrs.iter().zip(&execs) {
            let (inside, pointer, index) = self.lds_word(addr)?;
            pointers.push(pointer);
            indices.push(index);
            writes.push(self.and(inside, exec)?);
        }
        let lane = self.builtins().lane;
        let lanes = self.builtins().lanes;
        let false_id = self.constant(Type::BOOL, 0)?;
        let (b, u) = (Type::BOOL, Type::U32);
        // State: each slot's pending flag, then each slot's result.
        let mut initial: Vec<(Type, u32)> = writes.iter().map(|&w| (b, w)).collect();
        initial.extend((0..n).map(|_| (u, zero)));
        // One iteration per dword that pending lanes update.
        let groups = self.while_loop(
            &initial,
            |e, s| e.wave_any(&s[..n]),
            |e, s| {
                let (pending, results) = s.split_at(n);
                let mask = e.wave_ballot(pending)?;
                let leader = e.lowest_lane(mask)?;
                let word = e.wave_read(&indices, leader)?;
                let (host_leader, pointer) = if n == 1 {
                    (leader, pointers[0])
                } else {
                    let host_leader = e.iop_imm(op::BITWISE_AND, leader, 31)?;
                    let addr = e.iop_imm(op::SHIFT_LEFT_LOGICAL, word, 2)?;
                    let (_, pointer, _) = e.lds_word(addr)?;
                    (host_leader, pointer)
                };
                let mut mine = Vec::with_capacity(n);
                for (&index, &pending) in indices.iter().zip(pending) {
                    let same = e.icmp(op::I_EQUAL, index, word)?;
                    mine.push(e.and(pending, same)?);
                }
                let group = e.wave_ballot(&mine)?;
                let leads = e.icmp(op::I_EQUAL, lane, host_leader)?;
                let loaded = e.guarded_value(leads, zero, |e| {
                    let scope = e.u32(words::SCOPE_WORKGROUP)?;
                    let relaxed = e.u32(words::SEMANTICS_RELAXED)?;
                    e.emit(op::ATOMIC_LOAD, Type::U32, &[pointer, scope, relaxed])
                })?;
                let first = e.broadcast(loaded, host_leader)?;
                // Until the leader's compare-exchange sees the folded value.
                let mut attempt_state = vec![(u, first), (b, false_id)];
                attempt_state.extend((0..n).map(|_| (u, zero)));
                let attempts = e.while_loop(
                    &attempt_state,
                    |e, s| e.emit(op::LOGICAL_NOT, Type::BOOL, &[s[1]]),
                    |e, s| {
                        let expected = s[0];
                        let lo = e.extract(Type::U32, group, 0)?;
                        let hi = e.extract(Type::U32, group, 1)?;
                        // The group's lanes in order, each folding its data.
                        let mut fold_state = vec![(u, lo), (u, hi), (u, expected)];
                        fold_state.extend((0..n).map(|_| (u, zero)));
                        let folded = e.while_loop(
                            &fold_state,
                            |e, s| e.any_bits(s[0], s[1]),
                            |e, s| {
                                let (lo, hi, value) = (s[0], s[1], s[2]);
                                let pair =
                                    e.emit(op::COMPOSITE_CONSTRUCT, Type::U32X2, &[lo, hi])?;
                                let next = e.lowest_lane(pair)?;
                                let d = e.wave_read(&data, next)?;
                                let c = match &cmps {
                                    Some(cmps) => Some(e.wave_read(cmps, next)?),
                                    None => None,
                                };
                                let mut state = Vec::with_capacity(3 + n);
                                // Clears the lowest bit of (lo, hi).
                                let in_lo = e.icmp(op::I_NOT_EQUAL, lo, zero)?;
                                let lo_less = e.iop_imm(op::I_SUB, lo, 1)?;
                                let lo_less = e.iop(op::BITWISE_AND, lo, lo_less)?;
                                let hi_less = e.iop_imm(op::I_SUB, hi, 1)?;
                                let hi_less = e.iop(op::BITWISE_AND, hi, hi_less)?;
                                state.push(e.select(Type::U32, in_lo, lo_less, lo)?);
                                state.push(e.select(Type::U32, in_lo, hi, hi_less)?);
                                state.push(e.atomic_value(op_, value, d, c)?);
                                for (slot, &before) in s[3..].iter().enumerate() {
                                    let turn = e.icmp(op::I_EQUAL, lanes[slot], next)?;
                                    state.push(e.select(Type::U32, turn, value, before)?);
                                }
                                Ok(state)
                            },
                        )?;
                        let value = folded[2];
                        let seen = e.guarded_value(leads, zero, |e| {
                            let scope = e.u32(words::SCOPE_WORKGROUP)?;
                            let relaxed = e.u32(words::SEMANTICS_RELAXED)?;
                            e.emit(
                                op::ATOMIC_COMPARE_EXCHANGE,
                                Type::U32,
                                &[pointer, scope, relaxed, relaxed, value, expected],
                            )
                        })?;
                        let seen = e.broadcast(seen, host_leader)?;
                        let done = e.icmp(op::I_EQUAL, seen, expected)?;
                        let mut state = vec![seen, done];
                        state.extend_from_slice(&folded[3..]);
                        Ok(state)
                    },
                )?;
                let mut pendings = Vec::with_capacity(n);
                let mut next_results = Vec::with_capacity(n);
                for slot in 0..n {
                    let before = attempts[2 + slot];
                    next_results.push(e.select(Type::U32, mine[slot], before, results[slot])?);
                    let others = e.emit(op::LOGICAL_NOT, Type::BOOL, &[mine[slot]])?;
                    pendings.push(e.and(pending[slot], others)?);
                }
                pendings.extend(next_results);
                Ok(pendings)
            },
        )?;
        self.control_barrier(words::SCOPE_SUBGROUP)?;
        Ok(groups[n..].to_vec())
    }

    /// Performs one whole wave's LDS instruction at a time, in subgroup-id
    /// order, when several waves share this workgroup. All invocations must
    /// reach this site in the same dynamic order (`check_workgroup_sites` proves
    /// that before emission). Barriers outside the subgroup selection keep
    /// ordinary LDS observers from seeing a partially completed instruction.
    /// The finite turn loop has at most MAX_WORKGROUP_INVOCATIONS / 32 turns;
    /// no subgroup spins waiting for another subgroup to make progress.
    ///
    /// `body` returns `n` u32 results (one per slot); the turns are guest
    /// waves, one host subgroup each.
    fn ordered_lds(
        &mut self,
        n: usize,
        mut body: impl FnMut(&mut Self) -> Result<Vec<u32>, Error>,
    ) -> Result<Vec<u32>, Error> {
        let invocations: u32 = self.interface.local_size.iter().product();
        let waves = invocations.div_ceil(self.interface.wave_size);
        if waves == 1 {
            return body(self);
        }
        let zero = self.u32(0)?;
        let limit = self.u32(waves)?;
        let wave = self.compute_builtins().wave;
        self.control_barrier(words::SCOPE_WORKGROUP)?;
        let mut initial = vec![(Type::U32, zero)];
        initial.extend((0..n).map(|_| (Type::U32, zero)));
        let state = self.while_loop(
            &initial,
            |e, s| e.icmp(op::U_LESS_THAN, s[0], limit),
            |e, s| {
                let mine = e.icmp(op::I_EQUAL, wave, s[0])?;
                let results = e.guarded_values(mine, &s[1..], |e| body(e))?;
                e.control_barrier(words::SCOPE_WORKGROUP)?;
                let mut next = vec![e.iop_imm(op::I_ADD, s[0], 1)?];
                next.extend(results);
                Ok(next)
            },
        )?;
        Ok(state[1..].to_vec())
    }

    /// Whether any lane of the guest wave holds its slot's condition.
    fn wave_any(&mut self, conditions: &[u32]) -> Result<u32, Error> {
        let mask = self.wave_ballot(conditions)?;
        let lo = self.extract(Type::U32, mask, 0)?;
        let hi = self.extract(Type::U32, mask, 1)?;
        self.any_bits(lo, hi)
    }

    /// The guest wave's ballot (a `u32x2`) of each slot's condition: the
    /// subgroup's under `Native`, under `Paired` the 32-lane ballot of slot 0
    /// in word 0 and of slot 1 in word 1, under `LaneWave` the condition
    /// in bit 0, and under `QuadWave` quad lane k's condition in bit k.
    fn wave_ballot(&mut self, conditions: &[u32]) -> Result<u32, Error> {
        if self.quad_wave() {
            let one = self.u32(1)?;
            let zero = self.u32(0)?;
            let bit = self.select(Type::U32, conditions[0], one, zero)?;
            let mut mask = zero;
            for k in 0..4 {
                let lane = self.quad_broadcast(bit, k)?;
                let shifted = self.iop_imm(op::SHIFT_LEFT_LOGICAL, lane, k)?;
                mask = self.iop(op::BITWISE_OR, mask, shifted)?;
            }
            return self.emit(op::COMPOSITE_CONSTRUCT, Type::U32X2, &[mask, zero]);
        }
        if self.lane_wave() {
            let one = self.u32(1)?;
            let zero = self.u32(0)?;
            let bit = self.select(Type::U32, conditions[0], one, zero)?;
            return self.emit(op::COMPOSITE_CONSTRUCT, Type::U32X2, &[bit, zero]);
        }
        match conditions {
            [condition] => self.ballot(*condition),
            [low, high] => {
                let low = self.ballot(*low)?;
                let high = self.ballot(*high)?;
                let low = self.extract(Type::U32, low, 0)?;
                let high = self.extract(Type::U32, high, 0)?;
                self.emit(op::COMPOSITE_CONSTRUCT, Type::U32X2, &[low, high])
            }
            _ => unreachable!("one or two slots"),
        }
    }

    /// The 32-bit value of guest lane `lane` (below the wave size), given
    /// each slot's value. Under `Paired`, lane `l` is host lane `l & 31`'s
    /// value in slot `l >> 5`.
    fn wave_read(&mut self, values: &[u32], lane: u32) -> Result<u32, Error> {
        if self.quad_wave() {
            // Lanes past the quad do not exist; the caller flags the read.
            // Every invocation runs all four broadcasts, so a lane that
            // differs between invocations (a quad permute) is still read in
            // quad-uniform control flow.
            let mut value = self.u32(0)?;
            for k in 0..4 {
                let read = self.quad_broadcast(values[0], k)?;
                let index = self.u32(k)?;
                let this = self.icmp(op::I_EQUAL, lane, index)?;
                value = self.select(Type::U32, this, read, value)?;
            }
            return Ok(value);
        }
        if self.lane_wave() {
            // Lanes past lane 0 do not exist; the caller flags the read.
            let zero = self.u32(0)?;
            let own = self.icmp(op::I_EQUAL, lane, zero)?;
            return self.select(Type::U32, own, values[0], zero);
        }
        match values {
            [value] => self.broadcast(*value, lane),
            [low, high] => {
                let host = self.iop_imm(op::BITWISE_AND, lane, 31)?;
                let low = self.broadcast(*low, host)?;
                let high = self.broadcast(*high, host)?;
                let half = self.iop_imm(op::BITWISE_AND, lane, 32)?;
                let zero = self.u32(0)?;
                let upper = self.icmp(op::I_NOT_EQUAL, half, zero)?;
                self.select(Type::U32, upper, high, low)
            }
            _ => unreachable!("one or two slots"),
        }
    }

    /// Emits `while condition(state) { state = body(state) }` as a structured
    /// loop over values of the given types, starting from their initial
    /// ids, and returns the final state. The condition must be uniform in
    /// the subgroup when the body holds subgroup operations.
    fn while_loop(
        &mut self,
        initial: &[(Type, u32)],
        mut condition: impl FnMut(&mut Self, &[u32]) -> Result<u32, Error>,
        mut body: impl FnMut(&mut Self, &[u32]) -> Result<Vec<u32>, Error>,
    ) -> Result<Vec<u32>, Error> {
        let entry = self.current;
        let [header, block, continue_block, merge] = [(); 4].map(|_| self.fresh());
        let next: Vec<u32> = initial.iter().map(|_| self.fresh()).collect();
        inst(&mut self.body, op::BRANCH, &[header]);
        self.start_block(header);
        let mut state = Vec::with_capacity(initial.len());
        for (&(t, first), &later) in initial.iter().zip(&next) {
            let type_id = self.ty(t)?;
            let id = self.fresh();
            inst(
                &mut self.body,
                op::PHI,
                &[type_id, id, first, entry, later, continue_block],
            );
            state.push(id);
        }
        let go = condition(self, &state)?;
        inst(
            &mut self.body,
            op::LOOP_MERGE,
            &[merge, continue_block, words::CONTROL_NONE],
        );
        inst(&mut self.body, op::BRANCH_CONDITIONAL, &[go, block, merge]);
        self.start_block(block);
        let values = body(self, &state)?;
        inst(&mut self.body, op::BRANCH, &[continue_block]);
        self.start_block(continue_block);
        for ((&(t, _), &later), value) in initial.iter().zip(&next).zip(values) {
            let type_id = self.ty(t)?;
            self.emit_to(op::COPY_OBJECT, type_id, later, &[value]);
        }
        inst(&mut self.body, op::BRANCH, &[header]);
        self.start_block(merge);
        Ok(state)
    }

    /// Whether the lane mask `(lo, hi)` is not empty.
    fn any_bits(&mut self, lo: u32, hi: u32) -> Result<u32, Error> {
        let either = self.iop(op::BITWISE_OR, lo, hi)?;
        let zero = self.u32(0)?;
        self.icmp(op::I_NOT_EQUAL, either, zero)
    }

    /// The lowest lane of a non-empty lane mask (a `u32x2`).
    fn lowest_lane(&mut self, mask: u32) -> Result<u32, Error> {
        let lo = self.extract(Type::U32, mask, 0)?;
        let hi = self.extract(Type::U32, mask, 1)?;
        let low = self.find_lsb(lo)?;
        let high = self.find_lsb(hi)?;
        let high = self.iop_imm(op::I_ADD, high, 32)?;
        let zero = self.u32(0)?;
        let in_lo = self.icmp(op::I_NOT_EQUAL, lo, zero)?;
        self.select(Type::U32, in_lo, low, high)
    }

    /// The 32-bit `value` of subgroup lane `lane`, a shuffle, since the
    /// lane is not a constant.
    fn broadcast(&mut self, value: u32, lane: u32) -> Result<u32, Error> {
        self.capabilities
            .insert(capability::GROUP_NON_UNIFORM_SHUFFLE);
        self.interface.shuffle = true;
        let scope = self.u32(words::SCOPE_SUBGROUP)?;
        self.emit(
            op::GROUP_NON_UNIFORM_SHUFFLE,
            Type::U32,
            &[scope, value, lane],
        )
    }

    /// `interp::atomic`'s new value for `DsFAdd` or one of [`LDS_ATOMICS`].
    fn atomic_value(
        &mut self,
        op_: AtomicOp,
        old: u32,
        data: u32,
        cmp: Option<u32>,
    ) -> Result<u32, Error> {
        let u = Type::U32;
        let extra = || cmp.expect("the operation has a second data operand");
        Ok(match op_ {
            AtomicOp::Swap => data,
            AtomicOp::CmpSwap => {
                let equal = self.icmp(op::I_EQUAL, old, extra())?;
                self.select(u, equal, data, old)?
            }
            AtomicOp::Add => self.iop(op::I_ADD, old, data)?,
            AtomicOp::Sub => self.iop(op::I_SUB, old, data)?,
            AtomicOp::RSub => self.iop(op::I_SUB, data, old)?,
            AtomicOp::SMin | AtomicOp::SMax | AtomicOp::UMin | AtomicOp::UMax => {
                let instruction = match op_ {
                    AtomicOp::SMin => glsl::S_MIN,
                    AtomicOp::SMax => glsl::S_MAX,
                    AtomicOp::UMin => glsl::U_MIN,
                    _ => glsl::U_MAX,
                };
                self.emit(op::EXT_INST, u, &[self.glsl, instruction, old, data])?
            }
            AtomicOp::And => self.iop(op::BITWISE_AND, old, data)?,
            AtomicOp::Or => self.iop(op::BITWISE_OR, old, data)?,
            AtomicOp::Xor => self.iop(op::BITWISE_XOR, old, data)?,
            AtomicOp::Inc => {
                let wraps = self.icmp(op::U_GREATER_THAN_EQUAL, old, data)?;
                let next = self.iop_imm(op::I_ADD, old, 1)?;
                let zero = self.u32(0)?;
                self.select(u, wraps, zero, next)?
            }
            AtomicOp::Dec => {
                let zero = self.u32(0)?;
                let empty = self.icmp(op::I_EQUAL, old, zero)?;
                let above = self.icmp(op::U_GREATER_THAN, old, data)?;
                let wraps = self.emit(op::LOGICAL_OR, Type::BOOL, &[empty, above])?;
                let next = self.iop_imm(op::I_SUB, old, 1)?;
                self.select(u, wraps, data, next)?
            }
            AtomicOp::MaskOr => {
                let keep = self.emit(op::NOT, u, &[data])?;
                let kept = self.iop(op::BITWISE_AND, old, keep)?;
                self.iop(op::BITWISE_OR, kept, extra())?
            }
            AtomicOp::CSub | AtomicOp::Wrap => {
                let fits = self.icmp(op::U_GREATER_THAN_EQUAL, old, data)?;
                let less = self.iop(op::I_SUB, old, data)?;
                let otherwise = if op_ == AtomicOp::Wrap {
                    self.iop(op::I_ADD, old, extra())?
                } else {
                    self.u32(0)?
                };
                self.select(u, fits, less, otherwise)?
            }
            AtomicOp::FCmpSwap => {
                let equal = self.float_compare_bits(FCmp::OEq, old, extra())?;
                self.select(u, equal, data, old)?
            }
            AtomicOp::DsFAdd {
                flush_inputs,
                flush_result,
            } => self.ds_add_f32(old, data, flush_inputs, flush_result)?,
            AtomicOp::DsFMin | AtomicOp::DsFMax => {
                self.ds_float_min_max(old, data, op_ == AtomicOp::DsFMax)?
            }
            _ => unreachable!("types_supported admits DsFAdd and LDS_ATOMICS only"),
        })
    }

    /// `x | 0x0040_0000`: the NaN `x` quieted.
    fn quiet(&mut self, x: u32) -> Result<u32, Error> {
        self.iop_imm(op::BITWISE_OR, x, 0x0040_0000)
    }

    /// `interp::ds_add_f32`: denormals flushed to a signed zero as `flush_*`
    /// says, a NaN operand returned quieted (`data` first), and an invalid
    /// sum stored as 0xFFC00000. The sum is the software f32 add's, on the
    /// bits.
    fn ds_add_f32(
        &mut self,
        old: u32,
        data: u32,
        flush_inputs: bool,
        flush_result: bool,
    ) -> Result<u32, Error> {
        let u = Type::U32;
        let flush = |e: &mut Self, x: u32, on: bool| -> Result<u32, Error> {
            if !on {
                return Ok(x);
            }
            let exponent = e.iop_imm(op::BITWISE_AND, x, 0x7F80_0000)?;
            let zero = e.u32(0)?;
            let tiny = e.icmp(op::I_EQUAL, exponent, zero)?;
            let sign = e.iop_imm(op::BITWISE_AND, x, 0x8000_0000)?;
            e.select(u, tiny, sign, x)
        };
        let a = flush(self, old, flush_inputs)?;
        let b = flush(self, data, flush_inputs)?;
        let sum = self.float_arithmetic_bits(Op::FAdd, a, b)?;
        // An invalid sum is already 0xFFC00000.
        let r = flush(self, sum, flush_result)?;
        let old_nan = self.is_nan(old)?;
        let old_quiet = self.quiet(old)?;
        let r = self.select(u, old_nan, old_quiet, r)?;
        let data_nan = self.is_nan(data)?;
        let data_quiet = self.quiet(data)?;
        self.select(u, data_nan, data_quiet, r)
    }

    /// `interp::ds_float_min_max`, on the bits: denormals order as zeros of
    /// their sign (positive ones just above +0), `min` keeps `src` on a tie,
    /// a NaN operand yields the other and a signaling NaN is returned
    /// quieted, the old value's first.
    fn ds_float_min_max(&mut self, old: u32, src: u32, max: bool) -> Result<u32, Error> {
        let u = Type::U32;
        let zero = self.u32(0)?;
        let one = self.u32(1)?;
        // (NaN, signaling NaN, an unsigned key that orders the values).
        let classify = |e: &mut Self, bits: u32| -> Result<(u32, u32, u32), Error> {
            let nan = e.is_nan(bits)?;
            let quiet_bit = e.iop_imm(op::BITWISE_AND, bits, 0x0040_0000)?;
            let unquiet = e.icmp(op::I_EQUAL, quiet_bit, zero)?;
            let signaling = e.and(nan, unquiet)?;
            let abs = e.iop_imm(op::BITWISE_AND, bits, 0x7FFF_FFFF)?;
            let smallest_normal = e.u32(0x0080_0000)?;
            let tiny = e.icmp(op::U_LESS_THAN, abs, smallest_normal)?;
            let sign = e.iop_imm(op::BITWISE_AND, bits, 0x8000_0000)?;
            let positive = e.icmp(op::I_EQUAL, sign, zero)?;
            let nonzero = e.icmp(op::I_NOT_EQUAL, abs, zero)?;
            let above_zero = e.and(positive, nonzero)?;
            let tiny_key = e.select(u, above_zero, one, sign)?;
            let key = e.select(u, tiny, tiny_key, bits)?;
            let top = e.iop_imm(op::BITWISE_AND, key, 0x8000_0000)?;
            let negative = e.icmp(op::I_NOT_EQUAL, top, zero)?;
            let flipped = e.emit(op::NOT, u, &[key])?;
            let raised = e.iop_imm(op::BITWISE_OR, key, 0x8000_0000)?;
            let key = e.select(u, negative, flipped, raised)?;
            Ok((nan, signaling, key))
        };
        let (l_nan, l_signaling, l_key) = classify(self, old)?;
        let (r_nan, r_signaling, r_key) = classify(self, src)?;
        let choose = if max {
            self.icmp(op::U_GREATER_THAN, r_key, l_key)?
        } else {
            self.icmp(op::U_LESS_THAN_EQUAL, r_key, l_key)?
        };
        let result = self.select(u, choose, src, old)?;
        let result = self.select(u, l_nan, src, result)?;
        let result = self.select(u, r_nan, old, result)?;
        let src_quiet = self.quiet(src)?;
        let result = self.select(u, r_signaling, src_quiet, result)?;
        let old_quiet = self.quiet(old)?;
        self.select(u, l_signaling, old_quiet, result)
    }

    /// `LdsAppend`, as the interpreter's: one atomic add (or subtract) of
    /// `count` to the counter dword for the wave, by its lowest launched lane
    /// (EXEC doesn't matter, as in `interp`),
    /// whose old value every lane gets; past the allocation the counter is
    /// untouched and 0 returned. Subgroup barriers order it with the wave's
    /// other LDS accesses.
    fn lds_append(&mut self, consume: bool, args: &[u32]) -> Result<u32, Error> {
        let (addr, count) = (args[0], args[1]);
        let u32_type = self.ty(Type::U32)?;
        let zero = self.u32(0)?;
        if self.lds_words == 0 {
            return Ok(zero);
        }
        self.control_barrier(words::SCOPE_SUBGROUP)?;
        let (inside, pointer, _) = self.lds_word(addr)?;
        let scope = self.u32(words::SCOPE_SUBGROUP)?;
        let elected = self.emit(op::GROUP_NON_UNIFORM_ELECT, Type::BOOL, &[scope])?;
        let add = self.and(elected, inside)?;
        let old = self.guarded_value(add, zero, |e| {
            let opcode = if consume {
                op::ATOMIC_I_SUB
            } else {
                op::ATOMIC_I_ADD
            };
            let scope = e.u32(words::SCOPE_WORKGROUP)?;
            let relaxed = e.u32(words::SEMANTICS_RELAXED)?;
            e.emit(opcode, Type::U32, &[pointer, scope, relaxed, count])
        })?;
        self.capabilities
            .insert(capability::GROUP_NON_UNIFORM_BALLOT);
        let result = self.fresh();
        self.emit_to(
            op::GROUP_NON_UNIFORM_BROADCAST_FIRST,
            u32_type,
            result,
            &[scope, old],
        );
        self.control_barrier(words::SCOPE_SUBGROUP)?;
        Ok(result)
    }

    /// GLSL `FindILsb` of a 32-bit word.
    fn find_lsb(&mut self, word: u32) -> Result<u32, Error> {
        self.emit(
            op::EXT_INST,
            Type::U32,
            &[self.glsl, glsl::FIND_I_LSB, word],
        )
    }

    /// Runs `body` where `condition` holds, and returns its value there and
    /// `otherwise` elsewhere.
    fn guarded_value(
        &mut self,
        condition: u32,
        otherwise: u32,
        body: impl FnOnce(&mut Self) -> Result<u32, Error>,
    ) -> Result<u32, Error> {
        let values = self.guarded_values(condition, &[otherwise], |e| Ok(vec![body(e)?]))?;
        Ok(values[0])
    }

    /// Runs `body` where `condition` holds, and returns its u32 values there
    /// and `otherwise` elsewhere.
    fn guarded_values(
        &mut self,
        condition: u32,
        otherwise: &[u32],
        body: impl FnOnce(&mut Self) -> Result<Vec<u32>, Error>,
    ) -> Result<Vec<u32>, Error> {
        let entry = self.current;
        let (mut values, mut end) = (Vec::new(), 0);
        self.guarded(condition, |e| {
            values = body(e)?;
            end = e.current;
            Ok(())
        })?;
        debug_assert_eq!(values.len(), otherwise.len());
        let u32_type = self.ty(Type::U32)?;
        let mut ids = Vec::with_capacity(values.len());
        for (&value, &other) in values.iter().zip(otherwise) {
            let id = self.fresh();
            inst(
                &mut self.body,
                op::PHI,
                &[u32_type, id, value, end, other, entry],
            );
            ids.push(id);
        }
        Ok(ids)
    }

    /// Atomically sets the workgroup word at `pointer` to
    /// `(old & keep) | value`, retrying until no other invocation changed it
    /// in between. Each retry follows another invocation's success, so the
    /// loop ends.
    fn replace_bits(&mut self, pointer: u32, keep: u32, value: u32) -> Result<(), Error> {
        let scope = self.u32(words::SCOPE_WORKGROUP)?;
        let relaxed = self.u32(words::SEMANTICS_RELAXED)?;
        let first = self.emit(op::ATOMIC_LOAD, Type::U32, &[pointer, scope, relaxed])?;
        let false_id = self.constant(Type::BOOL, 0)?;
        self.while_loop(
            &[(Type::U32, first), (Type::BOOL, false_id)],
            |e, s| e.emit(op::LOGICAL_NOT, Type::BOOL, &[s[1]]),
            |e, s| {
                let expected = s[0];
                let kept = e.iop(op::BITWISE_AND, expected, keep)?;
                let new = e.iop(op::BITWISE_OR, kept, value)?;
                let seen = e.emit(
                    op::ATOMIC_COMPARE_EXCHANGE,
                    Type::U32,
                    &[pointer, scope, relaxed, relaxed, new, expected],
                )?;
                let done = e.icmp(op::I_EQUAL, seen, expected)?;
                Ok(vec![seen, done])
            },
        )?;
        Ok(())
    }

    /// Waits for the invocations of `scope` and orders their LDS accesses.
    fn control_barrier(&mut self, scope: u32) -> Result<(), Error> {
        let scope = self.u32(scope)?;
        let semantics =
            self.u32(words::SEMANTICS_ACQUIRE_RELEASE | words::SEMANTICS_WORKGROUP_MEMORY)?;
        inst(
            &mut self.body,
            op::CONTROL_BARRIER,
            &[scope, scope, semantics],
        );
        Ok(())
    }
}

/// The 32-bit LDS atomic operations lowered besides `DsFAdd` (which carries
/// its flush flags): the integer ones and those of `ds_cmpst_f32` and
/// `ds_min_f32`/`ds_max_f32`, which keep `interp`'s flushing and NaN rules.
const LDS_ATOMICS: [AtomicOp; 20] = [
    AtomicOp::Swap,
    AtomicOp::CmpSwap,
    AtomicOp::Add,
    AtomicOp::Sub,
    AtomicOp::RSub,
    AtomicOp::SMin,
    AtomicOp::SMax,
    AtomicOp::UMin,
    AtomicOp::UMax,
    AtomicOp::And,
    AtomicOp::Or,
    AtomicOp::Xor,
    AtomicOp::Inc,
    AtomicOp::Dec,
    AtomicOp::MaskOr,
    AtomicOp::CSub,
    AtomicOp::Wrap,
    AtomicOp::FCmpSwap,
    AtomicOp::DsFMin,
    AtomicOp::DsFMax,
];

/// Fails with [`Error::SkippableBarrier`] or [`Error::SkippableAtomic`] unless
/// every invocation reaches each workgroup synchronization site: a barrier,
/// or a multiwave LDS atomic/append. Its block must dominate every exit an
/// invocation can reach (a guest return, an unreachable block, or a loop header's injected
/// iteration-limit return), and no loop may reach it. O(v + e log b + k*x)
/// time and O(v + b + e) memory for v values, b blocks, e edges, k sites
/// and x exit sites (including loop headers).
fn check_workgroup_sites(f: &Function, multiwave: bool) -> Result<(), Error> {
    let sites: Vec<(usize, Value)> = f
        .order
        .iter()
        .flat_map(|&b| {
            f.block(b)
                .insts
                .iter()
                .filter(|&&v| {
                    f.op(v) == Op::Barrier
                        || multiwave
                            && matches!(f.op(v), Op::LdsAtomic { .. } | Op::LdsAppend { .. })
                })
                .map(move |&v| (b.index(), v))
        })
        .collect();
    if sites.is_empty() {
        return Ok(());
    }
    let succs = crate::ssa::build::block_successors(f);
    let entry = f.entry.index();
    let dominance = dom::Dominance::new(&dom::dominators(&succs, entry), entry);
    // A structured merge nothing branches to (an unreachable block the
    // structurizer adds) never runs, so it is not an exit.
    let mut reachable = vec![false; f.blocks.len()];
    reachable[entry] = true;
    let mut stack = vec![entry];
    while let Some(b) = stack.pop() {
        for &s in &succs[b] {
            if !reachable[s] {
                reachable[s] = true;
                stack.push(s);
            }
        }
    }
    let exits: Vec<usize> = f
        .order
        .iter()
        .filter(|&&b| {
            matches!(f.block(b).merge, Merge::Loop { .. })
                || matches!(
                    f.block(b).term,
                    Terminator::Return | Terminator::Unreachable
                )
        })
        .map(|b| b.index())
        .filter(|&b| reachable[b])
        .collect();
    // Loop headers, where the bound is checked, and every block after one.
    let mut after_loop = vec![false; f.blocks.len()];
    let mut stack: Vec<usize> = f
        .order
        .iter()
        .filter(|&&b| matches!(f.block(b).merge, Merge::Loop { .. }))
        .map(|b| b.index())
        .collect();
    for &header in &stack {
        after_loop[header] = true;
    }
    while let Some(b) = stack.pop() {
        for &s in &succs[b] {
            if !after_loop[s] {
                after_loop[s] = true;
                stack.push(s);
            }
        }
    }
    for (block, value) in sites {
        if after_loop[block] || !exits.iter().all(|&e| dominance.dominates(block, e)) {
            return Err(if f.op(value) == Op::Barrier {
                Error::SkippableBarrier { value: value.0 }
            } else {
                Error::SkippableAtomic { value: value.0 }
            });
        }
    }
    Ok(())
}

/// The register type of an `n`-dword raw buffer access.
fn dwords(n: u8) -> Type {
    match n {
        1 => Type::U32,
        2 => Type::U32X2,
        3 => Type::U32X3,
        4 => Type::U32X4,
        _ => Type::Void,
    }
}

/// Whether a module of `stage` can hold `op`: workgroup memory and
/// synchronization and compute system values in compute only, and each
/// graphics stage's own inputs and exports: the vertex and instance index,
/// position and params in a vertex module; the fragment coordinate,
/// barycentrics, `HelperInvocation`, f32 attribute parameters and
/// uncompressed color (or null) exports in a pixel module. Lane operations
/// in every stage.
fn stage_supports(stage: Stage, op: Op) -> bool {
    // A mesh workgroup is shaped as a compute one: every lane of its waves
    // exists, and the waves share LDS and barriers.
    let workgroup = matches!(stage, Stage::Compute | Stage::Geometry);
    let compute = stage == Stage::Compute;
    let geometry = stage == Stage::Geometry;
    match op {
        // Every stage has a wave lowering: a vertex invocation is a
        // one-lane wave (`LaneWave`) and a pixel quad a four-lane wave
        // (`QuadWave`).
        Op::LaneId | Op::Ballot | Op::InverseBallot | Op::ReadLane | Op::Shuffle => {
            matches!(
                stage,
                Stage::Compute | Stage::Vertex | Stage::Pixel | Stage::Geometry
            )
        }
        // The host allocates a vertex's output space itself.
        Op::SendMessage { message } => {
            (stage == Stage::Vertex || geometry) && message == GS_ALLOC_REQ
        }
        // Pixel: per-lane private slots (`lane_slots`).
        Op::LdsLoad { .. } | Op::LdsStore { .. } | Op::SubgroupLdsBarrier => {
            matches!(stage, Stage::Compute | Stage::Pixel | Stage::Geometry)
        }
        Op::LdsAtomic { .. } | Op::LdsAppend { .. } | Op::Barrier => workgroup,
        Op::SystemValue(value) => match value {
            SystemValue::LocalInvocationId(_)
            | SystemValue::WorkgroupId(_)
            | SystemValue::GlobalInvocationId(_)
            | SystemValue::LocalInvocationIndex => compute,
            SystemValue::SubgroupId | SystemValue::LanePresent => workgroup,
            SystemValue::GsTgInfo | SystemValue::MergedWaveInfo => geometry,
            SystemValue::NggVgpr(k) => {
                geometry && k < crate::translate::TranslateOptions::NGG_LAUNCH_VGPRS
            }
            SystemValue::VertexIndex | SystemValue::InstanceIndex => stage == Stage::Vertex,
            // Read only by its primitive export (`check_passthrough`).
            SystemValue::NggPrimitive => stage == Stage::Vertex,
            SystemValue::FragCoord(c) => stage == Stage::Pixel && c < 4,
            SystemValue::HelperInvocation => stage == Stage::Pixel,
            SystemValue::Barycentric(n) => stage == Stage::Pixel && n < 4,
            _ => false,
        },
        // The passthrough primitive, whose format `check_passthrough` checks.
        Op::Export(e) if stage == Stage::Vertex && e.target == PRIM_TARGET => true,
        // Partly enabled exports would leave components Vulkan calls
        // undefined.
        // Mesh: pos0 and params in full, `exp prim` with its one component.
        Op::Export(e) if geometry => {
            !e.compressed
                && match e.target {
                    12 | 32..64 => e.enable == 0xF,
                    20 => e.enable & 1 != 0,
                    _ => false,
                }
        }
        Op::Export(e) => {
            !e.compressed
                && (e.enable == 0xF || e.target == 9)
                && match stage {
                    Stage::Vertex => e.target == 12 || (!e.done && (32..64).contains(&e.target)),
                    Stage::Pixel => e.target < 8 || e.target == 9,
                    _ => false,
                }
        }
        // Attributes 32 and up are past the 32 output locations a vertex
        // module has for params.
        Op::InterpParam { attr, chan, param } => {
            stage == Stage::Pixel
                && attr < 32
                && chan < 4
                && matches!(param, InterpParam::P0 | InterpParam::P10 | InterpParam::P20)
        }
        _ => true,
    }
}

/// The passthrough NGG rules of [`emit_vertex`], with the reason
/// [`Error::Passthrough`] names when one fails:
///
/// - the launch primitive ([`SystemValue::NggPrimitive`]) is read only as the
///   x component of exactly one primitive export, unmodified;
/// - that export is one done dword, in the entry block, with EXEC folded to
///   true;
/// - the function sends `GS_ALLOC_REQ` exactly once, in the entry block, with
///   M0 folded to one vertex and one primitive ([`PASSTHROUGH_ALLOC`]);
/// - a function without the launch primitive has no primitive export and
///   sends no `GS_ALLOC_REQ`.
///
/// O(n) time for n values.
fn check_passthrough(function: &Function) -> Result<(), Error> {
    let fail = |reason| Err(Error::Passthrough(reason));
    let primitive = |v: Value| function.op(v) == Op::SystemValue(SystemValue::NggPrimitive);
    let (mut reads, mut exports, mut allocations) = (false, 0, 0);
    for &block in &function.order {
        for &v in &function.block(block).insts {
            let data = function.value(v);
            reads |= primitive(v);
            if let Op::SendMessage {
                message: GS_ALLOC_REQ,
            } = data.op
            {
                allocations += 1;
                if block != function.entry
                    || function.as_const(data.args[0]) != Some(u64::from(PASSTHROUGH_ALLOC))
                {
                    return fail(
                        "GS_ALLOC_REQ is not one vertex and one primitive in the entry block",
                    );
                }
            }
            let export = match data.op {
                Op::Export(e) if e.target == PRIM_TARGET => Some(e),
                _ => None,
            };
            if let Some(e) = export {
                exports += 1;
                if !primitive(data.args[0]) {
                    return fail("the primitive export is not the launch primitive, unmodified");
                }
                if e.compressed || e.enable != 1 || !e.done {
                    return fail("the primitive export is not one done dword");
                }
                if block != function.entry || function.as_const(data.args[4]) != Some(1) {
                    return fail("the primitive export is not unconditional in the entry block");
                }
            }
            // The export's disabled components y, z and w may name it too
            // (its enable mask is x only); its EXEC and any other value's
            // operands may not.
            let others = if export.is_some() {
                &data.args[4..]
            } else {
                &data.args[..]
            };
            if others.iter().any(|&a| primitive(a)) {
                return fail("the launch primitive is read other than by its export");
            }
        }
    }
    // An export's x is the launch primitive (checked above), so an export
    // implies a read.
    match (reads, exports, allocations) {
        (false, 0, 0) | (true, 1, 1) => Ok(()),
        (true, 0, _) => fail("the launch primitive is not exported"),
        (true, 1, _) => fail("a passthrough primitive without exactly one GS_ALLOC_REQ"),
        (true, _, _) => fail("the primitive is exported more than once"),
        (false, _, _) => fail("GS_ALLOC_REQ without a passthrough launch primitive"),
    }
}

/// Whether `op` writes memory, or a mesh export its lane's outputs, once per
/// active lane. `Paired` emits such a write in both slots even when its
/// operands are wave-uniform.
fn per_lane_write(op: Op) -> bool {
    matches!(
        op,
        Op::BufferStore { .. }
            | Op::GlobalStore { .. }
            | Op::ScratchStore { .. }
            | Op::LdsStore { .. }
            | Op::GdsStore { .. }
            | Op::Export(_)
    )
}

/// Whether `op`'s result type `t` and operand types `a` are ones its lowering
/// handles with the interpreter's meaning. Vector arithmetic is rejected: the
/// interpreter computes only its first component. Lane reads take 32-bit
/// values only, since other types need `shaderSubgroupExtendedTypes`.
fn types_supported(op: Op, t: Type, a: &[Type]) -> bool {
    let scalar_int = |x: Type| x.is_int() && !x.is_vector();
    let all_t = |xs: &[Type]| xs.iter().all(|&x| x == t);
    let component = |x: Type| x.scalar().map(Type::Scalar);
    match op {
        Op::ScalarLoad { .. } => t == Type::U32 && a == [Type::U64],
        Op::ScalarBufferLoad { .. } => t == Type::U32 && a == [Type::u32xn(4), Type::U32],
        Op::IAdd
        | Op::ISub
        | Op::IMul
        | Op::UDiv
        | Op::UMod
        | Op::SMin
        | Op::SMax
        | Op::UMin
        | Op::UMax
        | Op::UMulHi
        | Op::SMulHi => a.len() == 2 && scalar_int(t) && all_t(a),
        Op::INeg | Op::BitReverse => a.len() == 1 && scalar_int(t) && all_t(a),
        Op::And | Op::Or | Op::Xor => a.len() == 2 && (scalar_int(t) || t.is_bool()) && all_t(a),
        Op::Not => a.len() == 1 && (scalar_int(t) || t.is_bool()) && all_t(a),
        Op::Shl | Op::LShr | Op::AShr => {
            matches!(a, [x, amount] if *x == t && scalar_int(*amount)) && scalar_int(t)
        }
        Op::Select => matches!(a, [c, x, y] if c.is_bool() && *x == t && *y == t),
        Op::Pick => matches!(a, [index, rest @ ..] if scalar_int(*index) && all_t(rest)),
        Op::Construct => {
            t.is_vector()
                && a.len() == t.components() as usize
                && a.iter().all(|&x| Some(x) == component(t))
        }
        Op::Extract(i) => {
            matches!(a, [x] if x.is_vector() && u32::from(i) < x.components() && Some(t) == component(*x))
        }
        Op::Insert(i) => {
            t.is_vector()
                && u32::from(i) < t.components()
                && matches!(a, [x, part] if *x == t && Some(*part) == component(t))
        }
        Op::Bitcast => matches!(a, [x] if x.bits() == t.bits() && t != Type::Void),
        Op::UConvert | Op::SConvert => matches!(a, [x] if scalar_int(*x)) && scalar_int(t),
        Op::ICmp(_) => {
            t.is_bool() && matches!(a, [x, y] if x == y && (scalar_int(*x) || x.is_bool()))
        }
        Op::IAddCarry | Op::ISubBorrow => t == Type::U32X2 && a == [Type::U32; 2],
        Op::BitCount => t == Type::U32 && matches!(a, [Type::U32 | Type::U64]),
        Op::FindLsb | Op::FindUMsb | Op::FindSMsb => t == Type::U32 && a == [Type::U32],
        Op::BitFieldUExtract | Op::BitFieldSExtract => t == Type::U32 && a == [Type::U32; 3],
        Op::BitFieldInsert => t == Type::U32 && a == [Type::U32; 4],
        Op::ReadLane | Op::Shuffle => t == Type::U32 && a == [Type::U32; 2],
        Op::LaneId => t == Type::U32 && a.is_empty(),
        Op::Export(_) => {
            t == Type::Void
                && matches!(a, [Type::U32, Type::U32, Type::U32, Type::U32, x] if x.is_bool())
        }
        Op::InterpParam { .. } => t == Type::F32 && a.is_empty(),
        Op::SendMessage { .. } => t == Type::Void && a == [Type::U32],
        Op::Ballot => t == Type::U32X2 && a == [Type::BOOL],
        Op::InverseBallot => t.is_bool() && a == [Type::U32; 2],
        Op::LdsLoad { .. } => a == [Type::U32, Type::BOOL],
        // 32-bit operations; 64-bit ones would need LDS aliased as 64-bit
        // words (VK_KHR_workgroup_memory_explicit_layout) and
        // shaderSharedInt64Atomics.
        Op::LdsAtomic { op } => {
            let supported = matches!(op, AtomicOp::DsFAdd { .. }) || LDS_ATOMICS.contains(&op);
            let second = matches!(
                op,
                AtomicOp::CmpSwap | AtomicOp::FCmpSwap | AtomicOp::MaskOr | AtomicOp::Wrap
            );
            let data = if second { 2 } else { 1 };
            supported
                && t == Type::U32
                && a.len() == 2 + data
                && a[..1 + data].iter().all(|&x| x == Type::U32)
                && a[1 + data] == Type::BOOL
        }
        Op::LdsAppend { .. } => t == Type::U32 && a == [Type::U32; 2],
        Op::FAdd | Op::FSub | Op::FMul | Op::FMin | Op::FMax => {
            t == Type::F32 && a == [Type::F32; 2]
        }
        Op::FFma => t == Type::F32 && a == [Type::F32; 3],
        Op::FNeg | Op::FAbs | Op::FFloor | Op::FCeil | Op::FTrunc | Op::FRoundEven => {
            t == Type::F32 && a == [Type::F32]
        }
        Op::FCmp(_) => t.is_bool() && a == [Type::F32; 2],
        Op::FToS | Op::FToU => t == Type::U32 && a == [Type::F32],
        Op::SToF(Rounding::Rte) | Op::UToF(Rounding::Rte) => t == Type::F32 && a == [Type::U32],
        // Vulkan doesn't round these exactly, and the RTZ conversions need a
        // rounding mode Vulkan allows only for 16-bit results.
        Op::FDiv
        | Op::FSqrt
        | Op::FInvSqrt
        | Op::FRcp
        | Op::FExp2
        | Op::FLog2
        | Op::FSin
        | Op::FCos
        | Op::FLdexp
        | Op::FConvert(_)
        | Op::SToF(_)
        | Op::UToF(_) => false,
        Op::LdsStore { .. } => matches!(a, [Type::U32, _, Type::BOOL]),
        // `(desc, vindex, voffset, soffset, [data,] exec)`, as `buffer` reads them.
        Op::BufferLoad {
            data: BufferData::Raw(Access::Dwords(n)),
            ..
        } => t == dwords(n) && a == [Type::U32X4, Type::U32, Type::U32, Type::U32, Type::BOOL],
        Op::BufferStore {
            data: BufferData::Raw(Access::Dwords(n)),
            ..
        } => {
            t == Type::Void
                && matches!(a, [Type::U32X4, Type::U32, Type::U32, Type::U32, d, Type::BOOL] if *d == dwords(n))
        }
        // The remaining operations check their own types when lowered.
        _ => true,
    }
}

#[cfg(test)]
mod integration_tests {
    use super::status;

    #[test]
    fn diagnostics_have_distinct_single_bits_across_stages() {
        let flags = [
            status::BINDING_RANGE,
            status::WAVE_LAYOUT,
            status::ABSENT_LANE,
            status::BINDING_BASE,
            status::UNDEFINED,
            status::LOOP_LIMIT,
            status::ABSENT_ACCESS,
            status::HELPER_WRITE,
            status::MESH_ALLOCATION,
            status::MESH_INDEX,
            status::MESH_LAUNCH,
        ];
        let mut used = 0;
        for flag in flags {
            assert!(flag.is_power_of_two());
            assert_eq!(used & flag, 0, "diagnostic bits overlap");
            used |= flag;
        }
    }
}
