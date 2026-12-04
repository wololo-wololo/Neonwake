//! Authored resolver-object matrix (#130): one owned canonical region, shared
//! addresses for every importer, internal guest pointers, relocation and layout
//! refusals, stale tokens and storage lifetime. No private input.
use super::services::{
    Error as SError, Layout, MAX_OBJECT_BYTES, MAX_OBJECTS, ObjectDecl, ObjectInit, Resolver,
    summarize,
};
use super::*;
use crate::container::{
    binding::{Blocker, Resolution},
    linkage::{Identity, LinkageReport, Outcome},
    sparse::{LAYOUT_PAGE, ModuleInput, ModulePlacement, Role},
    test_fixtures::*,
};
use nw_memory::Backend;

static GUARD: [u8; 64] = {
    let mut g = [0; 64];
    let mut i = 0;
    while i < 64 {
        g[i] = 0xa0 ^ i as u8;
        i += 1;
    }
    g
};
const NAME: &[u8] = b"run.bin\0";
const BASE: u64 = 0x10_0000;

/// Declarations 0..exported are findable; the fixture NID selects slot 0.
struct Objs {
    decls: Vec<ObjectDecl<'static>>,
    exported: usize,
    generation: u32,
    issue: u32,
    changed_first: Option<std::cell::Cell<bool>>,
}
impl Objs {
    fn guard() -> Self {
        Self {
            decls: vec![ObjectDecl {
                size: 64,
                align: 8,
                init: ObjectInit::Bytes(&GUARD),
            }],
            exported: 1,
            generation: 1,
            issue: 1,
            changed_first: None,
        }
    }
    fn name() -> Self {
        Self {
            decls: vec![
                ObjectDecl {
                    size: 8,
                    align: 8,
                    init: ObjectInit::Pointer {
                        target: 1,
                        offset: 0,
                    },
                },
                ObjectDecl {
                    size: NAME.len() as u64,
                    align: 1,
                    init: ObjectInit::Bytes(NAME),
                },
            ],
            ..Self::guard()
        }
    }
}
impl Resolver for Objs {
    type Token = (u32, usize);
    type Guests<'r> = ();
    fn slots(&self) -> usize {
        0
    }
    fn workspace_bound(&self) -> usize {
        0
    }
    fn find(&self, _: Identity<'_>) -> Result<Option<Self::Token>, SError> {
        Ok(None)
    }
    fn index(&self, _: Self::Token) -> Result<usize, SError> {
        Err(SError::Identity)
    }
    fn check_guests(&self, _: &LinkageReport<'_>) -> Result<(), SError> {
        Ok(())
    }
    fn supplies(&self, _: &(), report: &LinkageReport<'_>, dependency: usize) -> bool {
        report.dependencies()[dependency].outcome == Outcome::MissingProvider
    }
    fn object_count(&self) -> usize {
        self.decls.len()
    }
    fn object(&self, index: usize) -> Option<ObjectDecl<'_>> {
        if index == 0
            && self
                .changed_first
                .as_ref()
                .is_some_and(|seen| seen.replace(true))
        {
            return Some(ObjectDecl {
                size: 16,
                align: 8,
                init: ObjectInit::Bytes(&GUARD[8..24]),
            });
        }
        self.decls.get(index).copied()
    }
    fn find_object(&self, identity: Identity<'_>) -> Result<Option<Self::Token>, SError> {
        assert_eq!(identity.kind, 1, "only OBJECT identities are offered");
        Ok((identity.nid == NID).then_some((self.issue, 0)))
    }
    fn object_index(&self, (generation, slot): Self::Token) -> Result<usize, SError> {
        if generation != self.generation {
            return Err(SError::Stale);
        }
        (slot < self.exported)
            .then_some(slot)
            .ok_or(SError::Identity)
    }
}

