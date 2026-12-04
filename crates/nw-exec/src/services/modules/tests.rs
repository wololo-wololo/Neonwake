use super::*;
use crate::services::{ProviderKey, Registry, Service};

fn key(module: &'static [u8], nid: &'static [u8]) -> ProviderKey<'static> {
    ProviderKey {
        module,
        library: b"library",
        nid,
        module_version: 0x102,
        library_version: 7,
    }
}
/// Two singleton-family providers in two authored modules, both covered,
/// and a third module with a provider but no coverage.
fn catalog() -> Catalog {
    let pairs = [
        (key(b"alpha", b"ABCDEFGHIJK"), Service::PosixClockGettime),
        (key(b"beta", b"BCDEFGHIJKL"), Service::StaticTlsGetAddr),
        (key(b"gamma", b"CDEFGHIJKLM"), Service::PosixClockGettime),
    ];
    let providers: Vec<_> = pairs.iter().map(|(k, s)| s.provider(*k)).collect();
    Catalog::new(
        Registry::new(&providers).unwrap(),
        &pairs,
        &[cover(b"alpha"), cover(b"beta")],
        &[],
        &[],
        1 << 20,
    )
    .unwrap()
}
fn cover(module: &'static [u8]) -> Coverage {
    Coverage {
        module,
        version: 0x102,
    }
}
fn entry(id: u32, module: &'static [u8]) -> SystemModule {
    SystemModule {
        id,
        coverage: cover(module),
    }
}
fn refusal(operation: Operation, reason: Reason, id: u32) -> Refusal {
    Refusal {
        operation,
        reason,
        id,
    }
}

#[test]
fn covered_identifiers_activate_and_release_balanced() {
    let c = catalog();
    let mut t = SystemModules::new(&c, &[entry(0x8000_0010, b"beta"), entry(3, b"alpha")]).unwrap();
    assert_eq!(t.activations(3), Some(0));
    assert_eq!(t.activations(4), None);
    for _ in 0..3 {
        t.load(3).unwrap();
    }
    t.load(0x8000_0010).unwrap();
    assert_eq!(t.activations(3), Some(3));
    assert_eq!(t.activations(0x8000_0010), Some(1));
    for left in (0..3).rev() {
        t.unload(3).unwrap();
        assert_eq!(t.activations(3), Some(left));
    }
    // The other identifier's count is independent.
    assert_eq!(t.activations(0x8000_0010), Some(1));
    assert_eq!(t.first_stop(), None);
}

#[test]
fn undeclared_identifiers_never_succeed() {
    let c = catalog();
    let mut t = SystemModules::new(&c, &[entry(3, b"alpha")]).unwrap();
    for id in [0, 2, 4, u32::MAX] {
        assert_eq!(
            t.load(id),
            Err(refusal(Operation::SystemLoad, Reason::Unqualified, id))
        );
        assert_eq!(
            t.unload(id),
            Err(refusal(Operation::SystemUnload, Reason::Unqualified, id))
        );
    }
    // An empty table qualifies nothing.
    let mut empty = SystemModules::new(&c, &[]).unwrap();
    assert_eq!(
        empty.load(3),
        Err(refusal(Operation::SystemLoad, Reason::Unqualified, 3))
    );
}

#[test]
fn release_without_activation_is_refused_not_retired() {
    let c = catalog();
    let mut t = SystemModules::new(&c, &[entry(3, b"alpha")]).unwrap();
    assert_eq!(
        t.unload(3),
        Err(refusal(Operation::SystemUnload, Reason::Retirement, 3))
    );
    assert_eq!(t.activations(3), Some(0));
    t.load(3).unwrap();
    t.unload(3).unwrap();
    assert_eq!(
        t.unload(3),
        Err(refusal(Operation::SystemUnload, Reason::Retirement, 3))
    );
    // The catalog still covers the module: nothing was retired.
    assert!(c.covers(b"alpha", 0x102));
    assert_eq!(t.activations(3), Some(0));
}

#[test]
fn activation_overflow_is_refused_without_wrapping() {
    let c = catalog();
    let mut t = SystemModules::new(&c, &[entry(3, b"alpha")]).unwrap();
    t.active[0] = u32::MAX;
    assert_eq!(
        t.load(3),
        Err(refusal(Operation::SystemLoad, Reason::Limit, 3))
    );
    assert_eq!(t.activations(3), Some(u32::MAX));
}

#[test]
fn image_lifecycle_is_always_refused() {
    let c = catalog();
    let mut t = SystemModules::new(&c, &[entry(3, b"alpha")]).unwrap();
    for (image, op) in [
        (Image::LoadStart, Operation::ImageLoadStart),
        (Image::StopUnload, Operation::ImageStopUnload),
    ] {
        assert_eq!(t.image(image), refusal(op, Reason::ImageLifecycle, 0));
    }
    // Image refusals change no activation.
    assert_eq!(t.activations(3), Some(0));
}

