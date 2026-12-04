// SPDX-License-Identifier: GPL-2.0-only

//! A cache of lowered SPIR-V modules over canonical guest memory.
//!
//! A module is a pure function of the code bytes, the translation options and
//! the lowering (stage, workgroup size and LDS, or the module part of a
//! draw's NGG stage with its mesh lowering). The cache keeps, per code
//! address, the code [`Snapshot`] and the variants (options and lowerings)
//! compiled from it, and reuses them while the snapshot is current: same
//! mapping, unchanged backing version. After a write, an alias write or a
//! remap, the code is captured again. Unchanged bytes revalidate the variants
//! without compiling; changed bytes, or another range at the address, evict
//! every variant there. Nothing is guessed: a variant is only returned for
//! bytes equal to the ones it was compiled from. A failed compilation leaves
//! no retained source on a failed first compilation. Retention is bounded by
//! a configurable variant count (128 by default). At capacity, new variants
//! compile normally without being retained; existing hits still work.
//!
//! Descriptors are not part of a module. The emitter reads each buffer base,
//! user-data word and flattened-table word from the run's control binding,
//! and checks each V# base against the bound one, so a descriptor change
//! needs no new module: [`crate::memory::materialize`] (or the resource
//! materialization cache, which misses on any changed word) resolves the new
//! descriptors for the same module.
//!
//! A variant's key is its code, options, lowering and [`COMPILER_VERSION`].
//! [`ModuleCache::module_measured`] also times each compile stage; the plain
//! [`ModuleCache::module`] adds no clock reads to the compiler's own phase
//! timings.

use crate::hash::HashMap;
use crate::ir_types::{Program, VCC_HI, VCC_LO};
use crate::memory::{self, Identity, Snapshot};
use crate::mesh::{MeshLowering, MeshShape};
use crate::resources::{ResourcePlanError, ScalarValueGraph, ShaderResourcePlan, ShaderStage};
use crate::spirv::{self, Module};
use crate::ssa::Stage;
use crate::translate::{FloatMode, InputValue, TranslateOptions};
use crate::wave::WaveLowering;
use nw_gpu::ngg::{ExportFormat, NggModule, OutputPrimitive, PolygonMode, PositionSpace, WaveSize};
use nw_memory::{ByteRange, Mapping, Memory};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The version of the compiler's output, part of every module's key, so that a
/// module is never reused by a compiler that would produce a different one.
///
/// Bump it in any change that can change, for the same code bytes, options
/// and lowering, the decoded program, the IR, the resource plan, the emitted
/// SPIR-V or its interface: decoding, translation, optimization, planning or
/// emission semantics. Rejecting input that used to compile also needs a
/// bump, so that no cache keeps serving the module it used to produce. Only
/// changes with identical output for every input that compiled before, and
/// that reject only input that already failed, need none. Persistent or
/// shipped caches must key on it too.
///
/// Version 2 covers the explicit wave lowering, NGG mesh interface and
/// status bits, and stricter mesh input checks.
pub const COMPILER_VERSION: u32 = 2;

/// How a function is lowered: the emitter and its parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lowering {
    Compute {
        local_size: [u32; 3],
        lds_bytes: u32,
        /// The device's selection ([`crate::wave::select`]). With the guest
        /// wave size and local size (already in the key), it determines the
        /// host subgroup and workgroup shape, so two devices that select
        /// different lowerings never share a variant.
        wave: WaveLowering,
    },
    Vertex,
    Pixel,
    /// An NGG primitive shader lowered to a mesh shader (#88), keyed on the
    /// module part of the draw's decoded stage (contract §9.12) and the
    /// mesh lowering: the wave lowering (`Native` with its host subgroup
    /// size) and the waves per subgroup, which fix the mesh local size
    /// `[W, waves, 1]`, the declared output limits and `T_max = waves * W`.
    /// Subgroup limits and the input primitive type only shape the
    /// subgroups the host forms, so they are not in the key.
    /// [`ModuleCache::module`] runs [`check_mesh`] and
    /// [`check_mesh_lowering`] first.
    Mesh {
        ngg: NggModule,
        mesh: MeshLowering,
    },
}