fn importer(kind: u8, relocs: Vec<(u32, u32)>) -> Spec {
    let mut a = Spec::importer();
    a.attrs.clear();
    a.symbols[0].kind = kind;
    a.relocs = relocs;
    a
}
fn plan(inputs: &[Vec<u8>], backend: Backend) -> SparseProcessPlan<'_> {
    plan_with(inputs, backend, Default::default())
}
fn plan_with(
    inputs: &[Vec<u8>],
    backend: Backend,
    limits: crate::container::sparse::Limits,
) -> SparseProcessPlan<'_> {
    let modules: Vec<_> = inputs
        .iter()
        .enumerate()
        .map(|(i, b)| ModuleInput {
            bytes: b,
            placement: ModulePlacement {
                ordinal: i,
                role: if i == 0 { Role::Main } else { Role::Shared },
                bias: (i as u64) << 32,
            },
        })
        .collect();
    SparseProcessPlan::new(&modules, backend, limits).unwrap()
}
fn layout() -> Layout {
    Layout::new(GuestVa(16), &[])
        .unwrap()
        .with_objects(GuestVa(BASE))
        .unwrap()
}
type Image<'a> = DiagnosticLinkedImage<'a, tls::NoTls, Objs>;
fn link<'a>(
    inputs: &'a [Vec<u8>],
    backend: Backend,
    resolver: Objs,
    layout: Layout,
) -> Result<Image<'a>, BuildError> {
    plan(inputs, backend).link_diagnostic_with_services(
        Limits::default(),
        tls::NoTls,
        resolver,
        layout,
    )
}
fn cause(result: Result<Image<'_>, BuildError>) -> Error {
    let error = result.unwrap_err();
    assert_eq!(error.cleanup, None);
    error.cause
}
fn word(image: &Image<'_>, at: u64) -> u64 {
    let mut b = [0; 8];
    image.memory().read_exact(GuestVa(at), &mut b).unwrap();
    u64::from_le_bytes(b)
}
/// The relocated word of module `m`'s relocation `r`.
fn got(image: &Image<'_>, m: usize, r: usize) -> u64 {
    let module = &image.plan().modules()[m];
    word(
        image,
        module.layout().placement().bias + module.metadata().relocations()[r].target,
    )
}

#[test]
fn three_importers_share_one_owned_canonical_object() {
    for backend in [Backend::Model, Backend::Host] {
        let inputs = vec![
            bytes(&importer(1, vec![(6, 1)]), Role::Main),
            bytes(&importer(1, vec![(6, 1)]), Role::Shared),
            bytes(&importer(1, vec![(1, 1)]), Role::Shared),
        ];
        let cost = plan(&inputs, backend).cost();
        let image = link(&inputs, backend, Objs::guard(), layout()).unwrap();
        let storage = image.object_storage().unwrap();
        assert_eq!(storage.range.start(), GuestVa(BASE));
        assert_eq!(storage.range.len(), LAYOUT_PAGE);
        for m in 0..3 {
            assert_eq!(got(&image, m, 0), BASE, "module {m}");
            let row = image.plan().modules()[..m]
                .iter()
                .map(|p| p.metadata().symbols().len())
                .sum::<usize>()
                + 1;
            assert_eq!(
                image.bindings()[row],
                Resolution::Object {
                    slot: 0,
                    address: GuestVa(BASE),
                    size: 64
                }
            );
        }
        let mut guard = [0; 64];
        image
            .memory()
            .read_exact(GuestVa(BASE), &mut guard)
            .unwrap();
        assert_eq!(guard, GUARD);
        // The page tail past the declaration is untouched zero storage.
        let mut tail = [0xff; 8];
        image
            .memory()
            .read_exact(GuestVa(BASE + 64), &mut tail)
            .unwrap();
        assert_eq!(tail, [0; 8]);
        // One extra backing and one read-write mapping, both accounted.
        let stats = image.memory().stats().unwrap();
        assert_eq!(stats.backings, cost.mappings + 1);
        assert_eq!(
            stats.logical_bytes,
            cost.logical_bytes + LAYOUT_PAGE as usize
        );
        assert_eq!(stats.mappings, image.usage().mappings);
        assert_eq!(stats.mapped_view_bytes, image.usage().mapped_view_bytes);
        assert_eq!(image.usage().object_bytes, LAYOUT_PAGE as usize);
        assert_eq!(image.plan().memory_headroom(), 0);
        let lease = image.memory().lease_read(storage.mapping).unwrap();
        let (backing, version) = lease.backing_version().unwrap();
        assert_eq!(backing, storage.backing);
        assert!(version >= 1, "initial bytes published a canonical version");
        drop(lease);
        // The object stays writable guest storage, as its FreeBSD definition.
        image
            .memory()
            .write_exact(GuestVa(BASE + 8), &[7; 8])
            .unwrap();
        let target = image.object_target(GuestVa(BASE)).unwrap();
        assert_eq!(target.token(), (1, 0));
        assert!(image.object_target(GuestVa(BASE + 8)).is_none());
        assert!(image.object_target(GuestVa(BASE - 8)).is_none());
        assert!(image.service_target(GuestVa(BASE)).is_none());
        image.close().unwrap();
    }
}

