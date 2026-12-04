//! Bounded, non-writing ordinary relocation plan. TLS integration is explicit.
use super::{
    binding::{BindingPlan, Resolution},
    relocation::{self, Value},
};
use nw_memory::GuestVa;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Limit,
    Allocation,
    UnresolvedSymbol,
    TlsRequired,
    Overflow,
    Overlap,
    Arithmetic(relocation::Error),
    ServiceAddend,
    /// A proven-absent weak symbol used by a TLS or non-64-bit/GOT/PLT
    /// relocation kind, or with a nonzero addend.
    AbsentWeakUse,
    /// A resolver object used by a relocation other than 64-bit or GLOB_DAT,
    /// or by a 64-bit relocation whose addend is outside the object.
    ObjectUse,
    /// A deferred-stop entry used by a relocation kind other than 64-bit,
    /// GLOB_DAT or JUMP_SLOT, or with a nonzero addend.
    DeferredUse,
}
/// Whether a relocation may use a proven-absent weak symbol: gABI S = 0, written
/// only through 64-bit (`R_X86_64_64`), GLOB_DAT and JUMP_SLOT relocations with
/// addend zero. A nonzero addend would fabricate a non-null pointer; every other
/// kind, TLS included, is not an admitted absent-weak use.
fn absent_weak_use_admitted(kind: u32, addend: i64) -> bool {
    matches!(kind, 1 | 6 | 7) && addend == 0
}
/// Checks every relocation use of a proven-absent weak symbol against the rule
/// `PatchPlan` applies, without building patches and whether or not other rows
/// are still unresolved. Returns the number of absent-weak uses.
/// Uses whose symbol index lies outside the module's table are not absent-weak
/// uses here; the patch plan refuses them. O(R) time for R relocation records,
/// no allocation and no source mutation.
///
/// # Errors
///
/// Returns [`Error::AbsentWeakUse`] for the first inadmissible absent-weak use
/// in module and record order.
pub fn check_absent_weak_uses(bindings: &BindingPlan<'_, '_>) -> Result<usize, Error> {
    let mut uses = 0;
    let mut first = 0;
    for module in bindings.report().plan().modules() {
        let count = module.metadata().symbols().len();
        let module_resolutions = &bindings.resolutions()[first..first + count];
        for record in module.metadata().relocations() {
            if record.symbol != 0
                && module_resolutions
                    .get(record.symbol as usize)
                    .is_some_and(|r| *r == Resolution::AbsentWeak)
            {
                if !absent_weak_use_admitted(record.kind, record.addend) {
                    return Err(Error::AbsentWeakUse);
                }
                uses += 1;
            }
        }
        first += count;
    }
    Ok(uses)
}
pub struct Patch {
    pub(in crate::container) address: GuestVa,
    pub(in crate::container) bytes: [u8; 8],
}
pub(in crate::container) struct TlsPatch {
    pub kind: super::sparse::linked::tls::Kind,
    pub address: GuestVa,
    pub current_module: usize,
    pub defining_module: usize,
    pub symbol_offset: u64,
    pub addend: i64,
}
impl Patch {
    pub fn address(&self) -> GuestVa {
        self.address
    }
    pub fn bytes(&self) -> &[u8; 8] {
        &self.bytes
    }
}
/// Keeps the binding/source owners borrowed; patch bytes alone carry no write
/// capability and cannot authorize execution or discard the policy gate.
pub struct PatchPlan<'b, 'r, 'a> {
    bindings: &'b BindingPlan<'r, 'a>,
    patches: Vec<Patch>,
    tls: Vec<TlsPatch>,
}
impl<'b, 'r, 'a> PatchPlan<'b, 'r, 'a> {
    /// O(N + R log R) time, O(R) additional storage. No source/Memory mutation.
    /// Every required symbol must resolve; TLS needs the typed exec adapter.
    pub fn ordinary(bindings: &'b BindingPlan<'r, 'a>) -> Result<Self, Error> {
        Self::build(bindings, false)
    }
    pub(in crate::container) fn including_tls(
        bindings: &'b BindingPlan<'r, 'a>,
    ) -> Result<Self, Error> {
        Self::build(bindings, true)
    }
    fn build(bindings: &'b BindingPlan<'r, 'a>, allow_tls: bool) -> Result<Self, Error> {
        if bindings
            .resolutions()
            .iter()
            .any(|r| matches!(r, Resolution::Blocked(_)))
        {
            return Err(Error::UnresolvedSymbol);
        }
        let report = bindings.report();
        let count = report.plan().modules().iter().try_fold(0usize, |n, m| {
            n.checked_add(m.metadata().relocations().len())
                .filter(|n| *n <= 1_000_000)
                .ok_or(Error::Limit)
        })?;
        let mut patches = Vec::new();
        patches
            .try_reserve_exact(count)
            .map_err(|_| Error::Allocation)?;
        let tls_count = if allow_tls {
            report
                .plan()
                .modules()
                .iter()
                .map(|m| {
                    m.metadata()
                        .relocations()
                        .iter()
                        .filter(|r| matches!(r.kind, 16..=18))
                        .count()
                })
                .sum()
        } else {
            0
        };
        let mut tls = Vec::new();
        tls.try_reserve_exact(tls_count)
            .map_err(|_| Error::Allocation)?;
        let mut first = 0;
        for (current_module, module) in report.plan().modules().iter().enumerate() {
            let bias = module.layout().placement().bias;
            for record in module.metadata().relocations() {
                if matches!(record.kind, 16..=18) && allow_tls {
                    let (defining_module, symbol_offset) = if record.symbol == 0 {
                        (current_module, 0)
                    } else {
                        let Some(Resolution::Definition { module, symbol }) =
                            bindings.resolutions().get(first + record.symbol as usize)
                        else {
                            return Err(Error::UnresolvedSymbol);
                        };
                        let definition =
                            &report.plan().modules()[*module].metadata().symbols()[*symbol];
                        if definition.kind != 6 {
                            return Err(Error::TlsRequired);
                        }
                        (*module, definition.value)
                    };
                    tls.push(TlsPatch {
                        kind: match record.kind {
                            16 => super::sparse::linked::tls::Kind::DtpMod64,
                            17 => super::sparse::linked::tls::Kind::DtpOff64,
                            _ => super::sparse::linked::tls::Kind::TpOff64,
                        },
                        address: GuestVa(bias.checked_add(record.target).ok_or(Error::Overflow)?),
                        current_module,
                        defining_module,
                        symbol_offset,
                        addend: record.addend,
                    });
                    continue;
                }
                if matches!(record.kind, 16..=23 | 34..=36) {
                    return Err(Error::TlsRequired);
                }
                let symbol = if record.symbol == 0 {
                    None
                } else {
                    let resolution = bindings
                        .resolutions()
                        .get(first + record.symbol as usize)
                        .ok_or(Error::UnresolvedSymbol)?;
                    if *resolution == Resolution::AbsentWeak {
                        // TLS kinds are refused above, so for them the kind
                        // check is defensive.
                        if !absent_weak_use_admitted(record.kind, record.addend) {
                            return Err(Error::AbsentWeakUse);
                        }
                        Some(Value::Absolute(0))
                    } else if let Resolution::Object { address, size, .. } = *resolution {
                        // GLOB_DAT is S; a 64-bit address may point inside
                        // the object (0 <= A < size), never past or before it.
                        let inside = u64::try_from(record.addend).is_ok_and(|a| a < size);
                        if !(record.kind == 6 || record.kind == 1 && inside) {
                            return Err(Error::ObjectUse);
                        }
                        Some(Value::Address(address.0))
                    } else if let Resolution::Deferred { entry } = resolution {
                        // An exact entry keeps the first use attributable.
                        if !matches!(record.kind, 1 | 6 | 7) || record.addend != 0 {
                            return Err(Error::DeferredUse);
                        }
                        Some(Value::Address(entry.0))
                    } else if let Resolution::Service { entry, .. } = resolution {
                        if matches!(record.kind, 1 | 7) && record.addend != 0 {
                            return Err(Error::ServiceAddend);
                        }
                        Some(Value::Address(entry.0))
                    } else {
                        let Resolution::Definition { module, symbol } = *resolution else {
                            return Err(Error::UnresolvedSymbol);
                        };
                        let owner = &report.plan().modules()[module];
                        let symbol = &owner.metadata().symbols()[symbol];
                        if symbol.kind == 6 {
                            return Err(Error::TlsRequired);
                        }
                        Some(if symbol.section == 0xfff1 {
                            Value::Absolute(symbol.value)
                        } else {
                            Value::Address(
                                owner
                                    .layout()
                                    .placement()
                                    .bias
                                    .checked_add(symbol.value)
                                    .ok_or(Error::Overflow)?,
                            )
                        })
                    }
                };
                if let Some(bytes) = relocation::calculate(record.kind, bias, symbol, record.addend)
                    .map_err(Error::Arithmetic)?
                {
                    // Inspector proves the original eight-byte writable LOAD
                    // extent; the sparse planner checked the whole biased LOAD.
                    let address = bias.checked_add(record.target).ok_or(Error::Overflow)?;
                    address.checked_add(8).ok_or(Error::Overflow)?;
                    patches.push(Patch {
                        address: GuestVa(address),
                        bytes,
                    });
                }
            }
            first += module.metadata().symbols().len();
        }
        patches.sort_unstable_by_key(|p| p.address);
        if patches
            .windows(2)
            .any(|p| p[0].address.0 + 8 > p[1].address.0)
        {
            return Err(Error::Overlap);
        }
        Ok(Self {
            bindings,
            patches,
            tls,
        })
    }
    pub fn bindings(&self) -> &'b BindingPlan<'r, 'a> {
        self.bindings
    }
    pub fn patches(&self) -> &[Patch] {
        &self.patches
    }
    pub(in crate::container) fn into_parts(self) -> (Vec<Patch>, Vec<TlsPatch>) {
        (self.patches, self.tls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::{
        linkage::LinkageReport,
        test_fixtures::{Spec, checked, pair},
    };
    #[test]
    fn cross_module_patch_uses_defining_bias_and_does_not_change_input() {
        let inputs = pair(&Spec::importer(), &Spec::provider());
        let before = inputs.clone();
        let process = checked(&inputs);
        let report = LinkageReport::new(&process, Default::default()).unwrap();
        let bindings = BindingPlan::strict_diagnostic(&report).unwrap();
        let plan = PatchPlan::ordinary(&bindings).unwrap();
        assert_eq!(plan.patches().len(), 1);
        assert_eq!(
            u64::from_le_bytes(*plan.patches()[0].bytes()),
            (1 << 32) + 0x8000
        );
        assert_eq!(
            plan.patches()[0].address().0,
            process.modules()[0].metadata().relocations()[0].target
        );
        assert!(std::ptr::eq(plan.bindings(), &bindings));
        assert_eq!(inputs, before);
    }
    #[test]
    fn absolute_zero_and_missing_provider_are_not_conflated() {
        for missing in [false, true] {
            let mut provider = Spec::provider();
            provider.symbols[0].section = 0xfff1;
            provider.symbols[0].value = 0;
            if missing {
                provider.names[0].3.push(b'x');
            }
            let inputs = pair(&Spec::importer(), &provider);
            let process = checked(&inputs);
            let report = LinkageReport::new(&process, Default::default()).unwrap();
            let bindings = BindingPlan::strict_diagnostic(&report).unwrap();
            let result = PatchPlan::ordinary(&bindings);
            if missing {
                assert!(matches!(result, Err(Error::UnresolvedSymbol)));
            } else {
                assert_eq!(result.unwrap().patches()[0].bytes(), &[0; 8]);
            }
        }
    }
}