/// A lowered module and the resource plan its bindings follow.
#[derive(Debug)]
pub struct Lowered {
    pub plan: ShaderResourcePlan,
    pub module: Module,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModuleCacheStatistics {
    /// Lookups whose code snapshot was current and that found their variant.
    pub hits: u64,
    /// Lookups whose snapshot was stale, but whose code bytes were unchanged
    /// and that found their variant.
    pub revalidated: u64,
    /// Lookups that compiled.
    pub misses: u64,
    /// Variants dropped because the code at their address changed.
    pub evicted: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Memory(memory::Error),
    /// Initial SGPRs do not match the layout that resource planning models.
    UserDataLayout,
    Plan(ResourcePlanError),
    Emit(spirv::Error),
    /// A mesh lowering of a translation whose stage is not geometry.
    NggStage(Stage),
    /// The translation's wave size differs from the NGG stage's
    /// `GS_W32_EN` wave size.
    NggWaveSize {
        options: u32,
        registers: u32,
    },
    /// The translation's float mode differs from `SPI_SHADER_PGM_RSRC1_GS`.
    NggFloatMode {
        options: FloatMode,
        registers: FloatMode,
    },
    /// The translation reads more user-data SGPRs than `RSRC2_GS` loads.
    NggUserData {
        options: u32,
        registers: u8,
    },
    /// A decoded NGG field outside what the mesh lowering supports (contract
    /// v1 policy); `field` names it, or the undecoded register its lowering
    /// needs (`PA_SU_POINT_SIZE`, value 0, for a point list).
    MeshPolicy {
        field: &'static str,
        value: u32,
    },
    /// A mesh request whose initial registers or EXEC are not the NGG launch
    /// of [`TranslateOptions::ngg`]: user data at s8, s2/s3, v0..v8.
    NggLaunch,
    /// A wave lowering the mesh emitter does not implement: only `Native`
    /// with the stage's wave size, and `Paired` for wave64 stages, are.
    MeshLowering(WaveLowering),
    /// A wave count per subgroup outside `1..=256 / W`.
    MeshWaves(u32),
}

/// How a lookup was served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Served {
    /// Warm: the code snapshot was current and held the variant.
    Hit,
    /// Warm after a write or remap: the captured code bytes were unchanged
    /// and held the variant.
    Revalidated,
    /// Cold: the variant was compiled.
    Compiled,
}

/// One measured lookup ([`ModuleCache::module_measured`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Measurement {
    /// Warm (a hit or a revalidation) or cold (a compilation).
    pub served: Served,
    /// The whole lookup.
    pub total: Duration,
    /// Capturing the code again, comparing it with the cached bytes and
    /// replacing or evicting the cached entry; zero while its snapshot is
    /// current. The currency check itself is not included.
    pub capture: Duration,
    /// The compile stages, exactly when the lookup compiled.
    pub stages: Option<Stages>,
}

/// The time and size of each stage of one compilation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stages {
    /// Checking the options and decoding the captured code within its
    /// budgets.
    pub decode: Duration,
    /// Building, verifying and optimizing the IR, including any jump-table
    /// re-decode and starting and joining the large-stack thread it runs on.
    pub ir: Duration,
    /// The compiler's own [`crate::translate::PHASES`] within `ir`: the IR
    /// work without the thread start.
    pub phases: Duration,
    /// Resource planning, including starting and joining the large-stack
    /// thread it runs on.
    pub plan: Duration,
    /// SPIR-V emission.
    pub emit: Duration,
    /// Guest instructions the first decode found. A jump-table re-decode in
    /// the IR stage can add instructions that are not counted here.
    pub guest_instructions: usize,
    /// IR blocks before optimization (after translation).
    pub ir_blocks_before_opt: usize,
    /// IR blocks after optimization.
    pub ir_blocks: usize,
    /// IR instructions before optimization (after SSA construction).
    pub ir_instructions_before_opt: usize,
    /// IR instructions after optimization.
    pub ir_instructions: usize,
    /// The emitted module's size in 32-bit words.
    pub spirv_words: usize,
}

struct Variant {
    compiler: u32,
    options: TranslateOptions,
    lowering: Lowering,
    lowered: Arc<Lowered>,
}

/// One code object and the variants compiled from it.
struct Code {
    source: Snapshot,
    variants: Vec<Variant>,
}

/// Lowered modules by the address of their code.
pub struct ModuleCache {
    codes: HashMap<u64, Code>,
    variants: usize,
    statistics: ModuleCacheStatistics,
    capacity: usize,
    /// [`COMPILER_VERSION`]; a field so that tests can change it.
    compiler: u32,
}

impl Default for ModuleCache {
    fn default() -> Self {
        Self::with_capacity(128)
    }
}

