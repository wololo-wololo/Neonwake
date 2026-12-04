use super::*;
use crate::services::errno::Bridge;
use nw_loader::container::{
    binding::Resolution,
    sparse::{
        Role,
        linked::{self, services::Layout, tls::NoTls},
    },
    test_fixtures::*,
};
use nw_memory::{ByteRange, GuestVa};
const NIDS: [&[u8]; 7] = [
    b"ABCDEFGHIJK",
    b"BCDEFGHIJKL",
    b"CDEFGHIJKLM",
    b"DEFGHIJKLMN",
    b"EFGHIJKLMNO",
    b"FGHIJKLMNOP",
    b"GHIJKLMNOPQ",
];
fn declarations() -> (Vec<Provider>, Vec<(ProviderKey<'static>, Service)>) {
    let pairs: Vec<_> = Service::ALL[..7]
        .iter()
        .zip(NIDS)
        .map(|(&s, nid)| {
            (
                ProviderKey {
                    module: b"module",
                    library: b"library",
                    nid,
                    module_version: 0x102,
                    library_version: 7,
                },
                s,
            )
        })
        .collect();
    (pairs.iter().map(|(k, s)| s.provider(*k)).collect(), pairs)
}
fn catalog() -> Catalog {
    let (providers, pairs) = declarations();
    Catalog::new(
        Registry::new(&providers).unwrap(),
        &pairs,
        &[Coverage {
            module: b"module",
            version: 0x102,
        }],
        &[],
        &[],
        1 << 20,
    )
    .unwrap()
}
fn layout() -> Layout {
    Layout::new(GuestVa(0x60000000), &[]).unwrap()
}
fn inputs() -> Vec<Vec<u8>> {
    let mut import = Spec::importer();
    import.attrs.clear();
    import.relocs.push((1, 1));
    vec![bytes(&import, Role::Main)]
}
#[test]
fn one_image_retains_guest_tls_and_service_owners_together() {
    let mut import = Spec::importer();
    import.attrs.clear();
    import.names.extend([
        (MOD_IN, 4, 0x102, b"tlsmodule".to_vec()),
        (LIB_IN, 3, 7, b"tlslibrary".to_vec()),
    ]);
    import.symbols.push(Sym {
        name: b"LMNOPQRSTUV#D#E".to_vec(),
        kind: 6,
        ..Sym::import()
    });
    import.relocs.push((16, 2));
    let mut provider = Spec::provider();
    provider.names[0].3 = b"tlsmodule".to_vec();
    provider.names[1].3 = b"tlslibrary".to_vec();
    provider.tls = true;
    provider.symbols[0].name = b"LMNOPQRSTUV#B#C".to_vec();
    provider.symbols[0].kind = 6;
    provider.symbols[0].value = 0;
    let inputs = pair(&import, &provider);
    let tls = crate::linking::StaticTls::new(
        crate::tls::TlsLayout::FREEBSD_AMD64,
        crate::tls::TlsCaps::MAX,
        crate::linking::TlsProfile::CommonSubset,
    );
    let image = checked(&inputs)
        .link_diagnostic_with_services(Default::default(), tls, catalog(), layout())
        .unwrap();
    let relocations = image.plan().modules()[0].metadata().relocations();
    let mut word = [0; 8];
    image
        .memory()
        .read_exact(GuestVa(relocations[0].target), &mut word)
        .unwrap();
    let service = image
        .service_target(GuestVa(u64::from_le_bytes(word)))
        .unwrap();
    assert_eq!(
        service.catalog().handler(service.token()),
        Ok(Service::FileOpen)
    );
    image
        .memory()
        .read_exact(GuestVa(relocations[1].target), &mut word)
        .unwrap();
    assert_eq!(u64::from_le_bytes(word), 1);
    assert_eq!(image.tls_resolver().module_id(1).unwrap().index(), 1);
    assert_eq!(image.tls_templates()[0].bytes(), &[0; 8]);
    image.close().unwrap();
}
#[test]
fn exact_service_tokens_are_stable_retained_non_native_and_generation_checked() {
    let input = inputs();
    let image = checked(&input)
        .link_diagnostic_with_services(Default::default(), NoTls, catalog(), layout())
        .unwrap();
    let Resolution::Service { entry, .. } = image.bindings()[1] else {
        panic!("expected service binding")
    };
    for r in image.plan().modules()[0].metadata().relocations() {
        let mut bytes = [0; 8];
        image
            .memory()
            .read_exact(GuestVa(r.target), &mut bytes)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes), entry.0);
    }
    assert!(image.memory().read_exact(entry, &mut [0]).is_err());
    let target = image.service_target(entry).unwrap();
    let token = target.token();
    assert_eq!(target.catalog().handler(token), Ok(Service::FileOpen));
    assert_eq!(target.catalog().provider(token).unwrap().key.nid, NIDS[0]);
    assert!(image.service_target(GuestVa(entry.0 + 1)).is_none());
    assert!(
        image.service_target(GuestVa(entry.0 + 16)).is_none(),
        "unused slots are not bound"
    );
    let second = checked(&input)
        .link_diagnostic_with_services(Default::default(), NoTls, catalog(), layout())
        .unwrap();
    let other = second.service_target(entry).unwrap();
    assert_eq!(other.catalog().handler(token), Err(Error::Stale));
    image.close().unwrap();
    assert_eq!(other.catalog().handler(token), Err(Error::Stale));
    second.close().unwrap();
}
#[test]
fn provider_status_signature_handlers_family_and_manifest_are_separate_gates() {
    let (mut providers, pairs) = declarations();
    for status in [Status::DiagnosticTrap, Status::Unsupported] {
        providers[0].status = status;
        assert!(matches!(
            Catalog::new(
                Registry::new(&providers).unwrap(),
                &pairs,
                &[],
                &[],
                &[],
                1 << 20
            ),
            Err(Error::Unsupported)
        ));
    }
    providers[0].status = Status::Implemented;
    assert!(matches!(
        Catalog::new(
            Registry::new(&providers).unwrap(),
            &pairs[1..],
            &[],
            &[],
            &[],
            1 << 20
        ),
        Err(Error::Unhandled)
    ));
    assert!(matches!(
        Catalog::new(
            Registry::new(&providers[..6]).unwrap(),
            &pairs[..6],
            &[],
            &[],
            &[],
            1 << 20
        ),
        Err(Error::Ownership)
    ));
    providers[0].signature = Service::FileClose.signature();
    assert!(matches!(
        Catalog::new(
            Registry::new(&providers).unwrap(),
            &pairs,
            &[],
            &[],
            &[],
            1 << 20
        ),
        Err(Error::Signature)
    ));
    let (providers, pairs) = declarations();
    let no_manifest = Catalog::new(
        Registry::new(&providers).unwrap(),
        &pairs,
        &[],
        &[],
        &[],
        1 << 20,
    )
    .unwrap();
    assert_eq!(
        checked(&inputs())
            .link_diagnostic_with_services(Default::default(), NoTls, no_manifest, layout())
            .unwrap_err()
            .cause,
        linked::Error::MissingDependency
    );
}
#[test]
fn version_kind_guest_conflicts_and_layout_collisions_never_fall_back() {
    for case in 0..3 {
        let mut import = Spec::importer();
        import.attrs.clear();
        match case {
            0 => import.names[1].2 += 1,
            1 => import.symbols[0].kind = 1,
            // #129: a weak reference binds to the implemented exact identity,
            // never to another version or kind.
            _ => {
                import.symbols[0].binding = 2;
                import.symbols[0].kind = 1;
            }
        }
        let input = vec![bytes(&import, Role::Main)];
        assert!(
            checked(&input)
                .link_diagnostic_with_services(Default::default(), NoTls, catalog(), layout())
                .is_err()
        );
    }
    let mut weak = Spec::importer();
    weak.attrs.clear();
    weak.symbols[0].binding = 2;
    let input = vec![bytes(&weak, Role::Main)];
    let image = checked(&input)
        .link_diagnostic_with_services(Default::default(), NoTls, catalog(), layout())
        .unwrap();
    assert!(matches!(image.bindings()[1], Resolution::Service { .. }));
    image.close().unwrap();
    let mut import = Spec::importer();
    import.attrs.clear();
    let input = pair(&import, &Spec::provider());
    assert_eq!(
        checked(&input)
            .link_diagnostic_with_services(Default::default(), NoTls, catalog(), layout())
            .unwrap_err()
            .cause,
        linked::Error::Services(Error::Conflict)
    );
    for collision in [
        Layout::new(GuestVa(0x8000), &[]).unwrap(),
        Layout::new(
            GuestVa(0x60000000),
            &[ByteRange::new(GuestVa(0x60000010), 4096).unwrap()],
        )
        .unwrap(),
    ] {
        assert_eq!(
            checked(&inputs())
                .link_diagnostic_with_services(Default::default(), NoTls, catalog(), collision)
                .unwrap_err()
                .cause,
            linked::Error::Services(Error::Layout)
        );
    }
}

