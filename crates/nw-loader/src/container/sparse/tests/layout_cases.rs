use super::*;

#[test]
fn profile_role_entry_and_padding_are_separate_from_inspection() {
    let b = input(&basic(), Role::Main, 0x8000);
    for (offset, value) in [(7, 0), (8, 0), (9, 1), (16, 2), (48, 1)] {
        let mut bad = b.clone();
        let base = elf(&bad);
        bad[base + offset] = value;
        assert!(Container::parse(&bad).unwrap().program_payloads().is_ok());
        assert_eq!(layout(&bad, Role::Main, 0).unwrap_err(), Error::Profile);
    }
    assert_eq!(layout(&b, Role::Shared, 0).unwrap_err(), Error::Profile);
    for entry in [0, 0x8200, 0x18000, u64::MAX] {
        assert!(layout(&input(&basic(), Role::Main, entry), Role::Main, 0).is_err());
    }
    let shared = input(&basic(), Role::Shared, 0);
    assert_eq!(
        layout(&shared, Role::Shared, 0x100000).unwrap().entry(),
        None
    );
    assert_eq!(
        layout(&b, Role::Main, 0x100000).unwrap().entry(),
        Some(0x108000)
    );
    assert_eq!(layout(&b, Role::Main, 1).unwrap_err(), Error::Placement);
    assert!(layout(&b, Role::Main, u64::MAX - 0x3fff).is_err());
    assert!(layout(&b, Role::Main, 1 << 47).is_err());
    assert_eq!(
        SparseProcessPlan::new(
            &[ModuleInput {
                bytes: &shared,
                placement: placement(Role::Shared, 0)
            }],
            Backend::Model,
            Limits::default()
        )
        .unwrap_err(),
        Error::Placement
    );
}

#[test]
fn load_alignment_flags_overflow_order_and_empty_ownership() {
    for flags in [2, 3, 7, 8, u32::MAX] {
        let mut p = basic();
        p[2].flags = flags;
        assert_eq!(
            layout(&input(&p, Role::Main, 0x8000), Role::Main, 0).unwrap_err(),
            Error::Layout
        );
    }
    for change in 0..9 {
        let mut p = basic();
        let mut bias = 0;
        match change {
            0 => p[2].align = 3,
            1 => p[2].align = 0x20000,
            2 => p[2].va += 4096, // 4K congruence alone is insufficient.
            3 => p[2].mem = 12,
            4 => p[2].va = 0x8000,
            5 => p[2].va = u64::MAX - 0x3fff,
            6 => {
                // Congruent, but not a power of two.
                p[2].align = 0xc000;
                p[2].va = 0x14000;
            }
            7 => {
                // Congruent, but the page-aligned bias breaks the alignment.
                p[2].align = 0x8000;
                bias = 0x4000;
            }
            _ => p[0].va = 0,
        }
        assert_eq!(
            layout(&input(&p, Role::Main, 0x8000), Role::Main, bias).unwrap_err(),
            Error::Layout,
            "{change}"
        );
    }
    for address in [0, 0x8000, 0xc000, 0x18000] {
        let mut p = basic();
        p.insert(1, load(0, address, 0, 0, 0));
        assert_eq!(
            layout(&input(&p, Role::Main, 0x8000), Role::Main, 0)
                .unwrap()
                .segments()
                .len(),
            2
        );
    }
    for align in [0, 1, 0x4000] {
        let mut p = basic();
        p[0].align = align;
        assert!(layout(&input(&p, Role::Main, 0x8000), Role::Main, 0).is_ok());
    }
    let mut p = basic();
    p.swap(0, 2);
    assert_eq!(
        layout(&input(&p, Role::Main, 0x8000), Role::Main, 0).unwrap_err(),
        Error::Layout
    );
}