impl ModuleCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Retain at most `capacity` variants and therefore at most that many
    /// code snapshots. Zero disables retention. Compiler input budgets still
    /// apply to every miss; modules held by callers are outside this bound.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            codes: HashMap::default(),
            variants: 0,
            statistics: ModuleCacheStatistics::default(),
            capacity,
            compiler: COMPILER_VERSION,
        }
    }

    /// Release retained modules and sources, preserving lifetime statistics.
    pub fn clear(&mut self) {
        self.statistics.evicted += self.variants as u64;
        self.codes.clear();
        self.variants = 0;
    }

    pub fn statistics(&self) -> ModuleCacheStatistics {
        self.statistics
    }

    /// Cached variants.
    pub fn len(&self) -> usize {
        self.variants
    }

    pub fn is_empty(&self) -> bool {
        self.variants == 0
    }

    /// The module for the code at `range` of `mapping`, translated with
    /// `options` and lowered as `lowering`: cached while the code is
    /// unchanged, else compiled through [`memory::compile`].
    ///
    /// O(k) time for k variants at the address while its snapshot is current
    /// and `mapping` is the snapshot's; otherwise O(n + k) for n code bytes:
    /// one capture and one comparison. A miss adds one compilation.
    pub fn module(
        &mut self,
        memory: &Memory,
        mapping: Mapping,
        range: ByteRange,
        options: &TranslateOptions,
        lowering: Lowering,
    ) -> Result<Arc<Lowered>, Error> {
        self.lookup(memory, mapping, range, options, lowering, None)
            .map(|(lowered, _)| lowered)
    }

    /// [`Self::module`], with how the lookup was served and the time of each
    /// stage: the same lookup, plus O(1) clock reads per stage. A failed
    /// lookup returns only its error.
    pub fn module_measured(
        &mut self,
        memory: &Memory,
        mapping: Mapping,
        range: ByteRange,
        options: &TranslateOptions,
        lowering: Lowering,
    ) -> Result<(Arc<Lowered>, Measurement), Error> {
        let begin = Instant::now();
        let mut measurement = Measurement {
            served: Served::Compiled,
            total: Duration::ZERO,
            capture: Duration::ZERO,
            stages: None,
        };
        let (lowered, served) = self.lookup(
            memory,
            mapping,
            range,
            options,
            lowering,
            Some(&mut measurement),
        )?;
        measurement.served = served;
        measurement.total = begin.elapsed();
        Ok((lowered, measurement))
    }

    /// [`Self::module`] and how it was served, recording the capture and
    /// compile stages into `measurement` when given.
    fn lookup(
        &mut self,
        memory: &Memory,
        mapping: Mapping,
        range: ByteRange,
        options: &TranslateOptions,
        lowering: Lowering,
        mut measurement: Option<&mut Measurement>,
    ) -> Result<(Arc<Lowered>, Served), Error> {
        let start = range.start().0;
        let current = self.codes.get(&start).is_some_and(|code| {
            let identity = code.source.identity();
            identity.mapping == mapping
                && identity.range == range
                && code.source.is_current(memory).unwrap_or(false)
        });
        if !current {
            let begin = measurement.is_some().then(Instant::now);
            // The code may have changed: capture it again.
            let source = Snapshot::capture(memory, mapping, range).map_err(Error::Memory)?;
            self.adopt(source);
            if let (Some(measurement), Some(begin)) = (measurement.as_deref_mut(), begin) {
                measurement.capture = begin.elapsed();
            }
        }
        let code = self
            .codes
            .get_mut(&start)
            .expect("present or just inserted");
        if let Some(lowered) = code.variant(self.compiler, options, lowering) {
            let (count, served) = if current {
                (&mut self.statistics.hits, Served::Hit)
            } else {
                (&mut self.statistics.revalidated, Served::Revalidated)
            };
            *count += 1;
            return Ok((lowered.clone(), served));
        }
        let stages = measurement.map(|measurement| measurement.stages.insert(Stages::default()));
        let lowered = match lower(code.source.clone(), options, lowering, stages) {
            Ok(lowered) => Arc::new(lowered),
            Err(error) => {
                if code.variants.is_empty() {
                    self.codes.remove(&start);
                }
                return Err(error);
            }
        };
        self.statistics.misses += 1;
        self.retain(start, options, lowering, lowered.clone());
        Ok((lowered, Served::Compiled))
    }

    /// Makes `source` the snapshot of the code at its address: unchanged
    /// bytes keep the variants there, changed bytes (or another range) evict
    /// them. O(n + k) for n code bytes and k variants evicted.
    fn adopt(&mut self, source: Snapshot) {
        let start = source.identity().range.start().0;
        match self.codes.get_mut(&start) {
            Some(code) if code.source.bytes() == source.bytes() => code.source = source,
            _ => {
                self.evict(start);
                self.codes.insert(
                    start,
                    Code {
                        source,
                        variants: Vec::new(),
                    },
                );
            }
        }
    }

    /// Drops the code at `start` and its variants. O(k).
    fn evict(&mut self, start: u64) {
        if let Some(old) = self.codes.remove(&start) {
            self.variants -= old.variants.len();
            self.statistics.evicted += old.variants.len() as u64;
        }
    }

    /// Retains `lowered` as a variant of the code at `start`, which is
    /// present, unless the cache is at capacity; a code left without
    /// variants is then dropped. O(o) for o option entries, amortized.
    fn retain(
        &mut self,
        start: u64,
        options: &TranslateOptions,
        lowering: Lowering,
        lowered: Arc<Lowered>,
    ) {
        let code = self.codes.get_mut(&start).expect("adopted code");
        if self.variants == self.capacity {
            if code.variants.is_empty() {
                self.codes.remove(&start);
            }
            return;
        }
        code.variants.push(Variant {
            compiler: self.compiler,
            options: options.clone(),
            lowering,
            lowered,
        });
        self.variants += 1;
    }

    /// The retained variant of the code at `range` whose snapshot is of
    /// `mapping`, with that snapshot's identity, so that the caller can check
    /// it is current without holding the cache. O(k * o).
    pub(crate) fn candidate(
        &self,
        mapping: Mapping,
        range: ByteRange,
        options: &TranslateOptions,
        lowering: Lowering,
    ) -> Option<(Identity, Arc<Lowered>)> {
        let code = self.codes.get(&range.start().0)?;
        let identity = code.source.identity();
        if identity.mapping != mapping || identity.range != range {
            return None;
        }
        Some((
            identity,
            code.variant(self.compiler, options, lowering)?.clone(),
        ))
    }

    /// Counts a lookup answered by [`Self::candidate`] whose snapshot was
    /// then found current.
    pub(crate) fn count_hit(&mut self) {
        self.statistics.hits += 1;
    }

    /// The retained variant for the freshly captured `source`, or `source`
    /// back. Unchanged bytes revalidate the code at its address; changed
    /// bytes evict it, unless its snapshot is newer than `source` (same
    /// backing, later version): an older capture never evicts newer code.
    /// No code is inserted, so a lookup that finds nothing retains nothing.
    /// O(n + k * o).
    pub(crate) fn revalidate(
        &mut self,
        source: Snapshot,
        options: &TranslateOptions,
        lowering: Lowering,
    ) -> Result<Arc<Lowered>, Snapshot> {
        let start = source.identity().range.start().0;
        let Some(code) = self.codes.get_mut(&start) else {
            return Err(source);
        };
        let newer = code.supersedes(&source);
        if code.source.bytes() != source.bytes() {
            if !newer {
                self.evict(start);
            }
            return Err(source);
        }
        let Some(lowered) = code.variant(self.compiler, options, lowering).cloned() else {
            if !newer {
                code.source = source.clone();
            }
            return Err(source);
        };
        if !newer {
            code.source = source;
        }
        self.statistics.revalidated += 1;
        Ok(lowered)
    }

    /// Counts a compilation and retains its `lowered` result, compiled from
    /// `source`, as [`Self::module`] retains a miss and under the same
    /// capacity. The caller checks that `source` is current first. Returns
    /// false, retaining nothing, if the code at the address has a newer
    /// snapshot of other bytes. O(n + k * o).
    pub(crate) fn publish(
        &mut self,
        source: Snapshot,
        options: &TranslateOptions,
        lowering: Lowering,
        lowered: Arc<Lowered>,
    ) -> bool {
        let start = source.identity().range.start().0;
        match self.codes.get(&start) {
            Some(code) if code.supersedes(&source) => {
                if code.source.bytes() != source.bytes() {
                    return false;
                }
            }
            _ => self.adopt(source),
        }
        self.statistics.misses += 1;
        let code = self.codes.get(&start).expect("present or just adopted");
        if code.variant(self.compiler, options, lowering).is_none() {
            self.retain(start, options, lowering, lowered);
        }
        true
    }
}

