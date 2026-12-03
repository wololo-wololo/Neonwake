// SPDX-License-Identifier: GPL-2.0-only

//! A cache of lowered SPIR-V modules over canonical guest memory.
//!
//! A module is a pure function of the code bytes, the translation options and
//! the lowering (stage, workgroup size and LDS, or the module part of a
//! draw's NGG stage). The cache keeps, per code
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

use crate::hash::HashMap;
use crate::ir_types::{Program, VCC_HI, VCC_LO};
use crate::memory::{self, Snapshot};
use crate::resources::{ResourcePlanError, ScalarValueGraph, ShaderResourcePlan, ShaderStage};
use crate::spirv::{self, Module};
use crate::ssa::Stage;
use crate::translate::{FloatMode, InputValue, TranslateOptions};
use crate::wave::WaveLowering;
use nw_gpu::ngg::{ExportFormat, NggModule, OutputPrimitive, PolygonMode, WaveSize};
use nw_memory::{ByteRange, Mapping, Memory};
use std::sync::Arc;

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
    /// module part of the draw's decoded stage (contract §9.12). Subgroup
    /// limits and the input primitive type only shape the subgroups the host
    /// forms, so they are not in the key. Not implemented yet:
    /// [`ModuleCache::module`] runs [`check_mesh`], then fails with
    /// [`Error::MeshNotImplemented`].
    Mesh {
        ngg: NggModule,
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
    /// v1 policy); `field` names it.
    MeshPolicy {
        field: &'static str,
        value: u32,
    },
    /// The mesh lowering of NGG programs is not implemented (#88).
    MeshNotImplemented,
}

struct Variant {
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
        let start = range.start().0;
        let current = self.codes.get(&start).is_some_and(|code| {
            let identity = code.source.identity();
            identity.mapping == mapping
                && identity.range == range
                && code.source.is_current(memory).unwrap_or(false)
        });
        if !current {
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
        }
        let code = self
            .codes
            .get_mut(&start)
            .expect("present or just inserted");
        if let Some(variant) = code
            .variants
            .iter()
            .find(|v| v.options == *options && v.lowering == lowering)
        {
            let count = if current {
                &mut self.statistics.hits
            } else {
                &mut self.statistics.revalidated
            };
            *count += 1;
            return Ok(variant.lowered.clone());
        }
        let lowered = match lower(code.source.clone(), options, lowering) {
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
            return Ok(lowered);
        }
        code.variants.push(Variant {
            options: options.clone(),
            lowering,
            lowered: lowered.clone(),
        });
        self.variants += 1;
        Ok(lowered)
    }
}

/// The resource plan of `program` translated with `options`: its stage, and
/// its dense user data in consecutive SGPRs from one base register and
/// ending before VCC. The base is s0 for compute and pixel launches and s8
/// for a passthrough NGG launch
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

/// Compiles, plans and lowers the captured code.
fn lower(
    source: Snapshot,
    options: &TranslateOptions,
    lowering: Lowering,
) -> Result<Lowered, Error> {
    // The one match on the lowering: a mesh request fails before compiling.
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
        Lowering::Mesh { ngg } => {
            check_mesh(options, &ngg)?;
            return Err(Error::MeshNotImplemented);
        }
    };
    let compiled = memory::compile(source, options).map_err(Error::Memory)?;
    let plan = plan(compiled.program, options)?;
    let module = emit(&compiled.compiled.function, &plan).map_err(Error::Emit)?;
    Ok(Lowered { plan, module })
}

/// Whether a mesh request can be lowered. O(s) for s initial SGPR entries.
///
/// First the request must match the stage: a geometry translation in the
/// stage's wave size and float mode, reading no more user SGPRs than the
/// stage loads. Then the stage must be inside the mesh lowering's v1 policy
/// (`docs/NGG_CONTRACT.md` §2.3, §9.2, §9.8-9.10; §9.8 includes
/// `VS_HALF_PACK`, `IDX0_EXPORT_FORMAT` other than 1COMP and the
/// `PA_CL_VTE_CNTL` shapes). The decoder
/// (`nw_gpu::ngg`) rejects only reserved, invalid or unmodelled hardware
/// state; this policy rejects what decodes but has no lowering yet, so it can
/// widen as the lowering grows.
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
    if ngg.transform.position_space().is_none() {
        return policy("PA_CL_VTE_CNTL", 0);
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
    Ok(())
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
}