#[test]
fn singleton_posix_clock_catalog_retains_exact_token_and_requires_explicit_coverage() {
    singleton_service_contract(Service::PosixClockGettime);
}

#[test]
fn static_tls_service_is_a_complete_explicit_family() {
    singleton_service_contract(Service::StaticTlsGetAddr);
}

fn singleton_service_contract(service: Service) {
    let key = ProviderKey {
        module: b"module",
        library: b"library",
        nid: NIDS[0],
        module_version: 0x102,
        library_version: 7,
    };
    let coverage = [Coverage {
        module: key.module,
        version: key.module_version,
    }];
    let catalog = |key, coverage: &[Coverage]| {
        Catalog::new(
            Registry::new(&[service.provider(key)]).unwrap(),
            &[(key, service)],
            coverage,
            &[],
            &[],
            1 << 20,
        )
        .unwrap()
    };

    let mut wrong_signature = service.provider(key);
    wrong_signature.signature = Service::FileClose.signature();
    assert!(matches!(
        Catalog::new(
            Registry::new(&[wrong_signature]).unwrap(),
            &[(key, service)],
            &coverage,
            &[],
            &[],
            1 << 20
        ),
        Err(Error::Signature)
    ));

    let input = inputs();
    assert_eq!(
        checked(&input)
            .link_diagnostic_with_services(Default::default(), NoTls, catalog(key, &[]), layout())
            .unwrap_err()
            .cause,
        linked::Error::MissingDependency,
    );
    let wrong_version = ProviderKey {
        library_version: 8,
        ..key
    };
    assert_eq!(
        checked(&input)
            .link_diagnostic_with_services(
                Default::default(),
                NoTls,
                catalog(wrong_version, &coverage),
                layout(),
            )
            .unwrap_err()
            .cause,
        linked::Error::Services(Error::VersionMismatch),
    );

    let image = checked(&input)
        .link_diagnostic_with_services(Default::default(), NoTls, catalog(key, &coverage), layout())
        .unwrap();
    let Resolution::Service { entry, .. } = image.bindings()[1] else {
        panic!("expected the clock service binding");
    };
    let target = image.service_target(entry).unwrap();
    let token = target.token();
    assert_eq!(target.catalog().handler(token), Ok(service));
    let provider = target.catalog().provider(token).unwrap();
    assert_eq!(provider.key, key);
    assert_eq!(provider.signature, service.signature());
    assert_eq!(catalog(key, &coverage).handler(token), Err(Error::Stale));
    assert!(image.memory().read_exact(entry, &mut [0]).is_err());
    for reloc in image.plan().modules()[0].metadata().relocations() {
        let mut bytes = [0; 8];
        image
            .memory()
            .read_exact(GuestVa(reloc.target), &mut bytes)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes), entry.0);
    }
    image.close().unwrap();
}