#[test]
fn resolver_object_declarations_are_frozen_before_binding() {
    let resolver = || Objs {
        decls: vec![
            ObjectDecl {
                size: 8,
                align: 8,
                init: ObjectInit::Bytes(&GUARD[..8]),
            },
            ObjectDecl {
                size: 8,
                align: 8,
                init: ObjectInit::Bytes(&GUARD[24..32]),
            },
        ],
        changed_first: Some(std::cell::Cell::new(false)),
        ..Objs::guard()
    };
    let mut spec = importer(1, vec![(1, 1)]);
    spec.symbols[0].size = 0;
    let valid = vec![bytes_with_addends(&spec, Role::Main, &[0], 0)];
    let image = link(&valid, Backend::Model, resolver(), layout()).unwrap();
    assert_eq!(got(&image, 0, 0), BASE);
    assert_eq!(
        image.bindings()[1],
        Resolution::Object {
            slot: 0,
            address: GuestVa(BASE),
            size: 8
        },
    );
    let mut committed = [0; 16];
    image
        .memory()
        .read_exact(GuestVa(BASE), &mut committed)
        .unwrap();
    assert_eq!(committed[..8], GUARD[..8]);
    assert_eq!(committed[8..], GUARD[24..32]);
    image.close().unwrap();

    let crossing = vec![bytes_with_addends(&spec, Role::Main, &[8], 0)];
    assert_eq!(
        cause(link(&crossing, Backend::Model, resolver(), layout())),
        Error::Patches(patches::Error::ObjectUse),
    );
}

#[test]
fn pointer_declaration_holds_the_guest_address_of_its_owned_string() {
    let inputs = vec![bytes(&importer(1, vec![(6, 1)]), Role::Main)];
    let image = link(&inputs, Backend::Model, Objs::name(), layout()).unwrap();
    let pointer = got(&image, 0, 0);
    assert_eq!(pointer, BASE);
    let string = word(&image, pointer);
    assert_eq!(string, BASE + 8, "declaration 1 follows the 8-byte pointer");
    let mut name = [0; NAME.len()];
    image
        .memory()
        .read_exact(GuestVa(string), &mut name)
        .unwrap();
    assert_eq!(name, NAME);
    // The internal string is owned storage but not an exported object.
    assert!(image.object_target(GuestVa(string)).is_none());
    image.close().unwrap();
}