impl Code {
    /// Whether this code's snapshot is a later capture of the same backing
    /// than `source`. O(1).
    fn supersedes(&self, source: &Snapshot) -> bool {
        let (ours, theirs) = (self.source.identity(), source.identity());
        ours.backing == theirs.backing && ours.version > theirs.version
    }

    /// The variant for this compiler, options and lowering. O(k * o).
    fn variant(
        &self,
        compiler: u32,
        options: &TranslateOptions,
        lowering: Lowering,
    ) -> Option<&Arc<Lowered>> {
        self.variants
            .iter()
            .find(|v| v.compiler == compiler && v.options == *options && v.lowering == lowering)
            .map(|v| &v.lowered)
    }
}

/// `f` and its duration when `measured`; unmeasured, it reads no clock.
fn timed<T>(measured: bool, f: impl FnOnce() -> T) -> (T, Duration) {
    if !measured {
        return (f(), Duration::ZERO);
    }
    let begin = Instant::now();
    let value = f();
    (value, begin.elapsed())
}

/// The resource plan of `program` translated with `options`: its stage, and
/// its dense user data in consecutive SGPRs from one base register and
/// ending before VCC. The base is s0 for compute and pixel launches and s8
/// for a mesh or passthrough NGG launch
/// ([`TranslateOptions::ngg_passthrough`](crate::translate::TranslateOptions::ngg_passthrough)).
/// Entry EXEC words unknown to the host cannot supply a descriptor or prune
/// a branch.
pub fn plan(program: Program, options: &TranslateOptions) -> Result<ShaderResourcePlan, Error> {
    let mut user_data = 0;
    let mut base = None;
    let mut seen = [None; 128];
    for &(register, value) in &options.sgprs {
        if matches!(u32::from(register), VCC_LO | VCC_HI) {
            return Err(Error::UserDataLayout);
        }
        let Some(slot) = seen.get_mut(usize::from(register)) else {
            return Err(Error::UserDataLayout);
        };
        if slot.replace(value).is_some() {
            return Err(Error::UserDataLayout);
        }
        if let InputValue::UserData(i) = value {
            // Every user data word is at the same offset from its index.
            let at = u32::from(register).checked_sub(i);
            if at.is_none() || base.is_some_and(|b| Some(b) != at) {
                return Err(Error::UserDataLayout);
            }
            base = at;
            user_data = user_data.max(i + 1);
        }
    }
    let base = base.unwrap_or(0);
    for i in 0..user_data {
        if seen.get((base + i) as usize) != Some(&Some(InputValue::UserData(i))) {
            return Err(Error::UserDataLayout);
        }
    }
    let stage = match options.stage {
        Stage::Vertex => ShaderStage::Vertex,
        Stage::Pixel => ShaderStage::Pixel,
        _ => ShaderStage::Compute,
    };
    crate::stack::with_large_stack(|| {
        let graph = ScalarValueGraph::build_with_initial_exec(
            program,
            base,
            user_data,
            None,
            options.wave_size,
            Some(options.initial_exec),
        )?;
        ShaderResourcePlan::from_graph(graph, stage, 0)
    })
    .map_err(|_| Error::Memory(memory::Error::NoLargeStack))?
    .map_err(Error::Plan)
}

