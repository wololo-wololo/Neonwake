//! Strict, non-executing binding decisions over existing preflight indexes.
//! The retained policy gate is unconditional: these decisions cannot establish
//! console compatibility or authorize execution. No external provider fallback.
use super::linkage::{Definition, LinkageReport, Outcome};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Blocker {
    Preflight(Outcome),
    WeakPolicy,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::test_fixtures::{Spec, checked, pair};

    #[test]
    fn exact_binding_retains_owner_and_unverified_policy() {
        let inputs = pair(&Spec::importer(), &Spec::provider());
        let process = checked(&inputs);
        let report = LinkageReport::new(&process, Default::default()).unwrap();
        let bindings = BindingPlan::strict_diagnostic(&report).unwrap();
        assert_eq!(
            bindings.resolutions()[1],
            Resolution::Definition {
                module: 1,
                symbol: 1
            }
        );
        assert_eq!(
            bindings.policy_gate(),
            PolicyGate::ConsoleBindingPolicyUnverified
        );
        assert!(std::ptr::eq(bindings.report(), &report));
        assert!(
            !bindings.report().plan().modules()[0]
                .metadata()
                .attributes()
                .is_empty()
        );
    }

    #[test]
    fn weak_scope_and_version_failures_remain_blockers() {
        for case in 0..3 {
            let mut provider = Spec::provider();
            match case {
                0 => provider.symbols[0].binding = 2,
                1 => provider.names[0].2 += 1,
                _ => provider.symbols[0].visibility = 2,
            }
            let inputs = pair(&Spec::importer(), &provider);
            let process = checked(&inputs);
            let report = LinkageReport::new(&process, Default::default()).unwrap();
            let bindings = BindingPlan::strict_diagnostic(&report).unwrap();
            assert!(
                matches!(bindings.resolutions()[1], Resolution::Blocked(_)),
                "case {case}"
            );
        }
    }

    #[test]
    fn absolute_zero_is_a_definition_and_never_rebased() {
        let mut provider = Spec::provider();
        provider.symbols[0].section = 0xfff1;
        provider.symbols[0].value = 0;
        let inputs = pair(&Spec::importer(), &provider);
        let process = checked(&inputs);
        let report = LinkageReport::new(&process, Default::default()).unwrap();
        let bindings = BindingPlan::strict_diagnostic(&report).unwrap();
        assert_eq!(
            bindings.resolutions()[1],
            Resolution::Definition {
                module: 1,
                symbol: 1
            }
        );
        let s = &bindings.report().plan().modules()[1].metadata().symbols()[1];
        assert_eq!((s.section, s.value), (0xfff1, 0));
    }
}
/// Weak with default visibility: preemptible, so binding would need an
/// interposition policy the diagnostic linker does not implement.
fn preemptible_weak(symbol: &super::dynamic::Symbol) -> bool {
    symbol.binding == 2 && symbol.visibility == 0
}
/// Provenance is kept instead of replacing a symbol with a naked address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Resolution {
    Null,
    Definition {
        module: usize,
        symbol: usize,
    },
    Service {
        slot: usize,
        entry: nw_memory::GuestVa,
    },
    /// A strong `OBJECT` import bound to declaration `slot` of the resolver's
    /// object region: owned canonical guest storage of `size` bytes at `address`.
    Object {
        slot: usize,
        address: nw_memory::GuestVa,
        size: u64,
    },
    /// A weak function reference whose exact module/library scope is exported by
    /// exactly one supplied module that has no such definition (gABI: value 0).
    /// Patches admit only addend-zero 64-bit, GLOB_DAT and JUMP_SLOT uses.
    AbsentWeak,
    /// Deferred-stop diagnostic policy only (docs/BOUNDED_STARTUP.md): a
    /// missing or unresolved weak requirement bound to its own never-mapped
    /// entry, so its first use stops. Not a provider and never coverage.
    /// Patches admit only addend-zero 64-bit, GLOB_DAT and JUMP_SLOT uses.
    Deferred {
        entry: nw_memory::GuestVa,
    },
    Blocked(Blocker),
}
/// Distance between deferred-stop entries: one page each, so an access at a
/// small offset from an entry stays attributable to it.
pub const DEFERRED_STRIDE: u64 = 4096;
/// At most this many requirement rows may be deferred in one link.
pub const MAX_DEFERRED: usize = 16_384;
/// Whether a strictly blocked row may bind to a deferred stop: an undefined
/// requirement with no provider at all (`MissingProvider`) or an unresolved
/// weak reference, of symbol type NOTYPE, OBJECT or FUNC. Ambiguous,
/// other-version, visibility, TLS and preemptible-definition rows never are.
pub fn deferrable(req: &super::linkage::SymbolRequirement<'_>, resolution: Resolution) -> bool {
    req.definition == Definition::Undefined
        && matches!(req.source.kind, 0..=2)
        && match resolution {
            Resolution::Blocked(Blocker::Preflight(Outcome::MissingProvider)) => {
                req.outcome == Outcome::MissingProvider
            }
            Resolution::Blocked(Blocker::WeakPolicy) => {
                req.outcome == Outcome::UnresolvedWeakPolicy
            }
            _ => false,
        }
}
/// Weak rows by strict-policy result. `blocked` rows hold `Blocker::WeakPolicy`
/// before any service binding; a catalog may later bind weak references.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WeakSummary {
    /// Weak definitions with non-default visibility binding to themselves.
    pub definitions: usize,
    /// References bound to a unique exact candidate where either side is weak.
    pub candidates: usize,
    /// Proven-absent weak references resolving to zero.
    pub absent: usize,
    /// Weak rows the policy refuses.
    pub blocked: usize,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Limit,
    Allocation,
}
/// A fixed diagnostic policy, never a caller assertion of console readiness.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PolicyGate {
    ConsoleBindingPolicyUnverified,
}

