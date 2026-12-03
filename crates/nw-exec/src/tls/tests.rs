use super::*;

pub(super) fn tls(address: u64, init: u64, memory: u64, alignment: u64) -> Tls {
    Tls {
        address,
        initialized_bytes: init,
        memory_bytes: memory,
        alignment,
    }
}
pub(super) const LAYOUT: TlsLayout = TlsLayout {
    tcb_bytes: 64,
    tcb_align: 16,
    self_pointer: Some(0),
    dtv_pointer: Some(8),
};
fn plan(modules: &[Tls]) -> Result<StaticTlsPlan, Error> {
    let refs: Vec<&Tls> = modules.iter().collect();
    StaticTlsPlan::new(&refs, LAYOUT, TlsCaps::MAX)
}
fn offsets(p: &StaticTlsPlan) -> Vec<u64> {
    (0..p.len())
        .map(|i| p.tp_offset(p.module_id(i).unwrap()).unwrap())
        .collect()
}

#[test]
fn offsets_are_nonzero_and_follow_variant_two() {
    // 5 bytes @8 -> 8; 3 @16 -> round_up(8 + 3, 16) = 16; 100 @64 -> 128.
    let p = plan(&[tls(0, 5, 5, 8), tls(16, 1, 3, 16), tls(64, 0, 100, 64)]).unwrap();
    assert_eq!(offsets(&p), [8, 16, 128]);
    assert_eq!(p.alignment(), 64);
    assert_eq!(p.static_bytes(), 128);
    // DTV after the 64-byte TCB: generation, max index and three entries.
    assert_eq!(p.dtv_offset(), Some(192));
    assert_eq!(p.block_bytes(), 192 + 5 * 8);
    let id = p.module_id(1).unwrap();
    assert_eq!((id.index(), id.generation()), (2, p.generation()));
    assert_eq!(p.template_bytes(id), Ok((1, 3)));
}

#[test]
fn mixed_alignments_keep_every_block_aligned_below_an_aligned_tp() {
    let p = plan(&[
        tls(0, 1, 1, 1),
        tls(0, 7, 9, 4096),
        tls(0, 0, 3, 2),
        tls(0, 2, 2, 32),
    ])
    .unwrap();
    assert_eq!(offsets(&p), [1, 4096, 4100, 4128]);
    assert_eq!(p.alignment(), 4096);
    assert_eq!(p.static_bytes(), 8192);
    let aligns = [1, 4096, 2, 32];
    for (i, off) in offsets(&p).into_iter().enumerate() {
        // tp = static_bytes for a block starting at 0.
        assert!((p.static_bytes() - off).is_multiple_of(aligns[i]));
    }
}

#[test]
fn zero_memory_module_and_empty_plan_are_supported() {
    let p = plan(&[tls(0, 0, 0, 1), tls(0, 4, 4, 4)]).unwrap();
    assert_eq!(offsets(&p), [0, 4]);
    let empty = plan(&[]).unwrap();
    assert!(empty.is_empty());
    assert_eq!(empty.static_bytes(), 0);
    assert_eq!(empty.block_bytes(), 64 + 16);
    let no_dtv = StaticTlsPlan::new(
        &[],
        TlsLayout {
            dtv_pointer: None,
            ..LAYOUT
        },
        TlsCaps::MAX,
    )
    .unwrap();
    assert_eq!((no_dtv.dtv_offset(), no_dtv.block_bytes()), (None, 64));
}

