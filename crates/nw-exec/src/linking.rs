//! Non-executing #65 adapters. Static TLS identities are minted from the exact
//! supplied process, never module ordinals or a caller-provided integer.
#![forbid(unsafe_code)]
use crate::tls::{StaticTlsPlan, TlsCaps, TlsLayout, TlsModuleId, TlsRelocation};
use nw_loader::container::sparse::{
    SparseProcessPlan,
    linked::tls::{Error, Kind, Request, Resolver},
};

/// A one-use resolver retained by the loader's diagnostic image. Construction
/// does not choose a console TCB ABI: callers supply the researched layout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TlsProfile {
    /// Common zero-word subset; unresolved producer conventions reject.
    CommonSubset,
    /// The pinned FreeBSD amd64 helper's in-place addition convention.
    FreeBsdAmd64,
}
pub struct StaticTls {
    layout: TlsLayout,
    caps: TlsCaps,
    profile: TlsProfile,
    plan: Option<StaticTlsPlan>,
    modules: Vec<Option<TlsModuleId>>,
    /// The plan moved to a runtime owner; this adapter never prepares again.
    retired: bool,
}
impl StaticTls {
    pub fn new(layout: TlsLayout, caps: TlsCaps, profile: TlsProfile) -> Self {
        Self {
            layout,
            caps,
            profile,
            plan: None,
            modules: Vec::new(),
            retired: false,
        }
    }
    pub fn plan(&self) -> Option<&StaticTlsPlan> {
        self.plan.as_ref()
    }
    pub fn profile(&self) -> TlsProfile {
        self.profile
    }
    pub fn module_id(&self, module: usize) -> Option<TlsModuleId> {
        self.modules.get(module).copied().flatten()
    }
    /// Moves the exact prepared plan out, once, so a thread pool can own the
    /// generation that relocation wrote. Module identities stay readable. The
    /// adapter then refuses further preparation and relocation values, so it
    /// can never mint a second plan for the same image.
    pub fn take_plan(&mut self) -> Option<StaticTlsPlan> {
        let plan = self.plan.take()?;
        self.retired = true;
        Some(plan)
    }
}
impl Resolver for StaticTls {
    fn prepare(
        &mut self,
        process: &SparseProcessPlan<'_>,
        workspace: usize,
    ) -> Result<usize, Error> {
        if self.plan.is_some() || self.retired {
            return Err(Error::Layout);
        }
        let count = process
            .modules()
            .iter()
            .map(|m| m.metadata().tls().len())
            .sum::<usize>();
        // Includes descriptor-reference scratch, output identities and the TLS
        // planner's Slot storage, with a conservative fixed allowance per slot.
        // Admission precedes all adapter allocations, not just guest storage.
        let charge = count
            .checked_mul(256)
            .and_then(|n| n.checked_add(process.modules().len() * size_of::<Option<TlsModuleId>>()))
            .ok_or(Error::Limit)?;
        if charge > workspace {
            return Err(Error::Limit);
        }
        let mut descriptors = Vec::new();
        descriptors
            .try_reserve_exact(count)
            .map_err(|_| Error::Allocation)?;
        let mut modules = Vec::new();
        modules
            .try_reserve_exact(process.modules().len())
            .map_err(|_| Error::Allocation)?;
        for module in process.modules() {
            if module.metadata().tls().len() > 1 {
                return Err(Error::Module);
            }
            descriptors.extend(module.metadata().tls());
        }
        let plan =
            StaticTlsPlan::new(&descriptors, self.layout, self.caps).map_err(|e| match e {
                crate::tls::Error::Limit | crate::tls::Error::Overflow => Error::Limit,
                _ => Error::Layout,
            })?;
        let mut position = 0;
        for module in process.modules() {
            modules.push(if module.metadata().tls().is_empty() {
                None
            } else {
                let id = plan.module_id(position).ok_or(Error::Module)?;
                position += 1;
                Some(id)
            });
        }
        self.modules = modules;
        self.plan = Some(plan);
        Ok(charge)
    }
    fn value(&self, request: Request) -> Result<u64, Error> {
        if request.current_module >= self.modules.len() {
            return Err(Error::Module);
        }
        if self.profile == TlsProfile::CommonSubset
            && (matches!(request.kind, Kind::DtpMod64 | Kind::DtpOff64) && request.old_word != 0
                || request.kind == Kind::DtpMod64 && request.addend != 0)
        {
            return Err(Error::UnsupportedProfile);
        }
        let id = self
            .module_id(request.defining_module)
            .ok_or(Error::Module)?;
        self.plan
            .as_ref()
            .ok_or(Error::Layout)?
            .relocation_value(
                match request.kind {
                    Kind::DtpMod64 => TlsRelocation::DtpMod64,
                    Kind::DtpOff64 => TlsRelocation::DtpOff64,
                    Kind::TpOff64 => TlsRelocation::TpOff64,
                },
                id,
                request.symbol_offset,
                request.addend,
                request.old_word,
            )
            .map_err(|_| Error::Relocation)
    }
}