#[test]
fn object_storage_lives_exactly_as_long_as_the_image() {
    let inputs = vec![bytes(&importer(1, vec![(6, 1)]), Role::Main)];
    let run = |fail: Option<usize>, phases: &mut Vec<&'static str>| {
        let mut index = 0;
        plan(&inputs, Backend::Host).link_adapters_with(
            Limits::default(),
            tls::NoTls,
            Objs::guard(),
            layout(),
            |p| {
                phases.push(p);
                index += 1;
                if Some(index - 1) == fail {
                    Err(Error::Allocation)
                } else {
                    Ok(())
                }
            },
        )
    };
    // A successful image owns the region until close releases every OS owner.
    let mut phases = Vec::new();
    let (closed, counts) = nw_host::fault_injection::with_fault("unused", 1, || {
        let image = run(None, &mut phases).unwrap();
        assert!(image.object_storage().is_some());
        image.close()
    });
    closed.unwrap();
    assert_eq!((counts.live_backings, counts.live_views), (0, 0));
    let objects = phases.iter().position(|p| *p == "objects").unwrap();
    assert!(objects < phases.iter().position(|p| *p == "relocate").unwrap());
    // Every failure from the region's allocation onward returns no image and
    // releases the region together with all module storage.
    for (fail, phase) in phases.iter().enumerate().skip(objects) {
        let (result, counts) =
            nw_host::fault_injection::with_fault("unused", 1, || run(Some(fail), &mut Vec::new()));
        let error = result.unwrap_err();
        assert_eq!((error.cause, error.cleanup), (Error::Allocation, None));
        assert_eq!(
            (counts.live_backings, counts.live_views),
            (0, 0),
            "phase {phase}"
        );
    }
}

#[test]
fn object_region_is_charged_against_mapping_and_logical_limits() {
    let inputs = vec![bytes(&importer(1, vec![(6, 1)]), Role::Main)];
    let image = link(&inputs, Backend::Model, Objs::guard(), layout()).unwrap();
    let usage = image.usage();
    assert_eq!(usage.object_bytes, LAYOUT_PAGE as usize);
    image.close().unwrap();
    // The region's mapping is one more than the module pieces: an exact
    // module-only mapping limit refuses before any storage exists.
    let mapped = |mappings: usize| {
        nw_host::fault_injection::with_fault("unused", 1, || {
            plan(&inputs, Backend::Host)
                .link_diagnostic_with_services(
                    Limits {
                        mappings,
                        ..Limits::default()
                    },
                    tls::NoTls,
                    Objs::guard(),
                    layout(),
                )
                .map(Image::close)
        })
    };
    let (result, counts) = mapped(usage.mappings - 1);
    assert_eq!(result.map(|_| ()).unwrap_err().cause, Error::Limit);
    assert_eq!((counts.live_backings, counts.live_views), (0, 0));
    let (result, counts) = mapped(usage.mappings);
    result.unwrap().unwrap();
    assert_eq!((counts.live_backings, counts.live_views), (0, 0));
    // The region's logical bytes must fit the plan's logical limit.
    let loads = plan(&inputs, Backend::Model).cost().logical_bytes;
    let logical = |logical: usize, runtime: usize| {
        nw_host::fault_injection::with_fault("unused", 1, || {
            plan_with(
                &inputs,
                Backend::Host,
                crate::container::sparse::Limits {
                    logical,
                    ..Default::default()
                },
            )
            .with_runtime_headroom(runtime)
            .unwrap()
            .link_diagnostic_with_services(Limits::default(), tls::NoTls, Objs::guard(), layout())
            .map(Image::close)
        })
    };
    for runtime in [0, crate::container::sparse::MAX_RUNTIME_HEADROOM] {
        let (result, counts) = logical(loads + LAYOUT_PAGE as usize - 1, runtime);
        assert_eq!(result.map(|_| ()).unwrap_err().cause, Error::Limit);
        assert_eq!((counts.live_backings, counts.live_views), (0, 0));
        let (result, counts) = logical(loads + LAYOUT_PAGE as usize, runtime);
        result.unwrap().unwrap();
        assert_eq!((counts.live_backings, counts.live_views), (0, 0));
    }
}

