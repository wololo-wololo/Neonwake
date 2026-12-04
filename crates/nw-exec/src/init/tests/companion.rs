use super::*;

fn owned(specs: &[Spec], selected: &[usize]) -> Result<Lifecycle, Error> {
    Lifecycle::with_ownership(
        &modules(specs),
        &memory(),
        InitCaps::MAX,
        Ownership {
            main: MainOwner::Loader,
            shared_preinit: selected,
        },
        admitted,
    )
}

#[test]
fn explicit_shared_preinit_is_delegated_but_its_init_is_retained() {
    for count in [2, 8, 64] {
        for main in 0..count {
            let mut specs: Vec<_> = (0..count).map(|i| spec(i == main, &[])).collect();
            let selected: Vec<_> = (0..count).filter(|&i| i != main).collect();
            specs[main].needed = selected.clone();
            for &i in &selected {
                specs[i].records = vec![
                    rec(DT_INIT, CODE + 16 * i as u64, 0),
                    // This is intentionally unreadable: only the CRT may read it.
                    rec(DT_PREINIT_ARRAY, DATA + DATA_BYTES, 1),
                    rec(DT_FINI, CODE + 16 * i as u64 + 8, 0),
                ];
            }
            assert!(matches!(plan(&specs), Err(Error::Record { .. })));
            let mut life = owned(&specs, &selected).unwrap();
            assert_eq!(
                life.shared_preinit()
                    .iter()
                    .map(|d| d.module)
                    .collect::<Vec<_>>(),
                selected
            );
            for d in life.shared_preinit() {
                assert_eq!(
                    d.array,
                    ByteRange::new(GuestVa(DATA + DATA_BYTES), 8).unwrap()
                );
                assert_eq!(d.initializer, GuestVa(CODE + 16 * d.module as u64));
            }
            assert_eq!(life.init_calls().len(), count - 1);
            assert!(life.init_calls().iter().all(|c| c.phase == Phase::Init));
            let mut model = Model::default();
            life.run_init(&mut model).unwrap();
            life.run_fini(&mut model).unwrap();
            assert_eq!(model.calls.len(), 2 * (count - 1));
            assert_eq!(
                life.shared_preinit()
                    .iter()
                    .map(|d| d.module)
                    .collect::<Vec<_>>(),
                selected
            );
        }
    }
}

#[test]
fn delegation_rejects_missing_owners_and_keeps_record_graph_and_cap_checks() {
    let mut specs = graph(&[&[1], &[]]);
    specs[1].records = vec![rec(DT_INIT, CODE, 0), rec(DT_PREINIT_ARRAY, DATA, 1)];
    for selected in [&[0][..], &[2], &[usize::MAX], &[1, 1]] {
        assert!(matches!(
            owned(&specs, selected),
            Err(Error::PreinitOwnership { .. })
        ));
    }
    for records in [
        vec![rec(DT_PREINIT_ARRAY, DATA, 1)],
        vec![rec(DT_INIT, 0, 0), rec(DT_PREINIT_ARRAY, DATA, 1)],
        vec![rec(DT_INIT, CODE, 0)],
        vec![rec(DT_INIT, CODE, 0), rec(DT_PREINIT_ARRAY, DATA, 0)],
    ] {
        specs[1].records = records;
        assert!(matches!(
            owned(&specs, &[1]),
            Err(Error::PreinitOwnership { module: 1 })
        ));
    }
    specs[1].records = vec![rec(DT_INIT, CODE, 0), rec(DT_PREINIT_ARRAY, DATA, 2)];
    let caps = InitCaps {
        entries: 1,
        ..InitCaps::MAX
    };
    assert!(matches!(
        Lifecycle::with_ownership(
            &modules(&specs),
            &memory(),
            caps,
            Ownership {
                main: MainOwner::Loader,
                shared_preinit: &[1]
            },
            admitted
        ),
        Err(Error::Limit)
    ));
    specs[1].records.push(rec(DT_PREINIT_ARRAY, DATA, 1));
    assert!(matches!(
        owned(&specs, &[1]),
        Err(Error::Record { module: 1 })
    ));
    specs[1].records.pop();
    specs[1].records.push(rec(999, 0, 0));
    assert!(matches!(
        owned(&specs, &[1]),
        Err(Error::Record { module: 1 })
    ));
    specs[1].records.pop();
    specs[1].needed = vec![0];
    assert!(matches!(owned(&specs, &[1]), Err(Error::Cycle(_))));
    specs[1].needed = vec![2];
    assert!(matches!(
        owned(&specs, &[1]),
        Err(Error::Dependency { module: 1 })
    ));
}