#[test]
fn shared_pages_keep_exact_byte_ownership_and_cross_module_pages_reject() {
    let mut p = basic();
    p[2] = load(0x4400, 0x8400, 13, 16, 0);
    let b = input(&p, Role::Main, 0x8000);
    for backend in [Backend::Model, Backend::Host] {
        let checked = plan(&b, backend, Limits::default()).unwrap();
        assert!(
            checked.modules()[0]
                .layout()
                .obligations()
                .contains(&Obligation::NativePagePermissions)
        );
        let image = checked.materialize().unwrap();
        let mut out = [0];
        image
            .memory()
            .read_exact(GuestVa(0x83ff), &mut out)
            .unwrap();
        assert_eq!(out, [0]);
        assert_eq!(
            image.memory().read_exact(GuestVa(0x8400), &mut out),
            Err(nw_memory::Error::Permission)
        );
        assert!(
            image
                .memory()
                .read_exact(GuestVa(0x8410), &mut out)
                .is_err()
        );
        image.close().unwrap();
    }
    let mut shared = basic();
    shared[0] = load(0x4800, 0x8800, 512, 1024, 5);
    shared[1].file = 0x4900;
    shared[1].va = 0x8900;
    shared[2].va = 0x28000;
    let s = input(&shared, Role::Shared, 0);
    assert_eq!(
        SparseProcessPlan::new(
            &[
                ModuleInput {
                    bytes: &b,
                    placement: placement(Role::Main, 0)
                },
                ModuleInput {
                    bytes: &s,
                    placement: placement(Role::Shared, 0)
                }
            ],
            Backend::Model,
            Limits::default()
        )
        .unwrap_err(),
        Error::Placement
    );
    // A module may occupy another module's holes, not merely its maximum span.
    shared[0].va = 0x10800;
    shared[1].va = 0x10900;
    let s = input(&shared, Role::Shared, 0);
    SparseProcessPlan::new(
        &[
            ModuleInput {
                bytes: &b,
                placement: placement(Role::Main, 0),
            },
            ModuleInput {
                bytes: &s,
                placement: placement(Role::Shared, 0),
            },
        ],
        Backend::Model,
        Limits::default(),
    )
    .unwrap()
    .materialize()
    .unwrap()
    .close()
    .unwrap();
}

#[test]
fn tls_relro_notes_sections_and_phdr_are_declarations_not_owners() {
    let mut p = basic();
    p.extend([
        P {
            kind: 7,
            flags: 4,
            file: 0x8000,
            va: 0x18000,
            size: 8,
            mem: 32,
            align: 8,
        },
        P {
            kind: 0x6474e552,
            flags: 4,
            file: 0,
            va: 0x18000,
            size: 0,
            mem: 0x4000,
            align: 1,
        },
        P {
            kind: 4,
            flags: 4,
            file: 0x8000,
            va: 0x18000,
            size: 8,
            mem: 8,
            align: 1,
        },
    ]);
    let mut b = input(&p, Role::Main, 0x8000);
    let base = elf(&b);
    put64(&mut b, base + 40, 0x200000);
    let checked = plan(&b, Backend::Model, Limits::default()).unwrap();
    let l = checked.modules()[0].layout();
    assert_eq!(l.segments().len(), 2);
    assert_eq!(l.descriptors().len(), 4);
    assert!(l.obligations().contains(&Obligation::RelroAfterLink(4)));
    assert!(l.obligations().contains(&Obligation::ProgramSemantics(5)));
    assert!(l.obligations().contains(&Obligation::Sections));
    assert_eq!(
        l.reconstruction_status(),
        Err(crate::container::Error::Sections)
    );
    assert_eq!(checked.modules()[0].metadata().tls().len(), 1);
    let image = checked.materialize().unwrap();
    assert_eq!(image.memory().stats().unwrap().backings, 2);
    image.memory().write_exact(GuestVa(0x18000), &[7]).unwrap(); // RELRO is post-link.
    assert!(
        image
            .memory()
            .read_exact(GuestVa(0x1bfff), &mut [0])
            .is_err()
    );
    image.close().unwrap();
    p[4].mem = 0x4001;
    assert_eq!(
        layout(&input(&p, Role::Main, 0x8000), Role::Main, 0).unwrap_err(),
        Error::Descriptor
    );
    // Ending inside the page union does not admit a start in its hole.
    p[4].va = 0x14000;
    p[4].mem = 0x5000;
    assert_eq!(
        layout(&input(&p, Role::Main, 0x8000), Role::Main, 0).unwrap_err(),
        Error::Descriptor
    );
    p[4].va = 0x18000;
    p[4].mem = 0x4000;
    // An unconsumed NOTE keeps its unavailable source as an explicit fact.
    p[5].file = 0xc000;
    let b = input(&p, Role::Main, 0x8000);
    let l = layout(&b, Role::Main, 0).unwrap();
    let note = &l.descriptors()[3];
    assert_eq!((note.program, note.kind, note.available), (5, 4, false));
    assert!(l.descriptors()[..3].iter().all(|d| d.available));
    assert!(l.obligations().contains(&Obligation::ProgramSemantics(5)));
    plan(&b, Backend::Model, Limits::default()).unwrap();
    // Required DYNAMIC and TLS bytes still reject when unavailable.
    for i in [1, 3] {
        let mut q = p.clone();
        q[i].file = 0xc000;
        assert_eq!(
            layout(&input(&q, Role::Main, 0x8000), Role::Main, 0).unwrap_err(),
            Error::MissingSource
        );
    }
    let mut p = basic();
    p[0] = load(0, 0x8000, 512, 1024, 5);
    p[1].file = 0x180;
    p[1].va = 0x8180;
    p.insert(
        0,
        P {
            kind: 6,
            flags: 4,
            file: 64,
            va: 0x8040,
            size: 4 * 56,
            mem: 4 * 56,
            align: 8,
        },
    );
    let b = input(&p, Role::Main, 0x81f0);
    let image = plan(&b, Backend::Model, Limits::default())
        .unwrap()
        .materialize()
        .unwrap();
    let mut out = [0; 64];
    image
        .memory()
        .read_exact(GuestVa(0x8000), &mut out)
        .unwrap();
    assert_eq!(&out, &b[elf(&b)..elf(&b) + 64]);
    image.close().unwrap();
    p[0].va += 8;
    assert_eq!(
        layout(&input(&p, Role::Main, 0x81f0), Role::Main, 0).unwrap_err(),
        Error::Descriptor
    );
    p[0].va -= 8;
    let mut after = p.clone();
    after.rotate_left(1);
    assert_eq!(
        layout(&input(&after, Role::Main, 0x81f0), Role::Main, 0).unwrap_err(),
        Error::Descriptor
    );
    p.insert(0, p[0]);
    for d in &mut p[..2] {
        d.size = 5 * 56;
        d.mem = 5 * 56;
    }
    assert_eq!(
        layout(&input(&p, Role::Main, 0x81f0), Role::Main, 0).unwrap_err(),
        Error::Descriptor
    );
}