#[test]
fn only_glob_dat_and_in_object_64_bit_addresses_are_admitted() {
    let ok = |addend: i64| {
        let input = vec![bytes_with_addends(
            &importer(1, vec![(1, 1)]),
            Role::Main,
            &[addend],
            0,
        )];
        let image = link(&input, Backend::Model, Objs::guard(), layout()).unwrap();
        let value = got(&image, 0, 0);
        image.close().unwrap();
        value
    };
    assert_eq!(ok(0), BASE);
    assert_eq!(ok(63), BASE + 63);
    for (kind, addend) in [(1, 64), (1, -1), (1, i64::MIN), (7, 0)] {
        let input = vec![bytes_with_addends(
            &importer(1, vec![(kind, 1)]),
            Role::Main,
            &[addend],
            0,
        )];
        assert_eq!(
            cause(link(&input, Backend::Model, Objs::guard(), layout())),
            Error::Patches(patches::Error::ObjectUse),
            "kind {kind} addend {addend}"
        );
    }
    // GLOB_DAT keeps its existing S semantics; the addend is not added.
    let input = vec![bytes_with_addends(
        &importer(1, vec![(6, 1)]),
        Role::Main,
        &[9],
        0,
    )];
    let image = link(&input, Backend::Model, Objs::guard(), layout()).unwrap();
    assert_eq!(got(&image, 0, 0), BASE);
    image.close().unwrap();
}

#[test]
fn only_strong_object_imports_of_an_exported_identity_bind() {
    // A function or untyped import of the same identity is never an object,
    // and a weak object reference stays refused by the weak policy.
    for (kind, binding, expected) in [
        (2, 1, Blocker::Preflight(Outcome::MissingProvider)),
        (0, 1, Blocker::Preflight(Outcome::MissingProvider)),
        (1, 2, Blocker::WeakPolicy),
    ] {
        let mut spec = importer(kind, vec![(6, 1)]);
        spec.symbols[0].binding = binding;
        let input = vec![bytes(&spec, Role::Main)];
        let p = plan(&input, Backend::Model);
        let report = LinkageReport::new(&p, Default::default()).unwrap();
        let mut bindings = binding::BindingPlan::strict_diagnostic(&report).unwrap();
        let resolver = Objs::guard();
        let region = layout()
            .objects(&resolver, resolver.object_count(), &p, None)
            .unwrap();
        let mut tokens = [None];
        bindings
            .bind_objects(&resolver, region.as_ref(), &mut tokens)
            .unwrap();
        assert_eq!(bindings.resolutions()[1], Resolution::Blocked(expected));
        assert_eq!(tokens, [None]);
        assert_eq!(summarize(&report, &Objs::guard(), &()).object_symbols, 0);
    }
    let input = vec![bytes(&importer(1, vec![(6, 1)]), Role::Main)];
    let p = plan(&input, Backend::Model);
    let report = LinkageReport::new(&p, Default::default()).unwrap();
    let summary = summarize(&report, &Objs::guard(), &());
    assert_eq!((summary.object_symbols, summary.unresolved_symbols), (1, 0));
    let summary = summarize(&report, &services::NoServices, &());
    assert_eq!((summary.object_symbols, summary.unresolved_symbols), (0, 1));
}

#[test]
fn importer_size_must_be_zero_or_exact() {
    for (size, ok) in [(0, true), (64, true), (8, false), (65, false)] {
        let mut spec = importer(1, vec![(6, 1)]);
        spec.symbols[0].size = size;
        let input = vec![bytes(&spec, Role::Main)];
        // The summary counts exactly what the link binds.
        let p = plan(&input, Backend::Model);
        let report = LinkageReport::new(&p, Default::default()).unwrap();
        let summary = summarize(&report, &Objs::guard(), &());
        assert_eq!(
            (summary.object_symbols, summary.unresolved_symbols),
            if ok { (1, 0) } else { (0, 1) },
            "size {size}"
        );
        let result = link(&input, Backend::Model, Objs::guard(), layout());
        if ok {
            result.unwrap().close().unwrap();
        } else {
            assert_eq!(
                cause(result),
                Error::Services(SError::Signature),
                "size {size}"
            );
        }
    }
}