#[test]
fn every_descriptor_rejection_is_distinct() {
    // p_align 0 means no constraint, exactly like 1.
    let zero = plan(&[tls(3, 0, 5, 0), tls(0, 0, 3, 0)]).unwrap();
    let one = plan(&[tls(3, 0, 5, 1), tls(0, 0, 3, 1)]).unwrap();
    assert_eq!(offsets(&zero), offsets(&one));
    assert_eq!(offsets(&zero), [5, 8]);
    assert_eq!(plan(&[tls(0, 0, 1, 12)]).err(), Some(Error::Alignment));
    assert_eq!(plan(&[tls(0, 2, 1, 1)]).err(), Some(Error::TemplateSize));
    assert_eq!(
        plan(&[tls(0, 0, 1, MAX_TLS_ALIGNMENT * 2)]).err(),
        Some(Error::Limit)
    );
    assert_eq!(
        plan(&[tls(0, 0, 8, 8), tls(0, 0, u64::MAX - 4, 1)]).err(),
        Some(Error::Overflow)
    );
    assert_eq!(
        plan(&[tls(0, 0, u64::MAX, 16)]).err(),
        Some(Error::Overflow)
    );
    assert_eq!(
        plan(&[tls(0, 0, MAX_STATIC_TLS_BYTES + 1, 1)]).err(),
        Some(Error::Limit)
    );
    // Within the cap per module, but the sum plus padding is not.
    let half = MAX_STATIC_TLS_BYTES / 2;
    assert!(plan(&[tls(0, 0, half, 1), tls(0, 0, half, 1)]).is_ok());
    assert_eq!(
        plan(&[tls(0, 0, half, 1), tls(0, 0, half, 1), tls(0, 0, 1, 1)]).err(),
        Some(Error::Limit)
    );
    // Final rounding to the TCB alignment counts against the cap.
    assert_eq!(
        plan(&[tls(0, 0, MAX_STATIC_TLS_BYTES - 1, 1)]).map(|p| p.static_bytes()),
        Ok(MAX_STATIC_TLS_BYTES)
    );
    let caps = TlsCaps {
        static_bytes: 17,
        ..TlsCaps::MAX
    };
    let m = tls(0, 0, 17, 1);
    assert_eq!(
        StaticTlsPlan::new(&[&m], LAYOUT, caps).err(),
        Some(Error::Limit)
    );
}

#[test]
fn caps_are_checked_before_module_work() {
    let bad = tls(0, 9, 1, 3);
    let many: Vec<&Tls> = vec![&bad; MAX_TLS_MODULES + 1];
    // The count fails before the first (invalid) descriptor is examined.
    assert_eq!(
        StaticTlsPlan::new(&many, LAYOUT, TlsCaps::MAX).err(),
        Some(Error::Limit)
    );
    let caps = TlsCaps {
        modules: 1,
        ..TlsCaps::MAX
    };
    assert_eq!(
        StaticTlsPlan::new(&[&bad, &bad], LAYOUT, caps).err(),
        Some(Error::Limit)
    );
    for caps in [
        TlsCaps {
            modules: MAX_TLS_MODULES + 1,
            ..TlsCaps::MAX
        },
        TlsCaps {
            static_bytes: MAX_STATIC_TLS_BYTES + 1,
            ..TlsCaps::MAX
        },
        TlsCaps {
            alignment: MAX_TLS_ALIGNMENT * 2,
            ..TlsCaps::MAX
        },
    ] {
        assert_eq!(
            StaticTlsPlan::new(&[], LAYOUT, caps).err(),
            Some(Error::Limit)
        );
    }
    let ok = tls(0, 0, 1, 1);
    let full: Vec<&Tls> = vec![&ok; MAX_TLS_MODULES];
    let p = StaticTlsPlan::new(&full, LAYOUT, TlsCaps::MAX).unwrap();
    assert_eq!(p.module_id(MAX_TLS_MODULES - 1).unwrap().index(), 256);
    assert_eq!(p.module_id(MAX_TLS_MODULES), None);
}

