//! System-module lifecycle model (#134). See docs/MODULE_LIFECYCLE.md.
//!
//! Two operation classes stay separate. A *system-module identifier* names a
//! module whose providers the issuing [`Catalog`] already supplies (its
//! explicit [`Coverage`]); activating one never loads, relocates or
//! initializes anything, it only counts a guest reference. An *ELF image*
//! load/start or stop/unload would publish or retire guest code in a running
//! process; this profile refuses it. Every refusal is returned, and the first
//! one is retained as first-stop evidence; the dispatcher ends the run on it.
use super::catalog::{Catalog, Coverage};

/// Most system-module identifiers one table may declare.
pub const MAX_SYSTEM_MODULES: usize = super::MAX_PROVIDERS;

/// A caller-declared identifier for a module the catalog already covers.
#[derive(Clone, Copy, Debug)]
pub struct SystemModule {
    /// The raw identifier a guest passes to load or unload.
    pub id: u32,
    /// The exact module and version the issuing catalog must cover.
    pub coverage: Coverage,
}

/// The guest lifecycle operation that was asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    /// Activate an existing provider by system-module identifier.
    SystemLoad,
    /// Release one activation by system-module identifier.
    SystemUnload,
    /// Load (and start) an ELF image into the running process.
    ImageLoadStart,
    /// Stop (and unload) an ELF image from the running process.
    ImageStopUnload,
}

/// A runtime ELF image lifecycle request; always refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Image {
    /// Load (and start) an image by path.
    LoadStart,
    /// Stop (and unload) an image by handle.
    StopUnload,
}

/// Why an operation was refused. None of these is a guest error code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reason {
    /// The identifier has no qualified implementation in this table.
    Unqualified,
    /// No activation is outstanding: the release would retire a provider
    /// that static bindings still reference, or is unbalanced.
    Retirement,
    /// The activation count would overflow.
    Limit,
    /// Runtime ELF image lifecycle (dependency commit, initializers, dynamic
    /// TLS and retirement) is outside this profile.
    ImageLifecycle,
}
impl Reason {
    /// A stable, redacted diagnostic code, distinct from every other one here.
    pub fn code(self) -> &'static str {
        match self {
            Self::Unqualified => "module-unqualified",
            Self::Retirement => "module-retirement-refused",
            Self::Limit => "module-activation-limit",
            Self::ImageLifecycle => "module-image-lifecycle-unsupported",
        }
    }
}

/// The retained first refusal. `id` is the raw identifier argument for
/// system operations and zero for image operations (no path is retained).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Refusal {
    pub operation: Operation,
    pub reason: Reason,
    pub id: u32,
}

/// Why a table could not be built. Redacted: input indexes only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModuleError {
    /// More than [`MAX_SYSTEM_MODULES`] entries.
    Limit,
    /// Input index of an entry whose coverage the catalog does not supply.
    Uncovered(usize),
    /// Input indexes of two entries with the same identifier.
    DuplicateId(usize, usize),
    /// Input indexes of two identifiers naming the same coverage.
    DuplicateCoverage(usize, usize),
    /// A table allocation failed.
    Allocation,
}
impl ModuleError {
    /// A stable, redacted diagnostic code, distinct from every other one here.
    pub fn code(self) -> &'static str {
        match self {
            Self::Limit => "module-table-limit",
            Self::Uncovered(_) => "module-table-uncovered",
            Self::DuplicateId(..) => "module-table-duplicate-id",
            Self::DuplicateCoverage(..) => "module-table-duplicate-coverage",
            Self::Allocation => "module-table-allocation-failed",
        }
    }
}

/// Sorted identifiers with one activation count each, bound to one catalog.
#[derive(Debug)]
pub struct SystemModules {
    generation: u64,
    ids: Box<[u32]>,
    active: Box<[u32]>,
    first_stop: Option<Refusal>,
}

fn reserve<T>(len: usize) -> Result<Vec<T>, ModuleError> {
    let mut v = Vec::new();
    v.try_reserve_exact(len)
        .map_err(|_| ModuleError::Allocation)?;
    Ok(v)
}

