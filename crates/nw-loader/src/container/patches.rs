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
}
pub struct Patch {
    address: GuestVa,
    bytes: [u8; 8],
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
}
impl<'b, 'r, 'a> PatchPlan<'b, 'r, 'a> {
    /// O(N + R log R) time, O(R) additional storage. No source/Memory mutation.
    /// Every required symbol must resolve; TLS needs the typed exec adapter.
    pub fn ordinary(bindings: &'b BindingPlan<'r, 'a>) -> Result<Self, Error> {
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
        let mut first = 0;
        for module in report.plan().modules() {
            let bias = module.layout().placement().bias;
            for record in module.metadata().relocations() {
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
        Ok(Self { bindings, patches })
    }
    pub fn bindings(&self) -> &'b BindingPlan<'r, 'a> {
        self.bindings
    }
    pub fn patches(&self) -> &[Patch] {
        &self.patches
    }
    pub(in crate::container) fn into_patches(self) -> Vec<Patch> {
        self.patches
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