#[test]
fn first_refusal_is_retained() {
    let c = catalog();
    let mut t = SystemModules::new(&c, &[entry(3, b"alpha")]).unwrap();
    t.load(3).unwrap();
    let first = t.image(Image::LoadStart);
    assert_eq!(t.first_stop(), Some(first));
    t.load(9).unwrap_err();
    t.unload(3).unwrap();
    t.unload(3).unwrap_err();
    assert_eq!(t.first_stop(), Some(first));
}

#[test]
fn a_table_is_issued_by_exactly_one_catalog() {
    let c = catalog();
    // Identical declarations, but another catalog generation.
    let other = catalog();
    let t = SystemModules::new(&c, &[entry(3, b"alpha")]).unwrap();
    assert!(t.issued_by(&c));
    assert!(!t.issued_by(&other));
    assert!(SystemModules::new(&other, &[]).unwrap().issued_by(&other));
}

#[test]
fn building_requires_exact_coverage_and_unique_identity() {
    let c = catalog();
    // A provider without coverage, an unknown module and another version.
    let mut other_version = entry(1, b"alpha");
    other_version.coverage.version = 0x103;
    for bad in [entry(1, b"gamma"), entry(1, b"delta"), other_version] {
        assert_eq!(
            SystemModules::new(&c, &[entry(0, b"beta"), bad]).err(),
            Some(ModuleError::Uncovered(1))
        );
    }
    assert_eq!(
        SystemModules::new(
            &c,
            &[entry(5, b"alpha"), entry(6, b"beta"), entry(7, b"beta")]
        )
        .err(),
        Some(ModuleError::DuplicateCoverage(1, 2))
    );
    assert_eq!(
        SystemModules::new(&c, &[entry(5, b"alpha"), entry(5, b"beta")]).err(),
        Some(ModuleError::DuplicateId(0, 1))
    );
    let many = vec![entry(0, b"alpha"); MAX_SYSTEM_MODULES + 1];
    assert_eq!(
        SystemModules::new(&c, &many).err(),
        Some(ModuleError::Limit)
    );
}

#[test]
fn lookups_are_independent_of_declaration_order() {
    let c = catalog();
    let a = [entry(7, b"alpha"), entry(2, b"beta")];
    let b = [entry(2, b"beta"), entry(7, b"alpha")];
    let (mut x, mut y) = (
        SystemModules::new(&c, &a).unwrap(),
        SystemModules::new(&c, &b).unwrap(),
    );
    for id in 0..10 {
        assert_eq!(x.load(id).is_ok(), y.load(id).is_ok());
        assert_eq!(x.activations(id), y.activations(id));
    }
    assert_eq!(&*x.ids, &[2, 7]);
}

#[test]
fn refusal_and_table_codes_are_all_distinct() {
    let reasons = [
        Reason::Unqualified,
        Reason::Retirement,
        Reason::Limit,
        Reason::ImageLifecycle,
    ]
    .map(Reason::code);
    let errors = [
        ModuleError::Limit,
        ModuleError::Uncovered(0),
        ModuleError::DuplicateId(0, 1),
        ModuleError::DuplicateCoverage(0, 1),
        ModuleError::Allocation,
    ]
    .map(ModuleError::code);
    let codes: Vec<_> = reasons.iter().chain(&errors).collect();
    for (i, a) in codes.iter().enumerate() {
        assert!(codes[i + 1..].iter().all(|b| a != b));
    }
}

/// Every declared identifier activates and releases, and an absent one is
/// refused, at 1, 64 and the maximum 4,096 covered modules.
#[test]
fn growth_at_three_sizes() {
    for size in [1usize, 64, MAX_SYSTEM_MODULES] {
        let names: Vec<&'static [u8]> = (0..size)
            .map(|i| &*Box::leak(format!("module-{i:05}").into_bytes().into_boxed_slice()))
            .collect();
        let pairs: Vec<_> = names
            .iter()
            .map(|&m| (key(m, b"ABCDEFGHIJK"), Service::PosixClockGettime))
            .collect();
        let providers: Vec<_> = pairs.iter().map(|(k, s)| s.provider(*k)).collect();
        let coverage: Vec<_> = names.iter().map(|&m| cover(m)).collect();
        let registry = Registry::new(&providers).unwrap();
        let c = Catalog::new(registry, &pairs, &coverage, &[], &[], 1 << 24).unwrap();
        // Identifiers in reverse order of their modules, spaced by two.
        let entries: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(i, &m)| entry(2 * (size - i) as u32, m))
            .collect();
        let mut t = SystemModules::new(&c, &entries).unwrap();
        for e in &entries {
            t.load(e.id).unwrap();
            assert_eq!(t.activations(e.id), Some(1));
            assert_eq!(t.activations(e.id + 1), None);
            t.unload(e.id).unwrap();
        }
        assert!(t.load(1).is_err());
        assert_eq!(t.ids.len(), size);
    }
}
