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

use crate::hash::HashMap;
use crate::ir_types::{Program, VCC_HI, VCC_LO};
use crate::memory::{self, Identity, Snapshot};
use crate::resources::{ResourcePlanError, ScalarValueGraph, ShaderResourcePlan, ShaderStage};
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
    /// Initial SGPRs do not match the layout that resource planning models.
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
            self.adopt(source);
        }
        let code = self
            .codes
            .get_mut(&start)
            .expect("present or just inserted");
        if let Some(lowered) = code.variant(options, lowering) {
            let count = if current {
                &mut self.statistics.hits
            } else {
                &mut self.statistics.revalidated
            };
            *count += 1;
            return Ok(lowered);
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
        self.retain(start, options, lowering, lowered.clone());
        Ok(lowered)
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
    /// variants is then dropped. O(1) amortized.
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
        Some((identity, code.variant(options, lowering)?))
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
        let Some(lowered) = code.variant(options, lowering) else {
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
        if code.variant(options, lowering).is_none() {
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

    /// The variant compiled with `options` and lowered as `lowering`. O(k * o).
    fn variant(&self, options: &TranslateOptions, lowering: Lowering) -> Option<Arc<Lowered>> {
        self.variants
            .iter()
            .find(|v| v.options == *options && v.lowering == lowering)
            .map(|v| v.lowered.clone())
    }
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

/// Compiles, plans and lowers the captured code.
pub(crate) fn lower(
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
