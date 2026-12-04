//! Bounded linkage requirements over a checked supplied set. Candidates are not
//! bindings. No relocation writes, TLS IDs, initializers, host pointers or IO.
//! See docs/LINKAGE_PREFLIGHT_PLAN.md for evidence and outstanding ABI policy.
use super::{dynamic, sparse::SparseProcessPlan};
use std::{fmt, ops::Range};
mod build;
mod cost;
mod identity;
use cost::Owned;

#[cfg(test)]
pub(in crate::container) use build::assert_budget_lifetimes;
pub use identity::{Identity, is_nid};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Limit,
    Allocation,
    MetadataInvariant,
}
impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::Limit => "linkage-limit-exceeded",
            Self::Allocation => "linkage-allocation-failed",
            Self::MetadataInvariant => "linkage-metadata-invariant",
        }
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}
impl std::error::Error for Error {}

/// Default and maximum declaration/attribute records across the supplied set.
pub const MAX_DECLARATIONS: usize = 16_384;

/// Limits apply to the entire supplied set. Callers may only reduce defaults.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub declarations: usize,
    pub symbols: usize,
    pub relocations: usize,
    pub workspace: usize,
    pub name_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            declarations: MAX_DECLARATIONS,
            symbols: 262_144,
            relocations: 1_000_000,
            workspace: 64 << 20,
            name_bytes: 256 << 20,
        }
    }
}
impl Limits {
    fn bounded(mut self) -> Self {
        let d = Self::default();
        self.declarations = self.declarations.min(d.declarations);
        self.symbols = self.symbols.min(d.symbols);
        self.relocations = self.relocations.min(d.relocations);
        self.workspace = self.workspace.min(d.workspace);
        self.name_bytes = self.name_bytes.min(d.name_bytes);
        self
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub declarations: usize,
    pub symbols: usize,
    pub relocations: usize,
    pub name_bytes: usize,
    pub string_comparisons: usize,
    pub symbol_lookups: usize,
    pub allocations: usize,
    pub workspace_peak: usize,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum NamespaceFamily {
    Newer,
    Legacy,
    Elf,
    Other,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum DeclarationKind {
    ModuleExport,
    ModuleImport,
    LibraryExport,
    LibraryImport,
    Needed,
    Soname,
    OriginalFilename,
}

/// Checked name-table provenance, including unsupported families. The inspector
/// groups by tag; record_index is not an ordinal in the raw PT_DYNAMIC stream.
pub struct Declaration<'a> {
    pub module_index: usize,
    pub record_index: usize,
    pub source: &'a dynamic::NamedRecord,
    pub family: NamespaceFamily,
    pub kind: DeclarationKind,
    pub name: &'a [u8],
    pub id: u16,
    pub version: u16,
}
impl Declaration<'_> {
    /// Proposed byte decomposition, not an accepted version-compatibility policy.
    pub fn module_version_parts(&self) -> Option<(u8, u8)> {
        matches!(
            self.kind,
            DeclarationKind::ModuleExport | DeclarationKind::ModuleImport
        )
        .then_some((self.version as u8, (self.version >> 8) as u8))
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Definition {
    Undefined,
    GuestValue,
    AbsoluteValue,
    TlsOffset,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    NullSymbol,
    Definition,
    UnsupportedIdentity,
    UnsupportedFamily,
    MissingDeclaration,
    MissingProvider,
    UnresolvedWeakPolicy,
    ExactCandidate,
    AmbiguousCandidates,
    VersionMismatch,
    IncompatibleKind,
    Nonexportable,
    UnsupportedImportPolicy,
}
/// An outcome is availability evidence only. Binding policy is always unverified.
pub struct SymbolRequirement<'a> {
    pub module_index: usize,
    pub symbol_index: usize,
    pub source: &'a dynamic::Symbol,
    pub name: &'a [u8],
    pub identity: Option<Identity<'a>>,
    pub definition: Definition,
    pub outcome: Outcome,
    pub relocation_uses: usize,
    /// For an `UnresolvedWeakPolicy` row only: the single supplied module that
    /// exports both the exact newer-family module scope and the exact library
    /// scope of this identity. Its complete checked symbol table then proves the
    /// weak definition absent. `None` means absence is unproven (no or several
    /// supplied scopes); a service catalog is never such proof.
    pub absence_scope: Option<usize>,
    candidates: Range<usize>,
}
pub struct Candidate<'a> {
    pub module_index: usize,
    pub symbol_index: usize,
    pub source: &'a dynamic::Symbol,
    pub identity: Identity<'a>,
    eligible: bool,
}
pub struct DependencyRequirement {
    pub declaration_index: usize,
    pub outcome: Outcome,
    candidates: Range<usize>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RelocationRequirements {
    pub none: usize,
    pub relative: usize,
    pub absolute: usize,
    pub global_data: usize,
    pub jump_slot: usize,
    pub tls_current_module: usize,
    pub tls_symbol_module: usize,
    pub tls_module_offset: usize,
    pub tls_tp_offset: usize,
    pub unsupported: usize,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Gate {
    Unknown,
    PolicyUnverified,
    NotPerformed,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Gates {
    pub input_completeness: Gate,
    pub binding_policy: Gate,
    pub linking: Gate,
    pub tls: Gate,
    pub execution: Gate,
}
/// Immutable borrowed report. Success means classification, never startup readiness.
/// Module indexes refer to `plan().modules()`; original ordinals remain in placement.
pub struct LinkageReport<'a> {
    plan: &'a SparseProcessPlan<'a>,
    declarations: Owned<Declaration<'a>>,
    providers: Owned<usize>,
    exports: Owned<Candidate<'a>>,
    symbols: Owned<SymbolRequirement<'a>>,
    dependencies: Owned<DependencyRequirement>,
    relocations: RelocationRequirements,
    usage: Usage,
}
impl<'a> LinkageReport<'a> {
    pub fn new(plan: &'a SparseProcessPlan<'a>, limits: Limits) -> Result<Self, Error> {
        build::analyze(plan, limits.bounded())
    }
    /// All sparse descriptor, native-page, reconstruction and section obligations
    /// remain available through this exact plan; none is erased or discharged.
    pub fn plan(&self) -> &'a SparseProcessPlan<'a> {
        self.plan
    }
    pub fn declarations(&self) -> &[Declaration<'a>] {
        &self.declarations
    }
    pub fn symbols(&self) -> &[SymbolRequirement<'a>] {
        &self.symbols
    }
    pub fn dependencies(&self) -> &[DependencyRequirement] {
        &self.dependencies
    }
    /// Candidates of `symbols()[requirement_index]`, an index into the flattened
    /// supplied-set list rather than a per-module `SymbolRequirement::symbol_index`.
    pub fn candidates(&self, requirement_index: usize) -> Option<&[Candidate<'a>]> {
        self.symbols
            .get(requirement_index)
            .map(|s| &self.exports[s.candidates.clone()])
    }
    pub fn dependency_candidates(
        &self,
        dependency_index: usize,
    ) -> Option<impl ExactSizeIterator<Item = &Declaration<'a>>> {
        self.dependencies.get(dependency_index).map(|d| {
            self.providers[d.candidates.clone()]
                .iter()
                .map(|&i| &self.declarations[i])
        })
    }
    pub fn relocation_requirements(&self) -> RelocationRequirements {
        self.relocations
    }
    pub fn usage(&self) -> Usage {
        self.usage
    }
    pub fn gates(&self) -> Gates {
        Gates {
            input_completeness: Gate::Unknown,
            binding_policy: Gate::PolicyUnverified,
            linking: Gate::NotPerformed,
            tls: Gate::NotPerformed,
            execution: Gate::NotPerformed,
        }
    }
}
macro_rules! redacted {
    ($($t:ty),*) => { $(impl fmt::Debug for $t {
        fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result { f.debug_struct(stringify!($t)).finish_non_exhaustive() }
    })* };
}
redacted!(
    Identity<'_>,
    Declaration<'_>,
    SymbolRequirement<'_>,
    Candidate<'_>,
    DependencyRequirement
);
impl fmt::Debug for LinkageReport<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkageReport")
            .field("usage", &self.usage)
            .field("gates", &self.gates())
            .finish_non_exhaustive()
    }
}
