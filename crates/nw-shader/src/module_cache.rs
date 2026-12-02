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
//! no variant. Entries live until their address's code changes; the cache has
//! no capacity limit of its own.
//!
//! Descriptors are not part of a module. The emitter reads each buffer base,
//! user-data word and flattened-table word from the run's control binding,
//! and checks each V# base against the bound one, so a descriptor change
//! needs no new module: [`crate::memory::materialize`] (or the resource
//! materialization cache, which misses on any changed word) resolves the new
//! descriptors for the same module.

use crate::hash::HashMap;
use crate::ir_types::Program;
use crate::memory::{self, Snapshot};
use crate::resources::{ResourcePlanError, ShaderResourcePlan, ShaderStage};
use crate::spirv::{self, Module};
use crate::ssa::Stage;
use crate::translate::{InputValue, TranslateOptions};
use nw_memory::{ByteRange, Mapping, Memory};
use std::sync::Arc;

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
    /// User data `i` is not in SGPR `i`, which resource planning assumes.
    UserDataLayout,
    Plan(ResourcePlanError),
    Emit(spirv::Error),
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
#[derive(Default)]
pub struct ModuleCache {
    codes: HashMap<u64, Code>,
    variants: usize,
    statistics: ModuleCacheStatistics,
}

impl ModuleCache {
    pub fn new() -> Self {
        Self::default()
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
        let lowered = Arc::new(lower(code.source.clone(), options, lowering)?);
        code.variants.push(Variant {
            options: options.clone(),
            lowering,
            lowered: lowered.clone(),
        });
        self.variants += 1;
        self.statistics.misses += 1;
        Ok(lowered)
    }
}

/// The resource plan of `program` translated with `options`: its stage, and
/// its user data, which must be SGPRs s0 onwards (user data `i` in `si`), as
/// resource planning reads them.
pub fn plan(program: Program, options: &TranslateOptions) -> Result<ShaderResourcePlan, Error> {
    let mut user_data = 0;
    for &(register, value) in &options.sgprs {
        if let InputValue::UserData(i) = value {
            if u32::from(register) != i {
                return Err(Error::UserDataLayout);
            }
            user_data = user_data.max(i + 1);
        }
    }
    let stage = match options.stage {
        Stage::Vertex => ShaderStage::Vertex,
        Stage::Pixel => ShaderStage::Pixel,
        _ => ShaderStage::Compute,
    };
    ShaderResourcePlan::extract(program, stage, 0, 0, user_data, None, options.wave_size)
        .map_err(Error::Plan)
}

/// Compiles, plans and lowers the captured code.
fn lower(
    source: Snapshot,
    options: &TranslateOptions,
    lowering: Lowering,
) -> Result<Lowered, Error> {
    let compiled = memory::compile(source, options).map_err(Error::Memory)?;
    let plan = plan(compiled.program, options)?;
    let function = &compiled.compiled.function;
    let module = match lowering {
        Lowering::Compute {
            local_size,
            lds_bytes,
        } => spirv::emit_compute(function, &plan, local_size, lds_bytes),
        Lowering::Vertex => spirv::emit_vertex(function, &plan),
        Lowering::Pixel => spirv::emit_pixel(function, &plan),
    }
    .map_err(Error::Emit)?;
    Ok(Lowered { plan, module })
}