#[test]
fn large_pure_bss_and_stack_policy_do_not_allocate_padding_or_stack() {
    for size in [4096, 1 << 20, 65 << 20] {
        let mut p = basic();
        p[2].size = 0;
        p[2].mem = size;
        p.push(P {
            kind: 0x6474e551,
            flags: 6,
            file: 0,
            va: 0,
            size: 0,
            mem: 1 << 20,
            align: 16,
        });
        let b = input(&p, Role::Main, 0x8000);
        for backend in [Backend::Model, Backend::Host] {
            let checked = plan(&b, backend, Limits::default()).unwrap();
            assert_eq!(checked.cost().mappings, 2);
            assert_eq!(checked.cost().logical_bytes, 1024 + size as usize);
            let stack = &checked.modules()[0].layout().descriptors()[1];
            assert_eq!(stack.memory, None);
            assert_eq!(stack.declared_memory_bytes, 1 << 20);
            let image = checked.materialize().unwrap();
            let s = &image.segments()[1];
            assert_eq!(
                image
                    .memory()
                    .lease_read(s.mapping)
                    .unwrap()
                    .backing_version()
                    .unwrap()
                    .1,
                0
            );
            let mut chunk = [0xff; 4096];
            for offset in [0, (size - 4096) / 2, size - 4096] {
                image
                    .memory()
                    .read_exact(GuestVa(0x18000 + offset), &mut chunk)
                    .unwrap();
                assert_eq!(chunk, [0; 4096]);
            }
            image.close().unwrap();
        }
        p[3].flags = 7;
        assert_eq!(
            layout(&input(&p, Role::Main, 0x8000), Role::Main, 0).unwrap_err(),
            Error::Descriptor
        );
    }
}

#[test]
fn malformed_metadata_blocks_materialization_but_keeps_layout_diagnostic() {
    let p = basic();
    let mut b = input(&p, Role::Main, 0x8000);
    file_write(&mut b, &p, 0x4100, &999u64.to_le_bytes());
    assert!(layout(&b, Role::Main, 0).is_ok());
    assert_eq!(
        plan(&b, Backend::Model, Limits::default()).unwrap_err(),
        Error::Dynamic(dynamic::Error::UnsupportedTag)
    );
}

#[test]
fn console_source_owners_do_not_become_loads_and_parameters_remain_unresolved() {
    for kind in [0x61000000, 0x61000010, 0x6fffff00] {
        let mut p = basic();
        p[2].kind = kind;
        p.push(P {
            kind: 0x61000001,
            flags: 4,
            file: 0x4000,
            va: 0x8000,
            size: 8,
            mem: 8,
            align: 8,
        });
        let b = input(&p, Role::Main, 0x8000);
        let checked = plan(&b, Backend::Model, Limits::default()).unwrap();
        let l = checked.modules()[0].layout();
        assert_eq!(l.segments().len(), 1);
        assert!(l.obligations().contains(&Obligation::MemoryOutsideLoads(2)));
        assert!(l.obligations().contains(&Obligation::ProgramSemantics(3)));
        let image = checked.materialize().unwrap();
        assert_eq!(image.memory().stats().unwrap().backings, 1);
        assert!(
            image
                .memory()
                .read_exact(GuestVa(0x18000), &mut [0])
                .is_err()
        );
        image.close().unwrap();
    }
}