/// Compiles ([`memory::compile`]), plans and lowers the captured code,
/// recording each stage into `stages` when given.
pub(crate) fn lower(
    source: Snapshot,
    options: &TranslateOptions,
    lowering: Lowering,
    stages: Option<&mut Stages>,
) -> Result<Lowered, Error> {
    // The one match on the lowering: a mesh request is checked before
    // compiling.
    let emit: Box<dyn Fn(&crate::ssa::Function, &ShaderResourcePlan) -> _> = match lowering {
        Lowering::Compute {
            local_size,
            lds_bytes,
            wave,
        } => Box::new(move |function, plan| {
            spirv::emit_compute_lowered(function, plan, local_size, lds_bytes, wave)
        }),
        Lowering::Vertex => Box::new(spirv::emit_vertex),
        Lowering::Pixel => Box::new(spirv::emit_pixel),
        Lowering::Mesh { ngg, mesh } => {
            check_mesh(options, &ngg)?;
            let shape = check_mesh_lowering(&ngg, mesh)?;
            Box::new(move |function, plan| spirv::emit_mesh(function, plan, shape))
        }
    };
    let measured = stages.is_some();
    // The steps of `memory::compile`, timed separately: keep them in step.
    let (program, decode) = timed(measured, || {
        memory::check_options(options)?;
        memory::decode(&source)
    });
    let program = program.map_err(Error::Memory)?;
    let guest_instructions = program.instructions.len();
    let (compiled, ir) = timed(measured, || {
        memory::translate_program(source, program, options)
    });
    let compiled = compiled.map_err(Error::Memory)?;
    let (plan, plan_time) = timed(measured, || plan(compiled.program, options));
    let plan = plan?;
    let function = &compiled.compiled.function;
    let (module, emit) = timed(measured, || emit(function, &plan));
    let module = module.map_err(Error::Emit)?;
    if let Some(stages) = stages {
        let stats = &compiled.compiled.stats;
        *stages = Stages {
            decode,
            ir,
            phases: Duration::from_nanos(stats.phase_ns.iter().sum()),
            plan: plan_time,
            emit,
            guest_instructions,
            ir_blocks_before_opt: stats.ir_blocks,
            ir_blocks: function.order.len(),
            ir_instructions_before_opt: stats.instructions_before_opt,
            ir_instructions: stats.instructions,
            spirv_words: module.words().len(),
        };
    }
    Ok(Lowered { plan, module })
}

/// Whether a mesh request can be lowered. O(s) for s initial SGPR entries.
///
/// First the request must match the stage: a geometry translation in the
/// stage's wave size and float mode, reading no more user SGPRs than the
/// stage loads, with the launch registers of [`TranslateOptions::ngg`].
/// Then the stage must be inside the mesh lowering's v1 policy
/// (`docs/NGG_CONTRACT.md` §2.3, §9.2, §9.8-9.10; §9.8 includes
/// `VS_HALF_PACK`, `IDX0_EXPORT_FORMAT` other than 1COMP and the
/// `PA_CL_VTE_CNTL` shapes). The decoder
/// (`nw_gpu::ngg`) rejects only reserved, invalid or unmodelled hardware
/// state; this policy rejects what decodes but has no lowering yet, so it can
/// widen as the lowering grows.
/// The register a lowering of point lists needs (`check_mesh`).
const POINT_SIZE: &str = "PA_SU_POINT_SIZE";