#[test]
fn argument_getters_are_one_family_led_by_the_count_getter() {
    assert_eq!(family(Service::ProcessArgv), Service::ProcessArgc);
    let count = ProviderKey {
        module: b"module",
        library: b"library",
        nid: b"argument001",
        module_version: 0x102,
        library_version: 7,
    };
    let vector = ProviderKey {
        nid: b"argument002",
        ..count
    };
    let build = |spec: &[(ProviderKey<'static>, Service)]| {
        let providers: Vec<_> = spec.iter().map(|&(k, s)| s.provider(k)).collect();
        Catalog::new(
            Registry::new(&providers).unwrap(),
            spec,
            &[],
            &[],
            &[],
            1 << 20,
        )
    };
    let pair = [
        (count, Service::ProcessArgc),
        (vector, Service::ProcessArgv),
    ];
    assert!(build(&pair).is_ok());
    // Either getter alone, or the two in different scopes, would let the
    // count and the vector come from different providers.
    assert!(matches!(build(&pair[..1]), Err(Error::Ownership)));
    assert!(matches!(build(&pair[1..]), Err(Error::Ownership)));
    let split = ProviderKey {
        library_version: 8,
        ..vector
    };
    assert!(matches!(
        build(&[pair[0], (split, Service::ProcessArgv)]),
        Err(Error::Ownership)
    ));
}

#[test]
fn process_exit_catalog_requires_both_exact_signatures_in_one_scope() {
    let register = ProviderKey {
        module: b"module",
        library: b"library",
        nid: b"exitcall001",
        module_version: 0x102,
        library_version: 7,
    };
    let finalize = ProviderKey {
        nid: b"exitcall002",
        ..register
    };
    let service = Service::CxaExitRegister;
    let finalize_service = Service::CxaExitFinalize;
    let coverage = [Coverage {
        module: register.module,
        version: register.module_version,
    }];
    let pair = [(register, service), (finalize, finalize_service)];
    let build = |spec: &[(ProviderKey<'static>, Service)]| {
        let providers: Vec<_> = spec
            .iter()
            .map(|&(key, service)| service.provider(key))
            .collect();
        Catalog::new(
            Registry::new(&providers).unwrap(),
            spec,
            &coverage,
            &[],
            &[],
            1 << 20,
        )
    };
    assert!(build(&pair).is_ok());
    assert!(matches!(build(&pair[..1]), Err(Error::Ownership)));

    let mismatched = ProviderKey {
        library_version: finalize.library_version + 1,
        ..finalize
    };
    let mixed = [(register, service), (mismatched, finalize_service)];
    assert!(matches!(build(&mixed), Err(Error::Ownership)));

    let wrong = [
        finalize_service.provider(register),
        finalize_service.provider(finalize),
    ];
    assert!(matches!(
        Catalog::new(
            Registry::new(&wrong).unwrap(),
            &pair,
            &coverage,
            &[],
            &[],
            1 << 20
        ),
        Err(Error::Signature)
    ));
}

#[test]
fn family_mask_capacity_covers_every_service_and_refuses_overflow() {
    // The build-time assertion, observable: dense ALL + NETWORK + SUPPORT
    // within Mask::BITS.
    let save_start = Service::ALL.len() + Service::NETWORK.len();
    let support = save_start + Service::SAVE_DATA.len();
    assert!(fits_from(&Service::SAVE_DATA, save_start, Mask::BITS));
    assert!(fits_from(&Service::SUPPORT, support, Mask::BITS));
    for (i, s) in Service::each().enumerate() {
        assert_eq!(
            s as usize, i,
            "Service::ALL + NETWORK + SAVE_DATA + SUPPORT is dense in order"
        );
    }
    assert_eq!(Service::each().count(), TOTAL_SERVICES);
    // One service more than a mask holds is refused, as is a gap or reorder.
    let len = TOTAL_SERVICES as u32;
    assert!(fits_from(&Service::SAVE_DATA, save_start, len));
    assert!(fits_from(&Service::SUPPORT, support, len));
    assert!(!fits_from(&Service::SUPPORT, support, len - 1));
    assert!(!fits_from(&Service::SUPPORT, support + 1, Mask::BITS));
    assert!(!fits(&Service::ALL[1..], Mask::BITS));
    let mut swapped = Service::ALL;
    swapped.swap(0, 1);
    assert!(!fits(&swapped, Mask::BITS));
    // A variant missing from the three lists has an index of at least
    // TOTAL_SERVICES, below the width or past it: it is refused, never wrapped
    // onto another service's bit nor used as an index past COMPLETE.
    let len = TOTAL_SERVICES;
    assert_eq!(bit_at(127), Some(Mask([1 << 127, 0])));
    assert_eq!(bit_at(128), Some(Mask([0, 1])));
    assert_ne!(bit_at(0), bit_at(128));
    assert_eq!(bit_at(len - 1), Some(Mask([0, 1 << (len - 129)])));
    assert_eq!(bit_at(len), None);
    assert_eq!(bit_at(Mask::BITS as usize), None);
    assert_eq!(bit_at(usize::MAX), None);
}

/// Every family leader, in declaration order.
fn leaders() -> impl Iterator<Item = Service> {
    Service::each().filter(|s| family(*s) == *s)
}

#[test]
fn gpu_services_form_display_submission_and_command_families() {
    use Service::*;
    let members = |leader| {
        Service::ALL
            .into_iter()
            .filter(|s| family(*s) == leader)
            .collect::<Vec<_>>()
    };
    // Each group is exactly the services its provider group performs; the
    // unqualified calls (ring setup, flip rate, attribute changes) have no
    // service to be admitted as. The flip event registration is the display
    // library's, so it joins the display family.
    assert_eq!(
        members(DisplayOpen),
        [
            DisplayOpen,
            DisplayClose,
            DisplayOutputStatus,
            DisplaySetBufferAttribute,
            DisplayRegisterBuffers,
            DisplayUnregisterBuffers,
            DisplaySubmitFlip,
            DisplayFlipStatus,
            DisplayAddFlipEvent,
        ]
    );
    assert_eq!(
        members(GpuSubmitDraw),
        [GpuSubmitDraw, GpuSubmitCompute, GpuDebugRegister]
    );
    // The kernel sleep stands alone; the event queue calls are one family.
    assert_eq!(members(SleepMicros), [SleepMicros]);
    assert_eq!(
        members(EventQueueCreate),
        [EventQueueCreate, EventQueueDelete, EventQueueWait]
    );
    // The command-buffer builders, draw and compute, form one family.
    assert_eq!(
        members(GpuCommandFlip),
        [
            GpuCommandFlip,
            GpuCommandWaitSafe,
            GpuCommandEvent,
            GpuCommandNop,
            GpuCommandStall,
            GpuCommandSetNop,
            GpuCommandComputeEvent,
            GpuCommandComputeAcquire
        ]
    );
}

#[test]
fn family_masks_partition_every_service_exactly_as_the_runtime_fold() {
    // The pre-#132 runtime fold, in the mask's width, is the oracle of the
    // const table: each leader's entry is exactly its family, every other
    // entry is empty, and the families partition `Service::each()`.
    let expected = |f: Service| -> Mask {
        let mut words = [0u128; 2];
        for (index, service) in Service::each().enumerate() {
            if family(service) == f {
                // Independent split, not the bit helper or its division.
                if index < 128 {
                    words[0] |= 1u128 << index;
                } else {
                    words[1] |= 1u128 << (index - 128);
                }
            }
        }
        Mask(words)
    };
    let mut union = Mask::EMPTY;
    for f in Service::each() {
        assert_eq!(complete(f), expected(f), "family {f:?}");
        let leader = family(f) == f;
        assert_eq!(
            complete(f) != Mask::EMPTY,
            leader,
            "only {f:?}'s leader has a set"
        );
        if leader {
            assert_ne!(
                complete(f).intersection(bit(f).unwrap()),
                Mask::EMPTY,
                "{f:?} leads itself"
            );
        }
        assert_eq!(
            union.intersection(complete(f)),
            Mask::EMPTY,
            "families are disjoint"
        );
        union = union.union(complete(f));
    }
    assert_eq!(union.count_ones() as usize, TOTAL_SERVICES);
    for s in Service::each() {
        let bit = bit(s).unwrap();
        assert_eq!(bit.count_ones(), 1);
        assert_ne!(complete(family(s)).intersection(bit), Mask::EMPTY);
    }
}

/// The module cleanup hooks are registered next to the thread hook by one
/// provider scope, so a scope supplies all three or none of them.
#[test]
fn teardown_hooks_form_one_family() {
    let hooks = [
        Service::ThreadExitHookSet,
        Service::ModuleCleanupQueryHookSet,
        Service::ModuleCleanupNoticeHookSet,
    ];
    let bits = hooks
        .iter()
        .fold(Mask::EMPTY, |all, s| all.union(bit(*s).unwrap()));
    assert_eq!(complete(Service::ThreadExitHookSet), bits);
}

#[test]
fn every_family_is_admitted_only_complete_in_one_scope() {
    const MEMBER_NIDS: [&[u8]; 13] = [
        b"family00001",
        b"family00002",
        b"family00003",
        b"family00004",
        b"family00005",
        b"family00006",
        b"family00007",
        b"family00008",
        b"family00009",
        b"family00010",
        b"family00011",
        b"family00012",
        b"family00013",
    ];
    let build = |members: &[Service], split: bool| {
        let pairs: Vec<_> = members
            .iter()
            .zip(MEMBER_NIDS)
            .enumerate()
            .map(|(i, (&s, nid))| {
                let key = ProviderKey {
                    module: b"module",
                    library: b"library",
                    nid,
                    module_version: 0x102,
                    library_version: if split && i == 0 { 8 } else { 7 },
                };
                (key, s)
            })
            .collect();
        let providers: Vec<_> = pairs.iter().map(|(k, s)| s.provider(*k)).collect();
        Catalog::new(
            Registry::new(&providers).unwrap(),
            &pairs,
            &[],
            &[],
            &[],
            1 << 20,
        )
    };
    // Each family alone and complete admits; dropping any one member, or
    // splitting it across library versions, refuses with Ownership.
    for f in leaders() {
        let members: Vec<Service> = Service::each().filter(|s| family(*s) == f).collect();
        assert!(members.len() <= MEMBER_NIDS.len());
        assert!(build(&members, false).is_ok(), "family {f:?} complete");
        for skip in 0..members.len() {
            let mut partial = members.clone();
            partial.remove(skip);
            if !partial.is_empty() {
                assert!(
                    matches!(build(&partial, false), Err(Error::Ownership)),
                    "family {f:?} without member {skip}"
                );
            }
        }
        if members.len() > 1 {
            assert!(matches!(build(&members, true), Err(Error::Ownership)));
        }
    }
    // A complete family beside an incomplete one in the same scope refuses.
    assert!(matches!(
        build(&Service::ALL[..10], false),
        Err(Error::Ownership)
    ));
    // The POSIX and kernel file bridges are separate families: a library
    // that supplies only one convention is complete.
    for bridge in [Bridge::Posix, Bridge::Status] {
        let members: Vec<_> = Service::ALL
            .into_iter()
            .filter(|s| s.file_bridge().is_some_and(|(_, b)| b == bridge))
            .collect();
        assert_eq!(members.len(), 5);
        assert!(build(&members, false).is_ok(), "{bridge:?} alone");
    }
    // Queued reads are two families, the kernel calls and the command
    // library, each complete in its own library.
    let queued = |leader| {
        Service::ALL
            .into_iter()
            .filter(move |s| s.queued() && family(*s) == leader)
            .collect::<Vec<_>>()
    };
    let (kernel, library) = (
        queued(Service::QueuedResolve),
        queued(Service::CommandsCreate),
    );
    assert_eq!((kernel.len(), library.len()), (6, 8));
    let all = Service::ALL.into_iter().filter(|s| s.queued()).count();
    assert_eq!(kernel.len() + library.len(), all);
    for members in [kernel, library] {
        assert!(build(&members, false).is_ok(), "{members:?} alone");
    }
}

#[test]
fn each_module_lifecycle_service_is_a_family_of_its_own() {
    // docs/MODULE_LIFECYCLE.md: a title may import any one lifecycle service
    // without the others, so each family is exactly that one service.
    for s in [
        Service::SystemModuleLoad,
        Service::SystemModuleUnload,
        Service::ImageLoadStart,
        Service::ImageStopUnload,
    ] {
        assert_eq!(complete(s), bit(s).unwrap(), "{s:?}");
    }
}

#[test]
fn thread_identity_query_is_a_complete_explicit_family() {
    singleton_service_contract(Service::ThreadSelf);
}
