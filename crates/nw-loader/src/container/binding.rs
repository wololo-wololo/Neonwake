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
    Blocked(Blocker),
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
    /// Weak definitions/imports reject. All metadata/dependency obligations stay
    /// available through report(); no declaration is implicitly discharged.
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
            } else if req.source.binding == 2 {
                Resolution::Blocked(Blocker::WeakPolicy)
            } else if req.definition != Definition::Undefined {
                Resolution::Definition {
                    module: req.module_index,
                    symbol: req.symbol_index,
                }
            } else if req.outcome == Outcome::ExactCandidate {
                match report.candidates(index) {
                    Some([candidate]) if candidate.source.binding == 1 => Resolution::Definition {
                        module: candidate.module_index,
                        symbol: candidate.symbol_index,
                    },
                    Some([_]) => Resolution::Blocked(Blocker::WeakPolicy),
                    _ => Resolution::Blocked(Blocker::Preflight(Outcome::AmbiguousCandidates)),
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
            if *binding != Resolution::Blocked(Blocker::Preflight(Outcome::MissingProvider)) {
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
}