#[cfg(test)]
mod oracle;
#[cfg(test)]
mod tests {
    use super::*;
    use nw_loader::container::{
        sparse::{Role, linked},
        test_fixtures::*,
    };
    use nw_memory::GuestVa;
    fn resolver() -> StaticTls {
        StaticTls::new(
            TlsLayout::FREEBSD_AMD64,
            TlsCaps::MAX,
            TlsProfile::FreeBsdAmd64,
        )
    }
    fn tls_import() -> Spec {
        let mut spec = Spec::importer();
        spec.attrs.clear();
        spec.symbols[0].kind = 6;
        spec.relocs = vec![(16, 1)];
        spec
    }
    fn tls_provider() -> Spec {
        let mut spec = Spec::provider();
        spec.tls = true;
        spec.symbols[0].kind = 6;
        spec.symbols[0].value = 0;
        spec
    }
    // Mutate an authored fixture's data LOAD, using its explicit physical map.
    fn data_write(bytes: &mut [u8], address: u64, word: u64) {
        let physical = get64(bytes, 32 + 3 * 32 + 8) as usize;
        put64(bytes, physical + (address - 0x18000) as usize, word);
    }
    #[test]
    fn tls_uses_defining_plan_id_old_word_and_post_relocation_template() {
        let mut provider = tls_provider();
        provider.relocs = vec![(16, 0)];
        let mut inputs = pair(&tls_import(), &provider);
        let process = checked(&inputs);
        let a = process.modules()[0].metadata().relocations()[0].target;
        let b = process.modules()[1].metadata().relocations()[0].target;
        drop(process);
        data_write(&mut inputs[0], a, 17);
        data_write(&mut inputs[1], b, u64::MAX);
        // Move the provider TLS template onto its relocation target. Initialized
        // bytes then have an independent before/after oracle (MAX -> 0).
        let bytes = &mut inputs[1];
        let elf = 32 + usize::from(u16::from_le_bytes([bytes[24], bytes[25]])) * 32;
        let tls = elf + 64 + 4 * 56;
        put64(bytes, tls + 8, 0x8000 + b - 0x18000);
        put64(bytes, tls + 16, b);
        let before = inputs.clone();
        let image = checked(&inputs)
            .link_diagnostic_with_tls(Default::default(), resolver())
            .unwrap();
        let ids = image.tls_resolver();
        assert_eq!(ids.module_id(0), None);
        let id = ids.module_id(1).unwrap();
        assert_eq!(
            id.index(),
            1,
            "TLS ids are not supplied module indexes or ordinals"
        );
        let mut word = [0; 8];
        image.memory().read_exact(GuestVa(a), &mut word).unwrap();
        assert_eq!(u64::from_le_bytes(word), 18);
        image
            .memory()
            .read_exact(GuestVa((1 << 32) + b), &mut word)
            .unwrap();
        assert_eq!(word, [0; 8]);
        assert_eq!(image.tls_templates().len(), 1);
        assert_eq!(image.tls_templates()[0].module_index(), 1);
        assert_eq!(image.tls_templates()[0].bytes(), &[0; 8]);
        let other = StaticTlsPlan::new(
            &[&image.plan().modules()[1].metadata().tls()[0]],
            TlsLayout::FREEBSD_AMD64,
            TlsCaps::MAX,
        )
        .unwrap();
        assert_eq!(other.tp_offset(id), Err(crate::tls::Error::StaleModule));
        assert_eq!(image.extension_gate(), linked::tls::Gate::PolicyUnverified);
        image.close().unwrap();
        assert_eq!(inputs, before);
    }
    #[test]
    fn current_module_missing_tls_and_reused_resolver_reject() {
        let mut main = Spec::provider();
        main.relocs = vec![(16, 0)];
        let inputs = vec![bytes(&main, Role::Main)];
        let error = checked(&inputs)
            .link_diagnostic_with_tls(Default::default(), resolver())
            .unwrap_err();
        assert_eq!(error.cause, linked::Error::Tls(Error::Module));
        assert_eq!(error.cleanup, None);
        let mut adapter = resolver();
        let plan = checked(&inputs);
        assert!(adapter.prepare(&plan, 0).is_err());
        adapter.prepare(&plan, 1 << 20).unwrap();
        assert_eq!(adapter.prepare(&plan, 1 << 20), Err(Error::Layout));
        // A taken plan retires the adapter: it is never prepared again, so
        // identities it minted cannot be reissued under a second generation.
        let taken = adapter.take_plan().unwrap();
        assert!(adapter.take_plan().is_none());
        assert_eq!(adapter.prepare(&plan, 1 << 20), Err(Error::Layout));
        drop(taken);
        let inputs = pair(&tls_import(), &tls_provider());
        assert_eq!(
            checked(&inputs)
                .link_diagnostic(Default::default())
                .unwrap_err()
                .cause,
            linked::Error::Tls(Error::Required)
        );
    }
    #[test]
    fn two_tls_modules_with_non_tls_gap_use_defining_offsets_and_named_profile() {
        let mut main = tls_import();
        main.tls = true;
        main.relocs = vec![(16, 0), (16, 1), (17, 1), (18, 1)];
        let mut gap = Spec::provider();
        gap.names.clear();
        gap.symbols.clear();
        let mut provider = tls_provider();
        provider.symbols[0].value = 8;
        let mut inputs = vec![
            bytes(&main, Role::Main),
            bytes(&gap, Role::Shared),
            bytes(&provider, Role::Shared),
        ];
        let process = checked(&inputs);
        let targets: Vec<_> = process.modules()[0]
            .metadata()
            .relocations()
            .iter()
            .map(|r| r.target)
            .collect();
        let report =
            nw_loader::container::linkage::LinkageReport::new(&process, Default::default())
                .unwrap();
        assert_eq!(report.relocation_requirements().tls_module_offset, 1);
        assert_eq!(report.relocation_requirements().tls_tp_offset, 1);
        drop(report);
        drop(process);
        for (i, old) in [3, 5, 7, u64::MAX].into_iter().enumerate() {
            data_write(&mut inputs[0], targets[i], old);
            if i >= 2 {
                data_write(
                    &mut inputs[0],
                    targets[0] - 4 * 24 + i as u64 * 24 + 16,
                    (-3i64) as u64,
                );
            }
        }
        let image = checked(&inputs)
            .link_diagnostic_with_tls(Default::default(), resolver())
            .unwrap();
        let tls = image.tls_resolver();
        assert_eq!(tls.module_id(0).unwrap().index(), 1);
        assert_eq!(tls.module_id(1), None);
        let second = tls.module_id(2).unwrap();
        assert_eq!(second.index(), 2);
        let distance = tls.plan().unwrap().tp_offset(second).unwrap();
        for (target, expected) in targets.iter().zip([4, 7, 12, 5u64.wrapping_sub(distance)]) {
            let mut word = [0; 8];
            image
                .memory()
                .read_exact(GuestVa(*target), &mut word)
                .unwrap();
            assert_eq!(u64::from_le_bytes(word), expected);
        }
        image.close().unwrap();
        let common = || {
            StaticTls::new(
                TlsLayout::FREEBSD_AMD64,
                TlsCaps::MAX,
                TlsProfile::CommonSubset,
            )
        };
        assert_eq!(
            checked(&inputs)
                .link_diagnostic_with_tls(Default::default(), common())
                .unwrap_err()
                .cause,
            linked::Error::Tls(Error::UnsupportedProfile)
        );
        for target in &targets[..3] {
            data_write(&mut inputs[0], *target, 0);
        }
        checked(&inputs)
            .link_diagnostic_with_tls(Default::default(), common())
            .unwrap()
            .close()
            .unwrap();
        data_write(&mut inputs[0], targets[0] - 4 * 24 + 16, 1);
        assert_eq!(
            checked(&inputs)
                .link_diagnostic_with_tls(Default::default(), common())
                .unwrap_err()
                .cause,
            linked::Error::Tls(Error::UnsupportedProfile)
        );
    }
    #[test]
    fn new_tls_kinds_require_nonzero_tls_symbols_and_bounded_offsets() {
        use nw_loader::container::{Container, dynamic};
        for kind in [17, 18] {
            for symbol in [0, 1] {
                let mut main = Spec::importer();
                main.relocs = vec![(kind, symbol)];
                let input = bytes(&main, Role::Main);
                assert!(matches!(
                    Container::parse(&input)
                        .unwrap()
                        .program_payloads()
                        .unwrap()
                        .inspect_dynamic(),
                    Err(dynamic::Error::Relocations)
                ));
            }
            for addend in [-1i64, 0, 64, 65, i64::MAX] {
                let mut main = tls_import();
                main.relocs = vec![(kind, 1)];
                let mut inputs = pair(&main, &tls_provider());
                let target = checked(&inputs).modules()[0].metadata().relocations()[0].target;
                data_write(&mut inputs[0], target - 24 + 16, addend as u64);
                let result =
                    checked(&inputs).link_diagnostic_with_tls(Default::default(), resolver());
                if (0..=64).contains(&addend) {
                    result.unwrap().close().unwrap();
                } else {
                    assert_eq!(
                        result.unwrap_err().cause,
                        linked::Error::Tls(Error::Relocation)
                    );
                }
            }
        }
    }
    #[test]
    fn failed_prepare_does_not_retain_uncharged_capacity_on_retry() {
        let many: Vec<_> = (0..64)
            .map(|i| {
                bytes(
                    &tls_provider(),
                    if i == 0 { Role::Main } else { Role::Shared },
                )
            })
            .collect();
        let mut adapter = StaticTls::new(
            TlsLayout::FREEBSD_AMD64,
            TlsCaps {
                modules: 0,
                ..TlsCaps::MAX
            },
            TlsProfile::CommonSubset,
        );
        assert_eq!(adapter.prepare(&checked(&many), 1 << 20), Err(Error::Limit));
        assert_eq!(adapter.modules.capacity(), 0);
        assert!(adapter.plan.is_none());
        let input = vec![bytes(&Spec::provider(), Role::Main)];
        let bound = adapter
            .prepare(&checked(&input), size_of::<Option<TlsModuleId>>())
            .unwrap();
        assert_eq!(
            bound,
            adapter.modules.capacity() * size_of::<Option<TlsModuleId>>()
        );
    }
}