#[test]
fn stale_or_foreign_tokens_refuse_before_storage() {
    let input = vec![bytes(&importer(1, vec![(6, 1)]), Role::Main)];
    let stale = Objs {
        issue: 2,
        ..Objs::guard()
    };
    assert_eq!(
        cause(link(&input, Backend::Model, stale, layout())),
        Error::Services(SError::Stale)
    );
    // A token naming an internal (unexported) declaration is refused too.
    let mut internal = Objs::name();
    internal.exported = 0;
    assert_eq!(
        cause(link(&input, Backend::Model, internal, layout())),
        Error::Services(SError::Identity)
    );
}

#[test]
fn one_declaration_accepts_only_one_token() {
    // A resolver that issues a different, individually valid token for the
    // same declaration on every lookup gives two owners for one storage slot.
    struct Fresh(Objs, std::cell::Cell<u32>);
    impl Resolver for Fresh {
        type Token = (u32, usize);
        type Guests<'r> = ();
        fn slots(&self) -> usize {
            0
        }
        fn workspace_bound(&self) -> usize {
            0
        }
        fn find(&self, _: Identity<'_>) -> Result<Option<Self::Token>, SError> {
            Ok(None)
        }
        fn index(&self, _: Self::Token) -> Result<usize, SError> {
            Err(SError::Identity)
        }
        fn check_guests(&self, _: &LinkageReport<'_>) -> Result<(), SError> {
            Ok(())
        }
        fn supplies(&self, g: &(), r: &LinkageReport<'_>, d: usize) -> bool {
            self.0.supplies(g, r, d)
        }
        fn object_count(&self) -> usize {
            self.0.object_count()
        }
        fn object(&self, i: usize) -> Option<ObjectDecl<'_>> {
            self.0.object(i)
        }
        fn find_object(&self, i: Identity<'_>) -> Result<Option<Self::Token>, SError> {
            let issued = self.1.get();
            self.1.set(issued + 1);
            Ok(self.0.find_object(i)?.map(|(_, slot)| (issued, slot)))
        }
        fn object_index(&self, (_, slot): Self::Token) -> Result<usize, SError> {
            Ok(slot)
        }
    }
    let inputs = vec![
        bytes(&importer(1, vec![(6, 1)]), Role::Main),
        bytes(&importer(1, vec![(6, 1)]), Role::Shared),
    ];
    let fresh = Fresh(Objs::guard(), std::cell::Cell::new(0));
    let result = plan(&inputs, Backend::Model).link_diagnostic_with_services(
        Limits::default(),
        tls::NoTls,
        fresh,
        layout(),
    );
    assert_eq!(
        result.map(|_| ()).unwrap_err().cause,
        Error::Services(SError::Identity)
    );
    // One importer alone receives one token and binds.
    let single = Fresh(Objs::guard(), std::cell::Cell::new(0));
    plan(&inputs[..1], Backend::Model)
        .link_diagnostic_with_services(Limits::default(), tls::NoTls, single, layout())
        .unwrap()
        .close()
        .unwrap();
}

