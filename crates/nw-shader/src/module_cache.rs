// SPDX-License-Identifier: GPL-2.0-only

//! A cache of lowered SPIR-V modules over canonical guest memory.
//!
//! A module is a pure function of the code bytes, the translation options and
//! the lowering (stage, workgroup size and LDS). The cache keeps, per code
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
use crate::memory::{self, Snapshot};
use crate::resources::{ResourcePlanError, ScalarValueGraph, ShaderResourcePlan, ShaderStage};
use crate::spirv::{self, Module};
use crate::ssa::Stage;
use crate::translate::{InputValue, TranslateOptions};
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
pub const COMPILER_VERSION: u32 = 1;

/// How a function is lowered: the emitter and its parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lowering {
    Compute {
        local_size: [u32; 3],
        lds_bytes: u32,
    },
    Vertex,
    Pixel,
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
            match self.codes.get_mut(&start) {
                Some(code) if code.source.bytes() == source.bytes() => code.source = source,
                _ => {
                    if let Some(old) = self.codes.remove(&start) {
                        self.variants -= old.variants.len();
                        self.statistics.evicted += old.variants.len() as u64;
                    }
                    self.codes.insert(
                        start,
                        Code {
                            source,
                            variants: Vec::new(),
                        },
                    );
                }
            }
            if let (Some(measurement), Some(begin)) = (measurement.as_deref_mut(), begin) {
                measurement.capture = begin.elapsed();
            }
        }
        let code = self
            .codes
            .get_mut(&start)
            .expect("present or just inserted");
        if let Some(variant) = code.variants.iter().find(|v| {
            v.compiler == self.compiler && v.options == *options && v.lowering == lowering
        }) {
            let (count, served) = if current {
                (&mut self.statistics.hits, Served::Hit)
            } else {
                (&mut self.statistics.revalidated, Served::Revalidated)
            };
            *count += 1;
            return Ok((variant.lowered.clone(), served));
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
        if self.variants == self.capacity {
            if code.variants.is_empty() {
                self.codes.remove(&start);
            }
            return Ok((lowered, Served::Compiled));
        }
        code.variants.push(Variant {
            compiler: self.compiler,
            options: options.clone(),
            lowering,
            lowered: lowered.clone(),
        });
        self.variants += 1;
        Ok((lowered, Served::Compiled))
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
/// its dense user data starting at s0 and ending before VCC. Entry EXEC
/// words unknown to the host cannot supply a descriptor or prune a branch.
pub fn plan(program: Program, options: &TranslateOptions) -> Result<ShaderResourcePlan, Error> {
    let mut user_data = 0;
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
            if u32::from(register) != i {
                return Err(Error::UserDataLayout);
            }
            user_data = user_data.max(i + 1);
        }
    }
    for i in 0..user_data {
        if seen[i as usize] != Some(InputValue::UserData(i)) {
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
            0,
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
fn lower(
    source: Snapshot,
    options: &TranslateOptions,
    lowering: Lowering,
    stages: Option<&mut Stages>,
) -> Result<Lowered, Error> {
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
    let (module, emit) = timed(measured, || match lowering {
        Lowering::Compute {
            local_size,
            lds_bytes,
        } => spirv::emit_compute(function, &plan, local_size, lds_bytes),
        Lowering::Vertex => spirv::emit_vertex(function, &plan),
        Lowering::Pixel => spirv::emit_pixel(function, &plan),
    });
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

#[cfg(test)]
mod tests {
    use super::*;
    use nw_memory::{GuestVa, Protection};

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
}