impl SystemModules {
    /// O(S log S + S log C) for S entries and C catalog coverage records,
    /// O(S) memory in three fallible allocations. The count cap is checked
    /// before any allocation.
    pub fn new(catalog: &Catalog, modules: &[SystemModule]) -> Result<Self, ModuleError> {
        if modules.len() > MAX_SYSTEM_MODULES {
            return Err(ModuleError::Limit);
        }
        let mut order = reserve(modules.len())?;
        for (i, m) in modules.iter().enumerate() {
            if !catalog.covers(m.coverage.module, m.coverage.version) {
                return Err(ModuleError::Uncovered(i));
            }
            order.push(i);
        }
        let coverage = |i: usize| (modules[i].coverage.module, modules[i].coverage.version);
        // The input index breaks ties, so the reported pair is deterministic.
        order.sort_unstable_by(|&a, &b| coverage(a).cmp(&coverage(b)).then(a.cmp(&b)));
        if let Some(w) = order.windows(2).find(|w| coverage(w[0]) == coverage(w[1])) {
            return Err(ModuleError::DuplicateCoverage(w[0], w[1]));
        }
        order.sort_unstable_by_key(|&i| (modules[i].id, i));
        if let Some(w) = order
            .windows(2)
            .find(|w| modules[w[0]].id == modules[w[1]].id)
        {
            return Err(ModuleError::DuplicateId(w[0], w[1]));
        }
        let mut ids = reserve(order.len())?;
        ids.extend(order.iter().map(|&i| modules[i].id));
        let mut active = reserve(order.len())?;
        active.resize(order.len(), 0);
        Ok(Self {
            generation: catalog.generation(),
            ids: ids.into_boxed_slice(),
            active: active.into_boxed_slice(),
            first_stop: None,
        })
    }

    /// A table issued by no catalog: it qualifies nothing. Catalog
    /// generations start at 1, so it is never `issued_by` one. O(1), no
    /// allocation.
    pub(crate) fn unissued() -> Self {
        Self {
            generation: 0,
            ids: Box::default(),
            active: Box::default(),
            first_stop: None,
        }
    }

    /// Whether a catalog issued this table.
    pub(crate) fn attached(&self) -> bool {
        self.generation != 0
    }

    /// Whether this table was checked against exactly `catalog`. Coverage
    /// checked against one catalog says nothing about another, so an owner
    /// attaching the table must check this first. O(1).
    pub fn issued_by(&self, catalog: &Catalog) -> bool {
        self.generation == catalog.generation()
    }

    /// The first refusal, retained across later calls.
    pub fn first_stop(&self) -> Option<Refusal> {
        self.first_stop
    }

    /// Outstanding activations of `id`, or `None` for an undeclared one. O(log S).
    pub fn activations(&self, id: u32) -> Option<u32> {
        self.slot(id).map(|s| self.active[s])
    }

    /// Activates the existing provider named by `id`. No guest code runs and
    /// no provider state changes: the catalog's providers are already linked,
    /// and host providers have no initializers. O(log S).
    pub fn load(&mut self, id: u32) -> Result<(), Refusal> {
        let slot = self.admit(Operation::SystemLoad, id)?;
        match self.active[slot].checked_add(1) {
            Some(n) => {
                self.active[slot] = n;
                Ok(())
            }
            None => Err(self.refuse(Operation::SystemLoad, Reason::Limit, id)),
        }
    }

    /// Releases one activation of `id`. Providers are never retired: the
    /// linked image's static bindings keep them referenced, so a release
    /// with no outstanding activation is refused rather than guessed. O(log S).
    pub fn unload(&mut self, id: u32) -> Result<(), Refusal> {
        let slot = self.admit(Operation::SystemUnload, id)?;
        match self.active[slot].checked_sub(1) {
            Some(n) => {
                self.active[slot] = n;
                Ok(())
            }
            None => Err(self.refuse(Operation::SystemUnload, Reason::Retirement, id)),
        }
    }

    /// Runtime ELF image lifecycle is always refused in this profile. O(1).
    pub fn image(&mut self, image: Image) -> Refusal {
        let operation = match image {
            Image::LoadStart => Operation::ImageLoadStart,
            Image::StopUnload => Operation::ImageStopUnload,
        };
        self.refuse(operation, Reason::ImageLifecycle, 0)
    }

    fn slot(&self, id: u32) -> Option<usize> {
        self.ids.binary_search(&id).ok()
    }

    fn admit(&mut self, operation: Operation, id: u32) -> Result<usize, Refusal> {
        match self.slot(id) {
            Some(slot) => Ok(slot),
            None => Err(self.refuse(operation, Reason::Unqualified, id)),
        }
    }

    fn refuse(&mut self, operation: Operation, reason: Reason, id: u32) -> Refusal {
        let refusal = Refusal {
            operation,
            reason,
            id,
        };
        self.first_stop.get_or_insert(refusal);
        refusal
    }
}

#[cfg(test)]
mod tests;