#[test]
fn region_layout_and_placement_refusals() {
    let input = vec![bytes(&importer(1, vec![(6, 1)]), Role::Main)];
    // A bound object without a selected region refuses; an unused resolver
    // region allocates nothing.
    assert_eq!(
        cause(link(
            &input,
            Backend::Model,
            Objs::guard(),
            Layout::new(GuestVa(16), &[]).unwrap()
        )),
        Error::Services(SError::Layout)
    );
    let mut none = importer(2, vec![]);
    none.symbols.clear();
    let unused = vec![bytes(&none, Role::Main)];
    let cost = plan(&unused, Backend::Model).cost();
    let image = link(&unused, Backend::Model, Objs::guard(), layout()).unwrap();
    assert!(image.object_storage().is_none());
    assert_eq!(image.usage().object_bytes, 0);
    assert_eq!(image.memory().stats().unwrap().backings, cost.mappings);
    image.close().unwrap();
    for base in [0, LAYOUT_PAGE / 2, BASE + 4096] {
        assert_eq!(
            Layout::new(GuestVa(16), &[])
                .unwrap()
                .with_objects(GuestVa(base))
                .err(),
            Some(SError::Layout),
            "{base:#x}"
        );
    }
    let at = |base: u64, reserved: &[nw_memory::ByteRange], services: u64| {
        Layout::new(GuestVa(services), reserved)
            .unwrap()
            .with_objects(GuestVa(base))
            .unwrap()
    };
    let reserved = [nw_memory::ByteRange::new(GuestVa(BASE + 8), 8).unwrap()];
    for (name, layout) in [
        ("module pages", at(0x8000, &[], 16)),
        ("reserved", at(BASE, &reserved, 16)),
        ("past 47 bits", at(1 << 47, &[], 16)),
    ] {
        assert_eq!(
            cause(link(&input, Backend::Model, Objs::guard(), layout)),
            Error::Services(SError::Layout),
            "{name}"
        );
    }
}

#[test]
fn region_overlapping_service_entries_refuses() {
    struct WithService(Objs);
    impl Resolver for WithService {
        type Token = (u32, usize);
        type Guests<'r> = ();
        fn slots(&self) -> usize {
            1
        }
        fn workspace_bound(&self) -> usize {
            0
        }
        fn find(&self, _: Identity<'_>) -> Result<Option<Self::Token>, SError> {
            Ok(None)
        }
        fn index(&self, _: Self::Token) -> Result<usize, SError> {
            Err(SError::Identity)
        }
        fn check_guests(&self, _: &LinkageReport<'_>) -> Result<(), SError> {
            Ok(())
        }
        fn supplies(&self, g: &(), r: &LinkageReport<'_>, d: usize) -> bool {
            self.0.supplies(g, r, d)
        }
        fn object_count(&self) -> usize {
            self.0.object_count()
        }
        fn object(&self, i: usize) -> Option<ObjectDecl<'_>> {
            self.0.object(i)
        }
        fn find_object(&self, i: Identity<'_>) -> Result<Option<Self::Token>, SError> {
            self.0.find_object(i)
        }
        fn object_index(&self, t: Self::Token) -> Result<usize, SError> {
            self.0.object_index(t)
        }
    }
    let input = vec![bytes(&importer(1, vec![(6, 1)]), Role::Main)];
    for (services, ok) in [(BASE + 16, false), (BASE + LAYOUT_PAGE, true)] {
        let layout = Layout::new(GuestVa(services), &[])
            .unwrap()
            .with_objects(GuestVa(BASE))
            .unwrap();
        let result = plan(&input, Backend::Model).link_diagnostic_with_services(
            Limits::default(),
            tls::NoTls,
            WithService(Objs::guard()),
            layout,
        );
        match result {
            Ok(image) if ok => image.close().unwrap(),
            Err(e) if !ok => assert_eq!(e.cause, Error::Services(SError::Layout)),
            other => panic!("services at {services:#x}: {:?}", other.map(|_| ())),
        }
    }
}