/// Borrows the exact report and its source/placement owners. Internal module and
/// symbol indexes cannot outlive or be substituted into another plan.
pub struct BindingPlan<'r, 'a> {
    report: &'r LinkageReport<'a>,
    resolutions: Vec<Resolution>,
}
impl<'r, 'a> BindingPlan<'r, 'a> {
    /// Strict diagnostic no-interposition policy: local/protected definitions
    /// bind internally, default strong definitions bind locally by this explicit
    /// diagnostic choice, unique strong external candidates bind by exact key.
    /// Weak definitions and weak exact candidates bind only with non-default
    /// visibility (not preemptible); a weak reference binds to its unique exact
    /// candidate and resolves to `AbsentWeak` only for a function whose exact
    /// scope a single supplied module proves absent. Every other weak case is
    /// refused. See docs/ATTRIBUTE_WEAK_POLICY.md. All metadata/dependency
    /// obligations stay available through report(); none is implicitly discharged.
    /// O(N) time and memory after preflight, with O(1) candidate access.
    /// Reuses metadata validation of symbol kind, extent and initialized code.
    pub fn strict_diagnostic(report: &'r LinkageReport<'a>) -> Result<Self, Error> {
        if report.symbols().len() > 262_144 {
            return Err(Error::Limit);
        }
        let mut resolutions = Vec::new();
        resolutions
            .try_reserve_exact(report.symbols().len())
            .map_err(|_| Error::Allocation)?;
        for (index, req) in report.symbols().iter().enumerate() {
            let resolution = if req.outcome == Outcome::NullSymbol {
                Resolution::Null
            } else if req.definition != Definition::Undefined {
                if preemptible_weak(req.source) {
                    Resolution::Blocked(Blocker::WeakPolicy)
                } else {
                    Resolution::Definition {
                        module: req.module_index,
                        symbol: req.symbol_index,
                    }
                }
            } else if req.outcome == Outcome::ExactCandidate {
                match report.candidates(index) {
                    Some([candidate]) if !preemptible_weak(candidate.source) => {
                        Resolution::Definition {
                            module: candidate.module_index,
                            symbol: candidate.symbol_index,
                        }
                    }
                    Some([_]) => Resolution::Blocked(Blocker::WeakPolicy),
                    _ => Resolution::Blocked(Blocker::Preflight(Outcome::AmbiguousCandidates)),
                }
            } else if req.outcome == Outcome::UnresolvedWeakPolicy {
                if req.absence_scope.is_some() && req.source.kind == 2 {
                    Resolution::AbsentWeak
                } else {
                    Resolution::Blocked(Blocker::WeakPolicy)
                }
            } else {
                Resolution::Blocked(Blocker::Preflight(req.outcome))
            };
            resolutions.push(resolution);
        }
        Ok(Self {
            report,
            resolutions,
        })
    }
    /// O(N) classification of weak rows by their current strict resolution.
    pub fn weak_summary(&self) -> WeakSummary {
        let mut summary = WeakSummary::default();
        for (req, resolution) in self.report.symbols().iter().zip(&self.resolutions) {
            match *resolution {
                Resolution::AbsentWeak => summary.absent += 1,
                Resolution::Blocked(Blocker::WeakPolicy) => summary.blocked += 1,
                Resolution::Definition { module, symbol } => {
                    let own = (module, symbol) == (req.module_index, req.symbol_index);
                    let target = &self.report.plan().modules()[module].metadata().symbols()[symbol];
                    if own && req.source.binding == 2 {
                        summary.definitions += 1;
                    } else if !own && (req.source.binding == 2 || target.binding == 2) {
                        summary.candidates += 1;
                    }
                }
                _ => {}
            }
        }
        summary
    }
    pub fn policy_gate(&self) -> PolicyGate {
        PolicyGate::ConsoleBindingPolicyUnverified
    }
    pub fn report(&self) -> &'r LinkageReport<'a> {
        self.report
    }
    pub fn resolutions(&self) -> &[Resolution] {
        &self.resolutions
    }
    pub(in crate::container) fn into_resolutions(self) -> Vec<Resolution> {
        self.resolutions
    }
    pub(in crate::container) fn bind_services<R: super::sparse::linked::services::Resolver>(
        &mut self,
        resolver: &R,
        range: Option<nw_memory::ByteRange>,
        tokens: &mut [Option<R::Token>],
    ) -> Result<(), super::sparse::linked::services::Error> {
        use super::{
            linkage::NamespaceFamily,
            sparse::linked::services::{ENTRY_STRIDE, Error},
        };
        for (binding, req) in self.resolutions.iter_mut().zip(self.report.symbols()) {
            // A weak reference with no candidate may bind to an implemented
            // service; a catalog lacking it never proves absence (stays blocked).
            let weak = *binding == Resolution::Blocked(Blocker::WeakPolicy)
                && req.outcome == Outcome::UnresolvedWeakPolicy;
            // Defense for any resolver: guest-proven absence and a resolver
            // implementation of the same identity are conflicting authorities.
            if *binding == Resolution::AbsentWeak
                && let Some(identity) = req.identity
                && resolver.find(identity)?.is_some()
            {
                return Err(Error::Conflict);
            }
            if *binding != Resolution::Blocked(Blocker::Preflight(Outcome::MissingProvider))
                && !weak
            {
                continue;
            }
            let Some(identity) = req.identity else {
                continue;
            };
            if identity.family != NamespaceFamily::Newer || !matches!(req.source.kind, 0 | 2) {
                continue;
            }
            let Some(token) = resolver.find(identity)? else {
                continue;
            };
            let slot = resolver.index(token)?;
            let stored = tokens.get_mut(slot).ok_or(Error::Identity)?;
            if stored.is_some_and(|previous| previous != token) {
                return Err(Error::Identity);
            }
            let range = range.ok_or(Error::Layout)?;
            if slot as u64 >= range.len() / ENTRY_STRIDE {
                return Err(Error::Identity);
            }
            *stored = Some(token);
            *binding = Resolution::Service {
                slot,
                entry: nw_memory::GuestVa(range.start().0 + slot as u64 * ENTRY_STRIDE),
            };
        }
        Ok(())
    }
    /// Bind every strong missing `OBJECT` import whose exact identity the
    /// resolver exports to that declaration's address in `region` (all
    /// importers of one identity receive one address). An importer that
    /// declares a nonzero size different from the declaration refuses with
    /// `Signature`; a bound object without a region refuses with `Layout`.
    /// `tokens` records one token per declaration. O(S) `find_object` calls.
    pub(in crate::container) fn bind_objects<R: super::sparse::linked::services::Resolver>(
        &mut self,
        resolver: &R,
        region: Option<&super::sparse::linked::services::Region<'_>>,
        tokens: &mut [Option<R::Token>],
    ) -> Result<(), super::sparse::linked::services::Error> {
        use super::sparse::linked::services::{Error, object_candidate};
        for (binding, req) in self.resolutions.iter_mut().zip(self.report.symbols()) {
            if *binding != Resolution::Blocked(Blocker::Preflight(Outcome::MissingProvider)) {
                continue;
            }
            let Some(identity) = object_candidate(req) else {
                continue;
            };
            let Some(token) = resolver.find_object(identity)? else {
                continue;
            };
            let slot = resolver.object_index(token)?;
            let stored = tokens.get_mut(slot).ok_or(Error::Identity)?;
            let region = region.ok_or(Error::Layout)?;
            let size = region.declarations.get(slot).ok_or(Error::Identity)?.size;
            if req.source.size != 0 && req.source.size != size {
                return Err(Error::Signature);
            }
            let offset = *region.offsets.get(slot).ok_or(Error::Identity)?;
            if stored.is_some_and(|previous| previous != token) {
                return Err(Error::Identity);
            }
            *stored = Some(token);
            *binding = Resolution::Object {
                slot,
                address: nw_memory::GuestVa(region.range.start().0 + offset),
                size,
            };
        }
        Ok(())
    }
    /// Rows still blocked after strict and service binding that the deferred
    /// policy may bind. O(N).
    pub(in crate::container) fn deferrable_rows(&self) -> usize {
        self.report
            .symbols()
            .iter()
            .zip(&self.resolutions)
            .filter(|(req, r)| deferrable(req, **r))
            .count()
    }
    /// Binds every deferrable row, in row order, to `range.start + k *
    /// DEFERRED_STRIDE` and appends its row index to `rows` (ordinal `k`).
    /// The caller sized `range` and `rows` from [`Self::deferrable_rows`].
    /// O(N).
    pub(in crate::container) fn bind_deferred(
        &mut self,
        range: nw_memory::ByteRange,
        rows: &mut Vec<usize>,
    ) -> Result<(), super::sparse::linked::services::Error> {
        use super::sparse::linked::services::Error;
        for (index, (binding, req)) in self
            .resolutions
            .iter_mut()
            .zip(self.report.symbols())
            .enumerate()
        {
            if !deferrable(req, *binding) {
                continue;
            }
            let offset = (rows.len() as u64)
                .checked_mul(DEFERRED_STRIDE)
                .filter(|o| *o < range.len())
                .ok_or(Error::Layout)?;
            if rows.len() == rows.capacity() {
                return Err(Error::Limit);
            }
            rows.push(index);
            *binding = Resolution::Deferred {
                entry: nw_memory::GuestVa(range.start().0 + offset),
            };
        }
        Ok(())
    }
}
