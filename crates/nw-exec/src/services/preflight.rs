//! Non-executing preflight of #62 import requirements against a Registry.
use super::{Missing, ProviderId, Registry, Status};
use nw_loader::container::linkage::{Definition, LinkageReport, Outcome};
use std::fmt;

/// Matches the #62 default symbol cap; checked before any work.
pub const MAX_IMPORTS: usize = 262_144;
/// Providers declare functions; data-object imports need a separate contract.
pub const STT_FUNC: u8 = 2;

#[derive(Clone, Copy)]
pub(super) struct ImportKey<'a> {
    pub module: &'a [u8],
    pub library: &'a [u8],
    pub nid: &'a [u8],
    pub module_version: u16,
    pub library_version: u16,
}
/// The fields of one #62 `SymbolRequirement` that preflight consumes.
#[derive(Clone, Copy)]
pub(super) struct Import<'a> {
    pub defined: bool,
    pub key: Option<ImportKey<'a>>,
    pub kind: u8,
    pub outcome: Outcome,
}
/// One import bound to a provider. `requirement` indexes `LinkageReport::symbols()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bound {
    pub requirement: usize,
    pub provider: ProviderId,
}
/// Redacted: an index and a reason, never guest names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Blocked {
    pub requirement: usize,
    pub reason: Reason,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// No provider has this key at any version.
    Missing,
    /// A weak import with no provider. It is never bound to an invented null.
    UnresolvedWeak,
    /// Providers have the same names and NID only at other versions.
    VersionMismatch,
    /// A required import whose provider is a diagnostic trap.
    Trap,
    Unsupported,
    /// The import is not a function symbol.
    Kind,
    /// The #62 outcome cannot be satisfied by a service provider.
    Linkage(Outcome),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreflightError {
    /// Preparation must not proceed. Every blocked import, ascending by requirement.
    Blocked(Box<[Blocked]>),
    Limit,
    Allocation,
}
impl PreflightError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Blocked(_) => "service-preflight-blocked",
            Self::Limit => "service-preflight-limit-exceeded",
            Self::Allocation => "service-preflight-allocation-failed",
        }
    }
}
impl fmt::Display for PreflightError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}
impl std::error::Error for PreflightError {}

/// Every undefined symbol requirement in the report must have an exact guest
/// candidate or bind to a provider; otherwise all failures are returned at once.
/// Weak imports may bind to a diagnostic trap; required ones may not. Returns
/// bindings ascending by requirement, each a dense id for later dispatch.
///
/// O(I log P) key comparisons for I requirements and P providers, O(I) memory.
/// The requirement cap is checked first. Nothing is executed or written.
pub fn preflight(
    registry: &Registry,
    report: &LinkageReport<'_>,
) -> Result<Box<[Bound]>, PreflightError> {
    check(
        registry,
        report.symbols().iter().map(|s| Import {
            key: s.identity.map(|i| ImportKey {
                module: i.module,
                library: i.library,
                nid: i.nid,
                module_version: i.module_version,
                library_version: i.library_version,
            }),
            defined: s.definition != Definition::Undefined,
            kind: s.source.kind,
            outcome: s.outcome,
        }),
    )
}
pub(super) fn check<'a>(
    registry: &Registry,
    imports: impl ExactSizeIterator<Item = Import<'a>>,
) -> Result<Box<[Bound]>, PreflightError> {
    if imports.len() > MAX_IMPORTS {
        return Err(PreflightError::Limit);
    }
    let (mut bound, mut blocked) = (Vec::new(), Vec::new());
    for (requirement, import) in imports.enumerate() {
        match classify(registry, import) {
            None => {}
            Some(Ok(provider)) => push(
                &mut bound,
                Bound {
                    requirement,
                    provider,
                },
            )?,
            Some(Err(reason)) => push(
                &mut blocked,
                Blocked {
                    requirement,
                    reason,
                },
            )?,
        }
    }
    if blocked.is_empty() {
        Ok(bound.into_boxed_slice())
    } else {
        Err(PreflightError::Blocked(blocked.into_boxed_slice()))
    }
}
fn push<T>(v: &mut Vec<T>, item: T) -> Result<(), PreflightError> {
    v.try_reserve(1).map_err(|_| PreflightError::Allocation)?;
    v.push(item);
    Ok(())
}
/// None for requirements that are not imports or that a guest module supplies.
fn classify(registry: &Registry, import: Import<'_>) -> Option<Result<ProviderId, Reason>> {
    if import.defined {
        return None;
    }
    let weak = match import.outcome {
        Outcome::NullSymbol | Outcome::Definition | Outcome::ExactCandidate => return None,
        Outcome::MissingProvider => false,
        Outcome::UnresolvedWeakPolicy => true,
        other => return Some(Err(Reason::Linkage(other))),
    };
    let Some(key) = import.key else {
        return Some(Err(Reason::Linkage(import.outcome)));
    };
    if import.kind != STT_FUNC {
        return Some(Err(Reason::Kind));
    }
    Some(match registry.find(key) {
        Ok(id) => match registry.providers[id.0 as usize].status {
            Status::Implemented => Ok(id),
            Status::DiagnosticTrap if weak => Ok(id),
            Status::DiagnosticTrap => Err(Reason::Trap),
            Status::Unsupported => Err(Reason::Unsupported),
        },
        Err(Missing::OtherVersion) => Err(Reason::VersionMismatch),
        Err(Missing::Absent) if weak => Err(Reason::UnresolvedWeak),
        Err(Missing::Absent) => Err(Reason::Missing),
    })
}