#[test]
fn delegation_does_not_change_main_or_other_arrays_or_admission() {
    let m = memory();
    put(&m, DATA, &[CODE + 16, CODE + 32, CODE + 48]);
    let mut specs = graph(&[&[1], &[]]);
    specs[0].records = vec![rec(DT_PREINIT_ARRAY, DATA, 1)];
    specs[1].records = vec![
        rec(DT_INIT, CODE, 0),
        rec(DT_PREINIT_ARRAY, DATA + DATA_BYTES, 1),
        rec(DT_INIT_ARRAY, DATA + 8, 1),
        rec(DT_FINI_ARRAY, DATA + 16, 1),
    ];
    let ownership = Ownership {
        main: MainOwner::Loader,
        shared_preinit: &[1],
    };
    let life = Lifecycle::with_ownership(&modules(&specs), &m, InitCaps::MAX, ownership, admitted)
        .unwrap();
    assert_eq!(
        life.init_calls()
            .iter()
            .map(|c| c.target.0)
            .collect::<Vec<_>>(),
        [CODE + 16, CODE, CODE + 32]
    );
    assert_eq!(life.fini_calls()[0].target, GuestVa(CODE + 48));
    assert!(matches!(
        Lifecycle::with_ownership(&modules(&specs), &m, InitCaps::MAX, ownership, |va| va.0
            != CODE),
        Err(Error::Unadmitted(_))
    ));
    assert!(matches!(
        Lifecycle::with_ownership(
            &modules(&specs),
            &m,
            InitCaps::MAX,
            Ownership {
                main: MainOwner::EntryOwnsInitFini,
                ..ownership
            },
            admitted
        ),
        Err(Error::MainOwnership)
    ));
}

#[test]
fn delegated_span_is_checked_and_relocated_without_reading_slots() {
    let mut specs = graph(&[&[1], &[]]);
    specs[1].bias = 0x1000;
    specs[1].records = vec![
        rec(DT_INIT, CODE - 0x1000, 0),
        rec(DT_PREINIT_ARRAY, DATA + DATA_BYTES - 0x1000, 1),
    ];
    let life = owned(&specs, &[1]).unwrap();
    assert_eq!(life.shared_preinit()[0].initializer, GuestVa(CODE));
    assert_eq!(
        life.shared_preinit()[0].array,
        ByteRange::new(GuestVa(DATA + DATA_BYTES), 8).unwrap()
    );
    for (bias, address) in [
        (0, DATA + 1),
        (0, u64::MAX - 7),
        (0x1000, u64::MAX - 0x1007),
    ] {
        specs[1].bias = bias;
        specs[1].records[1].address = address;
        assert!(matches!(
            owned(&specs, &[1]),
            Err(Error::Address {
                module: 1,
                phase: Phase::Preinit
            })
        ));
    }
}

#[test]
fn empty_shared_preinit_is_metadata_without_calls_reads_or_ownership() {
    for main in 0..2 {
        let shared = 1 - main;
        let mut specs = vec![spec(main == 0, &[]), spec(main == 1, &[])];
        specs[main].needed = vec![shared];
        specs[shared].records = vec![rec(DT_PREINIT_ARRAY, u64::MAX, 0), rec(DT_INIT, CODE, 0)];
        let mut life = plan(&specs).unwrap();
        assert!(life.shared_preinit().is_empty());
        assert_eq!(life.init_calls().len(), 1);
        assert_eq!(life.init_calls()[0].phase, Phase::Init);
        assert_eq!(life.init_calls()[0].module, shared);
        let mut caller = Model::default();
        life.run_init(&mut caller).unwrap();
        assert_eq!(caller.calls.len(), 1);
        // A declared slot is nonempty even if its raw pointer is zero.
        specs[shared].records[0].values.push(0);
        assert!(matches!(plan(&specs), Err(Error::Record { .. })));
        specs[shared].records[0].values.clear();
        specs[shared].records.push(rec(DT_PREINIT_ARRAY, 0, 0));
        assert!(matches!(plan(&specs), Err(Error::Record { .. })));
        specs[shared].records.pop();
        specs[shared].needed = vec![main];
        assert!(matches!(plan(&specs), Err(Error::Cycle(_))));
    }
}