#[test]
fn layout_parameter_is_validated() {
    let check = |layout| StaticTlsPlan::new(&[], layout, TlsCaps::MAX).err();
    assert_eq!(
        check(TlsLayout {
            tcb_align: 0,
            ..LAYOUT
        }),
        Some(Error::Alignment)
    );
    assert_eq!(
        check(TlsLayout {
            tcb_align: 24,
            ..LAYOUT
        }),
        Some(Error::Alignment)
    );
    // Below amd64 TLS_TCB_ALIGN, tp and the TCB words could be misaligned:
    // with tcb_align 1 and one 3-byte module, tp % 8 would be 3.
    let small = TlsLayout {
        tcb_bytes: 16,
        tcb_align: 1,
        self_pointer: Some(0),
        dtv_pointer: Some(8),
    };
    let module = tls(0, 0, 3, 1);
    assert_eq!(
        StaticTlsPlan::new(&[&module], small, TlsCaps::MAX).err(),
        Some(Error::Layout)
    );
    let fixed = StaticTlsPlan::new(
        &[&module],
        TlsLayout {
            tcb_align: 16,
            ..small
        },
        TlsCaps::MAX,
    )
    .unwrap();
    assert!(fixed.static_bytes().is_multiple_of(16));
    for small in [1, 2, 8] {
        assert_eq!(
            check(TlsLayout {
                tcb_align: small,
                ..LAYOUT
            }),
            Some(Error::Layout)
        );
    }
    assert_eq!(
        check(TlsLayout {
            tcb_align: MAX_TLS_ALIGNMENT * 2,
            ..LAYOUT
        }),
        Some(Error::Limit)
    );
    for bad in [
        TlsLayout {
            tcb_bytes: 0,
            ..LAYOUT
        },
        TlsLayout {
            tcb_bytes: MAX_TCB_BYTES + 1,
            ..LAYOUT
        },
        TlsLayout {
            self_pointer: Some(4),
            ..LAYOUT
        },
        TlsLayout {
            dtv_pointer: Some(64),
            ..LAYOUT
        },
        TlsLayout {
            dtv_pointer: Some(u64::MAX - 7),
            ..LAYOUT
        },
        TlsLayout {
            dtv_pointer: Some(0),
            ..LAYOUT
        },
    ] {
        assert_eq!(check(bad), Some(Error::Layout), "{bad:?}");
    }
    // A nonzero self-pointer offset is a valid parameter, not a fixed constant.
    assert!(
        check(TlsLayout {
            self_pointer: Some(56),
            dtv_pointer: None,
            ..LAYOUT
        })
        .is_none()
    );
}

#[test]
fn identities_from_other_plans_or_positions_are_stale() {
    let a = plan(&[tls(0, 1, 1, 1)]).unwrap();
    let b = plan(&[tls(0, 1, 1, 1)]).unwrap();
    assert_ne!(a.generation(), b.generation());
    let id = a.module_id(0).unwrap();
    assert_eq!(a.tp_offset(id), Ok(1));
    assert_eq!(b.tp_offset(id), Err(Error::StaleModule));
    let forged = TlsModuleId {
        index: 2,
        generation: a.generation(),
    };
    assert_eq!(a.tp_offset(forged), Err(Error::StaleModule));
    let zero = TlsModuleId {
        index: 0,
        generation: a.generation(),
    };
    assert_eq!(a.template_bytes(zero), Err(Error::StaleModule));
}

/// Independent reference: u128 arithmetic, ceiling division, separate checks.
fn oracle(modules: &[Tls], caps: TlsCaps) -> Result<(Vec<u64>, u64), Error> {
    if modules.len() > caps.modules {
        return Err(Error::Limit);
    }
    let mut previous: u128 = 0;
    let mut max_align: u128 = u128::from(LAYOUT.tcb_align);
    let mut out = Vec::new();
    for m in modules {
        let align = if m.alignment == 0 {
            1
        } else {
            u128::from(m.alignment)
        };
        if align.count_ones() != 1 {
            return Err(Error::Alignment);
        }
        if align > u128::from(caps.alignment) {
            return Err(Error::Limit);
        }
        if m.initialized_bytes > m.memory_bytes {
            return Err(Error::TemplateSize);
        }
        // Smallest offset >= end whose block start, tp - offset, has the
        // image's residue: (offset + p_vaddr) % align == 0.
        let end = previous + u128::from(m.memory_bytes);
        let offset = end + (align - (end + u128::from(m.address)) % align) % align;
        if end > u128::from(u64::MAX) || offset > u128::from(u64::MAX) {
            return Err(Error::Overflow);
        }
        if offset > u128::from(caps.static_bytes) {
            return Err(Error::Limit);
        }
        max_align = max_align.max(align);
        out.push(offset as u64);
        previous = offset;
    }
    let total = previous.div_ceil(max_align) * max_align;
    if total > u128::from(caps.static_bytes) {
        return Err(Error::Limit);
    }
    Ok((out, total as u64))
}