pub fn check_mesh(options: &TranslateOptions, ngg: &NggModule) -> Result<(), Error> {
    if options.stage != Stage::Geometry {
        return Err(Error::NggStage(options.stage));
    }
    let policy = |field, value: u32| Err(Error::MeshPolicy { field, value });
    // §2.3: fast launch is a compute-like launch without connectivity.
    if ngg.fast_launch {
        return policy("GS_FAST_LAUNCH", 1);
    }
    // §9.2: the synthesised inputs are for wave64.
    if ngg.wave == WaveSize::Wave32 {
        return policy("GS_W32_EN", 1);
    }
    // §9.9: mesh has no rectangle primitive; edge flags can't be honoured.
    if ngg.output == OutputPrimitive::RectList {
        return policy("OUTPRIM_TYPE", 3);
    }
    if ngg.polygon_mode != PolygonMode::Disabled {
        return policy("POLY_MODE", 1);
    }
    // §9.10: swapping line endpoints for the provoking vertex reverses the
    // stipple.
    if ngg.line_stipple {
        return policy("LINE_STIPPLE_ENABLE", 1);
    }
    // §9.8: only uncompressed 4-component positions and per-vertex
    // parameters have a fixture.
    let exports = &ngg.exports;
    if exports.primitive_params != 0 {
        return policy("PRIM_EXPORT_COUNT", u32::from(exports.primitive_params));
    }
    // §9.8: unpacked parameters and a one-component `exp prim`.
    if exports.half_pack {
        return policy("VS_HALF_PACK", 1);
    }
    if exports.index != ExportFormat::OneComponent {
        return policy("IDX0_EXPORT_FORMAT", exports.index as u32);
    }
    if let Some(format) = exports
        .positions
        .iter()
        .find(|&&f| !matches!(f, ExportFormat::None | ExportFormat::FourComponents))
    {
        return policy("POS_EXPORT_FORMAT", *format as u32);
    }
    let outputs = &ngg.outputs;
    for (set, field) in [
        (outputs.render_target_index, "USE_VTX_RENDER_TARGET_INDX"),
        (outputs.viewport_index, "USE_VTX_VIEWPORT_INDX"),
        (outputs.edge_flag, "USE_VTX_EDGE_FLAG"),
        (outputs.vrs_rate, "USE_VTX_VRS_RATE"),
        (outputs.line_width, "USE_VTX_LINE_WIDTH"),
    ] {
        if set {
            return policy(field, 1);
        }
    }
    // §9.8: Mesa's clip and window shapes only.
    let Some(space) = ngg.transform.position_space() else {
        return policy("PA_CL_VTE_CNTL", 0);
    };
    // Slice 1 of the lowering: pos0 in clip space and per-vertex params.
    // Each other output needs its own lowering and fixture (§9.8).
    if space == PositionSpace::Window {
        return policy("PA_CL_VTE_CNTL", 0x300);
    }
    // A point's size comes from PA_SU_POINT_SIZE, which is not decoded: a
    // mesh point without a PointSize write has an undefined size, and a
    // constant 1.0 would fake the guest's.
    if ngg.output == OutputPrimitive::PointList {
        return policy(POINT_SIZE, 0);
    }
    // A mesh vertex is its Position: without pos0 every primitive is culled.
    if exports.positions[0] != ExportFormat::FourComponents {
        return policy("POS0_EXPORT_FORMAT", exports.positions[0] as u32);
    }
    for (k, field) in [
        "POS1_EXPORT_FORMAT",
        "POS2_EXPORT_FORMAT",
        "POS3_EXPORT_FORMAT",
        "POS4_EXPORT_FORMAT",
    ]
    .into_iter()
    .enumerate()
    {
        let format = exports.positions[k + 1];
        if format != ExportFormat::None {
            return policy(field, format as u32);
        }
    }
    for (value, field) in [
        (u32::from(outputs.clip_distances), "CLIP_DIST_ENA"),
        (u32::from(outputs.cull_distances), "CULL_DIST_ENA"),
        (u32::from(outputs.point_size), "USE_VTX_POINT_SIZE"),
        (u32::from(outputs.kill_flag), "USE_VTX_KILL_FLAG"),
        (u32::from(outputs.misc_vector), "VS_OUT_MISC_VEC_ENA"),
        (
            u32::from(outputs.clip_cull_vectors[0]),
            "VS_OUT_CCDIST0_VEC_ENA",
        ),
        (
            u32::from(outputs.clip_cull_vectors[1]),
            "VS_OUT_CCDIST1_VEC_ENA",
        ),
    ] {
        if value != 0 {
            return policy(field, value);
        }
    }

    if options.wave_size != ngg.wave.lanes() {
        return Err(Error::NggWaveSize {
            options: options.wave_size,
            registers: ngg.wave.lanes(),
        });
    }
    let registers = FloatMode::from(ngg.float);
    if options.float_mode != registers {
        return Err(Error::NggFloatMode {
            options: options.float_mode,
            registers,
        });
    }
    let user_data = options
        .sgprs
        .iter()
        .filter_map(|&(_, value)| match value {
            InputValue::UserData(i) => Some(i.saturating_add(1)),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    if user_data > u32::from(ngg.user_sgprs) {
        return Err(Error::NggUserData {
            options: user_data,
            registers: ngg.user_sgprs,
        });
    }
    // The mesh entry supplies exactly the hardware's launch registers.
    let launch = TranslateOptions::ngg(ngg);
    if options.sgprs != launch.sgprs
        || options.vgprs != launch.vgprs
        || options.initial_exec != launch.initial_exec
    {
        return Err(Error::NggLaunch);
    }
    Ok(())
}

/// Whether the mesh emitter implements `mesh` for `ngg`, which passed
/// [`check_mesh`], and the shape it emits. O(1).
///
/// `Native` with the stage's wave size and, for wave64 stages, `Paired` are
/// implemented ([`crate::mesh::select_mesh`]'s candidates); other lowerings
/// fail with [`Error::MeshLowering`]. The waves per subgroup must keep
/// `T_max = waves * W` within 256 threads (contract §6).
pub fn check_mesh_lowering(ngg: &NggModule, mesh: MeshLowering) -> Result<MeshShape, Error> {
    let lanes = ngg.wave.lanes();
    let implemented = match mesh.wave {
        WaveLowering::Native { subgroup } => subgroup == lanes,
        WaveLowering::Paired => lanes == 64,
        WaveLowering::QuadWave | WaveLowering::LaneWave => false,
    };
    if !implemented {
        return Err(Error::MeshLowering(mesh.wave));
    }
    if mesh.local_size(lanes).is_none() {
        return Err(Error::MeshWaves(mesh.waves));
    }
    MeshShape::new(ngg, mesh).ok_or(match ngg.output {
        OutputPrimitive::PointList => Error::MeshPolicy {
            field: POINT_SIZE,
            value: 0,
        },
        _ => Error::MeshPolicy {
            field: "OUTPRIM_TYPE",
            value: 3,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_memory::{GuestVa, Protection};

    #[test]
    fn public_plan_accepts_mesh_and_passthrough_user_data_at_s8() {
        let bytes = crate::testing::asm::S_ENDPGM.to_le_bytes();
        let code = crate::program::CodeSlice::new(0x1000, &bytes);
        for stage in [Stage::Geometry, Stage::Vertex] {
            let mut options = TranslateOptions::with_user_data(64, stage, 0);
            options.sgprs = vec![(8, InputValue::UserData(0)), (9, InputValue::UserData(1))];
            let (program, _) =
                crate::program::decode_segment(&code, code.base, Some(4), false).unwrap();
            assert!(plan(program, &options).is_ok(), "stage {stage:?}");
        }
    }

    #[test]
    fn public_plan_rejects_wrapping_user_data_indices() {
        // Both NGG paths use s8 as the first user SGPR. A malformed second
        // index must fail before any resource graph is built, never wrap to s7.
        for stage in [Stage::Geometry, Stage::Vertex] {
            for index in [u32::MAX, u32::MAX - 7, 128] {
                let mut options = TranslateOptions::with_user_data(64, stage, 0);
                options.sgprs = vec![
                    (8, InputValue::UserData(0)),
                    (7, InputValue::UserData(index)),
                ];
                assert!(matches!(
                    plan(Program::new(0, Vec::new()), &options),
                    Err(Error::UserDataLayout)
                ));
            }
        }
    }

    #[test]
    fn failed_compilations_do_not_retain_sources() {
        for attempts in [1, 10, 100] {
            let memory = Memory::new(4);
            let backing = memory.allocate(4).unwrap();
            let mut cache = ModuleCache::new();
            let mut options = TranslateOptions::compute(32, 0);
            options.strict_mode_writes = false;
            for i in 0..attempts {
                let range = ByteRange::new(GuestVa(0x1000 + i * 4), 4).unwrap();
                let mapping = memory
                    .map(range, backing, 0, Protection::ReadWrite)
                    .unwrap();
                assert!(
                    cache
                        .module(&memory, mapping, range, &options, Lowering::Vertex)
                        .is_err()
                );
                memory.unmap(mapping).unwrap();
            }
            assert_eq!(cache.codes.len(), 0, "{attempts} failed compilations");
            assert!(cache.is_empty());
        }
    }

    /// A module compiled by another compiler version is never reused, and
    /// each version keeps hitting its own module.
    #[test]
    fn another_compiler_version_misses() {
        let memory = Memory::new(4);
        let backing = memory.allocate(4).unwrap();
        let range = ByteRange::new(GuestVa(0x1000), 4).unwrap();
        let mapping = memory
            .map(range, backing, 0, Protection::ReadWrite)
            .unwrap();
        memory
            .write_exact(range.start(), &crate::testing::asm::S_ENDPGM.to_le_bytes())
            .unwrap();
        let mut options = TranslateOptions::compute(32, 0);
        options.strict_mode_writes = true;
        let lowering = Lowering::Compute {
            local_size: [32, 1, 1],
            lds_bytes: 0,
            wave: WaveLowering::Native { subgroup: 32 },
        };
        let mut cache = ModuleCache::new();
        assert_eq!(cache.compiler, COMPILER_VERSION);
        let lookup =
            |cache: &mut ModuleCache| cache.module(&memory, mapping, range, &options, lowering);
        let old = lookup(&mut cache).unwrap();
        cache.compiler += 1;
        let new = lookup(&mut cache).unwrap();
        assert!(!Arc::ptr_eq(&old, &new));
        assert_eq!(cache.statistics().misses, 2);
        assert!(Arc::ptr_eq(&new, &lookup(&mut cache).unwrap()));
        cache.compiler -= 1;
        assert!(Arc::ptr_eq(&old, &lookup(&mut cache).unwrap()));
        assert_eq!(cache.statistics().hits, 2);
        assert_eq!(cache.statistics().misses, 2);
    }

    #[test]
    fn distinct_addresses_cannot_grow_retention_past_capacity() {
        for attempts in [1, 10, 100] {
            let memory = Memory::new(4);
            let backing = memory.allocate(4).unwrap();
            let mut cache = ModuleCache::with_capacity(3);
            let mut options = TranslateOptions::compute(32, 0);
            options.strict_mode_writes = true;
            for i in 0..attempts {
                let range = ByteRange::new(GuestVa(0x1000 + i * 4), 4).unwrap();
                let mapping = memory
                    .map(range, backing, 0, Protection::ReadWrite)
                    .unwrap();
                memory
                    .write_exact(range.start(), &crate::testing::asm::S_ENDPGM.to_le_bytes())
                    .unwrap();
                cache
                    .module(
                        &memory,
                        mapping,
                        range,
                        &options,
                        Lowering::Compute {
                            local_size: [32, 1, 1],
                            lds_bytes: 0,
                            wave: WaveLowering::Native { subgroup: 32 },
                        },
                    )
                    .unwrap();
                memory.unmap(mapping).unwrap();
                assert!(cache.codes.len() <= 3);
                assert!(cache.len() <= 3);
            }
            assert_eq!(cache.len(), (attempts as usize).min(3));
            cache.clear();
            assert!(cache.codes.is_empty());
        }
    }

    /// An older capture of the same backing never evicts or replaces code
    /// retained from a newer one: not when looking up, not when publishing.
    #[test]
    fn older_captures_do_not_evict_newer_code() {
        let memory = Memory::new(4);
        let backing = memory.allocate(4).unwrap();
        let range = ByteRange::new(GuestVa(0x1000), 4).unwrap();
        let mapping = memory
            .map(range, backing, 0, Protection::ReadWrite)
            .unwrap();
        let mut options = TranslateOptions::compute(32, 0);
        options.strict_mode_writes = true;
        let lowering = Lowering::Compute {
            local_size: [32, 1, 1],
            lds_bytes: 0,
            wave: WaveLowering::Native { subgroup: 32 },
        };
        let end = crate::testing::asm::S_ENDPGM.to_le_bytes();
        memory.write_exact(range.start(), &[0; 4]).unwrap();
        let old = Snapshot::capture(&memory, mapping, range).unwrap();
        memory.write_exact(range.start(), &end).unwrap();
        let mut cache = ModuleCache::new();
        let lowered = cache
            .module(&memory, mapping, range, &options, lowering)
            .unwrap();
        assert!(cache.revalidate(old.clone(), &options, lowering).is_err());
        assert_eq!((cache.len(), cache.statistics().evicted), (1, 0));
        assert!(!cache.publish(old, &options, lowering, lowered.clone()));
        assert_eq!(cache.len(), 1);
        let current = Snapshot::capture(&memory, mapping, range).unwrap();
        let hit = cache.revalidate(current, &options, lowering).ok().unwrap();
        assert!(Arc::ptr_eq(&hit, &lowered));
    }
}