/// `Builder::span` replaced two inline checks (the loader array read and the
/// delegated span). Both old forms are reproduced here as oracles over
/// aligned, misaligned, biased, wrapping and edge-of-address-space inputs.
#[test]
fn shared_span_matches_both_replaced_inline_checks() {
    let m = memory();
    let words = [0, 1, 2, MAX_ARRAY_ENTRIES as u64];
    let addresses = [
        0,
        1,
        7,
        8,
        DATA,
        DATA + 4,
        u64::MAX - 7,
        u64::MAX - 8,
        u64::MAX - 15,
        u64::MAX - 16,
        u64::MAX,
    ];
    for bias in [0, 1, 8, 0x1000, u64::MAX - 7, u64::MAX] {
        let mut specs = graph(&[&[]]);
        specs[0].bias = bias;
        let modules = modules(&specs);
        let b = Builder {
            modules: &modules,
            memory: &m,
            admit: |_| true,
        };
        for &address in &addresses {
            for &count in &words {
                let r = rec(DT_PREINIT_ARRAY, address, count as usize);
                let bad = || Error::Address {
                    module: 0,
                    phase: Phase::Preinit,
                };
                let new = b.span(0, &r, Phase::Preinit);
                // Old delegated form: bias, ByteRange, then alignment.
                let delegated = bias.checked_add(address).ok_or_else(bad).and_then(|start| {
                    let range = ByteRange::new(GuestVa(start), count * WORD).map_err(|_| bad())?;
                    if start.is_multiple_of(WORD) {
                        Ok(range)
                    } else {
                        Err(bad())
                    }
                });
                assert_eq!(
                    new, delegated,
                    "bias {bias:#x} address {address:#x} count {count}"
                );
                if count != 0 {
                    // Old array form (only reached for nonempty records).
                    let array = bias.checked_add(address).ok_or_else(bad).and_then(|start| {
                        let bytes = count * WORD;
                        if !start.is_multiple_of(WORD) || start.checked_add(bytes).is_none() {
                            Err(bad())
                        } else {
                            Ok((start, bytes))
                        }
                    });
                    assert_eq!(new.map(|s| (s.start().0, s.len())), array);
                }
            }
        }
    }
}

#[test]
fn startup_policy_selects_exactly_the_nonempty_shared_preinit_records() {
    // main (nonempty preinit), owner, empty-record companion, no-record
    // companion, owner with a repeated empty tag before its nonempty one.
    let mut specs = graph(&[&[1, 2, 3, 4], &[], &[], &[], &[]]);
    specs[0].records = vec![rec(DT_PREINIT_ARRAY, DATA, 1)];
    specs[1].records = vec![rec(DT_INIT, CODE, 0), rec(DT_PREINIT_ARRAY, DATA, 1)];
    specs[2].records = vec![rec(DT_INIT, CODE + 16, 0), rec(DT_PREINIT_ARRAY, DATA, 0)];
    specs[3].records = vec![rec(DT_INIT_ARRAY, DATA, 1)];
    specs[4].records = vec![
        rec(DT_PREINIT_ARRAY, DATA, 0),
        rec(DT_PREINIT_ARRAY, DATA + 8, 2),
    ];
    assert_eq!(crt_owned_shared_preinit(&modules(&specs)), [1, 4]);
    assert!(crt_owned_shared_preinit(&[]).is_empty());
    // The repeated tag is still the lifecycle's record refusal.
    assert_eq!(
        owned(&specs, &[1, 4]).unwrap_err(),
        Error::Record { module: 4 }
    );
    specs[4].records.remove(0);
    specs[0].records.clear();
    // Selected but without a DT_INIT: no demonstrated consumer, refused.
    assert_eq!(
        owned(&specs, &crt_owned_shared_preinit(&modules(&specs))).unwrap_err(),
        Error::PreinitOwnership { module: 4 }
    );
    specs[4].records.push(rec(DT_INIT, CODE + 32, 0));
    let life = owned(&specs, &crt_owned_shared_preinit(&modules(&specs))).unwrap();
    assert_eq!(
        life.shared_preinit()
            .iter()
            .map(|d| (d.module, d.array.len()))
            .collect::<Vec<_>>(),
        [(1, 8), (4, 16)]
    );
    // The loader schedules no preinit call for the delegated arrays.
    assert!(life.init_calls().iter().all(|c| c.phase != Phase::Preinit));
}