#[test]
fn planner_matches_independent_oracle_on_generated_inputs() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let caps = TlsCaps {
        modules: 12,
        static_bytes: 1 << 16,
        alignment: 1 << 12,
    };
    let mut accepted = 0;
    let mut misaligned = 0;
    let mut errors = std::collections::BTreeMap::new();
    for _ in 0..20_000 {
        let count = (next() % 14) as usize;
        let modules: Vec<Tls> = (0..count)
            .map(|_| {
                let r = next();
                let alignment = match r % 23 {
                    0 => 0,
                    1 => 3 << (r % 5),
                    2 => 1 << 13,
                    n => 1 << (n % 13),
                };
                let memory = match (r >> 8) % 41 {
                    0 => u64::MAX - (r >> 20) % 64,
                    1 => 0,
                    2 => 1 << 15,
                    _ => (r >> 16) % 3000,
                };
                let init = match (r >> 24) % 29 {
                    0 => memory.saturating_add(1),
                    _ => memory.min((r >> 32) % 3000),
                };
                let address = match (r >> 40) % 7 {
                    0 => 5,
                    1 => (r >> 44) % 4096,
                    _ => alignment.max(1) * ((r >> 44) % 4),
                };
                tls(address, init, memory, alignment)
            })
            .collect();
        let refs: Vec<&Tls> = modules.iter().collect();
        let got = StaticTlsPlan::new(&refs, LAYOUT, caps).map(|p| (offsets(&p), p.static_bytes()));
        let want = oracle(&modules, caps);
        assert_eq!(got, want);
        match want {
            Ok(_) => {
                accepted += 1;
                let odd = |m: &Tls| m.alignment > 1 && !m.address.is_multiple_of(m.alignment);
                if modules.iter().any(odd) {
                    misaligned += 1;
                }
            }
            Err(e) => *errors.entry(e.code()).or_insert(0) += 1,
        }
    }
    // The generator reaches acceptance (including p_align 0 and misaligned
    // images) and every descriptor rejection.
    assert!(accepted > 1000, "{accepted}");
    assert!(misaligned > 300, "{misaligned}");
    assert_eq!(errors.len(), 4, "{errors:?}");
}

#[test]
fn freebsd_amd64_layout_matches_struct_tcb() {
    let l = TlsLayout::FREEBSD_AMD64;
    // struct tcb { tcb_self; tcb_dtv; tcb_thread; }: three words, align 16.
    assert_eq!(
        (l.tcb_bytes, l.tcb_align, l.self_pointer, l.dtv_pointer),
        (24, 16, Some(0), Some(8))
    );
    // 5 bytes @8 -> static 16 (tp aligned 16); DTV right after the 24-byte TCB.
    let p = StaticTlsPlan::new(&[&tls(0, 5, 5, 8)], l, TlsCaps::MAX).unwrap();
    assert_eq!(p.static_bytes(), 16);
    assert_eq!(p.dtv_offset(), Some(16 + 24));
    assert_eq!(p.block_bytes(), 16 + 24 + 8 * 3);
}

/// A misaligned image keeps its residue below tp, as FreeBSD rtld's
/// `calculate_tls_offset` places it.
#[test]
fn misaligned_images_follow_rtld_calculate_tls_offset() {
    // rtld: res = prev + size + align - 1; res -= (res + p_vaddr) & (align - 1).
    let rtld = |prev: u64, size: u64, align: u64, vaddr: u64| {
        let res = prev + size + align - 1;
        res - ((res + vaddr) & (align - 1))
    };
    // 5 bytes @8 at p_vaddr 4: 12, so tp - 12 = 4 (mod 8). Then 3 bytes @16
    // at p_vaddr 0x1003: 29, so tp - 29 = 0x1003 (mod 16).
    let p = plan(&[tls(4, 5, 5, 8), tls(0x1003, 1, 3, 16)]).unwrap();
    assert_eq!(offsets(&p), [12, 29]);
    assert_eq!(offsets(&p), [rtld(0, 5, 8, 4), rtld(12, 3, 16, 0x1003)]);
    for (m, vaddr, align) in [(0, 4u64, 8u64), (1, 0x1003, 16)] {
        let below = p.tp_offset(p.module_id(m).unwrap()).unwrap();
        assert_eq!(below.wrapping_neg() % align, vaddr % align);
    }
    // Aligned images keep the round-up rule exactly.
    for vaddr in [0, 8, 64] {
        assert_eq!(rtld(0, 5, 8, vaddr), 8);
    }
    assert_eq!(offsets(&plan(&[tls(64, 5, 5, 8)]).unwrap()), [8]);
}