#[test]
fn invalid_declarations_refuse_before_storage() {
    let input = vec![bytes(&importer(1, vec![(6, 1)]), Role::Main)];
    let bytes8: &'static [u8] = &[1; 8];
    let decl = |size, align, init| ObjectDecl { size, align, init };
    let pointer = |target, offset| ObjectInit::Pointer { target, offset };
    let cases: Vec<(&str, Vec<ObjectDecl<'static>>, SError)> = vec![
        (
            "empty",
            vec![decl(0, 8, ObjectInit::Bytes(&[]))],
            SError::Layout,
        ),
        (
            "align 3",
            vec![decl(8, 3, ObjectInit::Bytes(bytes8))],
            SError::Layout,
        ),
        (
            "align 8192",
            vec![decl(8, 8192, ObjectInit::Bytes(bytes8))],
            SError::Layout,
        ),
        (
            "short bytes",
            vec![decl(9, 1, ObjectInit::Bytes(bytes8))],
            SError::Layout,
        ),
        (
            "self pointer",
            vec![decl(8, 8, pointer(0, 0))],
            SError::Layout,
        ),
        (
            "unaligned pointer",
            vec![
                decl(8, 4, pointer(1, 0)),
                decl(8, 1, ObjectInit::Bytes(bytes8)),
            ],
            SError::Layout,
        ),
        (
            "pointer past target",
            vec![
                decl(8, 8, pointer(1, 8)),
                decl(8, 1, ObjectInit::Bytes(bytes8)),
            ],
            SError::Layout,
        ),
        (
            "pointer to nothing",
            vec![decl(8, 8, pointer(1, 0))],
            SError::Layout,
        ),
        (
            "wide pointer",
            vec![
                decl(16, 8, pointer(1, 0)),
                decl(8, 1, ObjectInit::Bytes(bytes8)),
            ],
            SError::Layout,
        ),
        (
            "too many",
            vec![decl(8, 1, ObjectInit::Bytes(bytes8)); MAX_OBJECTS + 1],
            SError::Limit,
        ),
    ];
    for (name, decls, expected) in cases {
        let resolver = Objs {
            decls,
            ..Objs::guard()
        };
        // Refused while laying out, before the storage phase is ever reached.
        let mut phases = Vec::new();
        let result = plan(&input, Backend::Model).link_adapters_with(
            Limits::default(),
            tls::NoTls,
            resolver,
            layout(),
            |p| {
                phases.push(p);
                Ok(())
            },
        );
        assert_eq!(cause(result), Error::Services(expected), "{name}");
        assert!(!phases.contains(&"objects"), "{name}: {phases:?}");
    }
    // The byte cap includes alignment padding and is checked before storage.
    static BIG: [u8; 4096] = [3; 4096];
    let page = |n: usize| Objs {
        decls: vec![decl(4096, 4096, ObjectInit::Bytes(&BIG)); n],
        ..Objs::guard()
    };
    let at_cap = (MAX_OBJECT_BYTES / 4096) as usize;
    let image = link(&input, Backend::Model, page(at_cap), layout()).unwrap();
    assert_eq!(image.usage().object_bytes, MAX_OBJECT_BYTES as usize);
    image.close().unwrap();
    assert_eq!(
        cause(link(&input, Backend::Model, page(at_cap + 1), layout())),
        Error::Services(SError::Limit)
    );
}

#[test]
fn region_overlapping_the_deferred_stop_region_refuses() {
    // A bound object (GLOB_DAT) and a missing function (JUMP_SLOT) that
    // takes one never-mapped deferred entry.
    let mut spec = importer(1, vec![(6, 1), (7, 2)]);
    let mut function = Sym::import();
    function.name = b"BCDEFGHIJKL#B#C".to_vec();
    spec.symbols.push(function);
    let input = vec![bytes(&spec, Role::Main)];
    let stops = BASE + 4 * LAYOUT_PAGE;
    for (objects, ok) in [(stops, false), (stops + LAYOUT_PAGE, true)] {
        let layout = Layout::with_deferred_stops(GuestVa(16), &[], GuestVa(stops))
            .unwrap()
            .with_objects(GuestVa(objects))
            .unwrap();
        match link(&input, Backend::Model, Objs::guard(), layout) {
            Ok(image) if ok => {
                assert!(image.deferred_range().is_some());
                assert!(image.object_storage().is_some());
                image.close().unwrap();
            }
            Err(e) if !ok => assert_eq!(e.cause, Error::Services(SError::Layout)),
            other => panic!("objects at {objects:#x}: {:?}", other.map(|_| ())),
        }
    }
}