#[test]
fn tls_relocation_kinds_are_supported_unsupported_or_not_tls() {
    use TlsRelocation::*;
    assert_eq!(TlsKind::of(16), TlsKind::Supported(DtpMod64));
    assert_eq!(TlsKind::of(17), TlsKind::Supported(DtpOff64));
    assert_eq!(TlsKind::of(18), TlsKind::Supported(TpOff64));
    // DTPOFF32 (21), TPOFF32 (23), TLSDESC (36) and the other psABI TLS kinds.
    for kind in [19, 20, 21, 22, 23, 34, 35, 36] {
        assert_eq!(TlsKind::of(kind), TlsKind::Unsupported, "kind {kind}");
    }
    for kind in [0, 1, 6, 7, 8, 15, 24, 33, 37, u32::MAX] {
        assert_eq!(TlsKind::of(kind), TlsKind::NotTls, "kind {kind}");
    }
}

#[test]
fn tls_relocation_values_follow_rtld_amd64() {
    // Offsets 8 (5 @8) and 128 (round_up(8 + 100, 64)).
    let p = plan(&[tls(0, 5, 5, 8), tls(64, 0, 100, 64)]).unwrap();
    let (a, b) = (p.module_id(0).unwrap(), p.module_id(1).unwrap());
    let v = |k, id, value, addend| p.relocation_value(k, id, value, addend, 0);
    use TlsRelocation::*;
    // DTPMOD64 is TlsModuleId::index, whatever the symbol.
    assert_eq!(v(DtpMod64, a, 0, 0), Ok(1));
    assert_eq!(v(DtpMod64, b, 7, 3), Ok(2));
    assert_eq!(v(DtpOff64, b, 40, 2), Ok(42));
    assert_eq!(v(DtpOff64, b, 40, -40), Ok(0));
    // TPOFF64: value + addend - tp_offset, as the two's complement of the
    // distance below tp. The end of a block is allowed (one past).
    assert_eq!(v(TpOff64, a, 1, 2), Ok((3i64 - 8) as u64));
    assert_eq!(v(TpOff64, b, 0, 0), Ok((-128i64) as u64));
    assert_eq!(v(TpOff64, b, 100, 0), Ok((-28i64) as u64));
    // Outside the block, below zero or overflowing: Relocation.
    assert_eq!(v(TpOff64, a, 5, 1), Err(Error::Relocation));
    assert_eq!(v(DtpOff64, a, 0, -1), Err(Error::Relocation));
    assert_eq!(v(DtpOff64, a, u64::MAX, 1), Err(Error::Relocation));
    // rtld adds DTPMOD64 and DTPOFF64 to the word in place, wrapping as
    // unsigned; TPOFF64 replaces it.
    let w = |k, value, addend, word| p.relocation_value(k, b, value, addend, word);
    assert_eq!(w(DtpMod64, 0, 0, 0x100), Ok(0x102));
    assert_eq!(w(DtpMod64, 0, 0, u64::MAX), Ok(1));
    assert_eq!(w(DtpOff64, 40, 2, 0x1000), Ok(0x102a));
    assert_eq!(w(DtpOff64, 40, 2, u64::MAX - 1), Ok(40));
    assert_eq!(w(TpOff64, 0, 0, 0x1234), Ok((-128i64) as u64));
    // A range failure stays a failure whatever the word holds.
    assert_eq!(w(DtpOff64, 101, 0, 7), Err(Error::Relocation));
    // Another plan's identity is stale for every kind.
    let other = plan(&[tls(0, 5, 5, 8)]).unwrap().module_id(0).unwrap();
    for k in [DtpMod64, DtpOff64, TpOff64] {
        assert_eq!(v(k, other, 0, 0), Err(Error::StaleModule));
    }
}
