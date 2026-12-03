// SPDX-License-Identifier: GPL-2.0-only

//! The module cache reuses a lowered module exactly while its code is
//! unchanged: code writes and remaps are revalidated against the bytes, and
//! changed code evicts and recompiles. Descriptors are not part of a module.

use nw_memory::{ByteRange, GuestVa, Mapping, Memory, Protection};
use nw_shader::{
    memory::{self, Snapshot},
    module_cache::{Error, Lowering, ModuleCache, ModuleCacheStatistics},
    spirv,
    ssa::Stage,
    testing::{asm::*, int_programs::store, raw_buffer_descriptor},
    translate::{FloatMode, InitialExec, InputValue, TranslateOptions},
    wave::WaveLowering,
};
use std::sync::Arc;

const CODE: u64 = 0x1000;
const LOCAL: Lowering = Lowering::Compute {
    local_size: [32, 1, 1],
    lds_bytes: 0,
    wave: WaveLowering::Native { subgroup: 32 },
};

/// `v_mov_b32 v1, value`, stored through the output V# at s[4:7].
fn program(value: u32) -> Vec<u32> {
    let mut code = vec![vop1(0x01, 1, LITERAL), value];
    code.extend(store(1));
    code.push(S_ENDPGM);
    code
}

fn bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Memory holding `words` at [`CODE`], and its mapping.
fn fixture(words: &[u32]) -> (Memory, Mapping) {
    let size = words.len() as u64 * 4;
    let mem = Memory::new(size as usize);
    let backing = mem.allocate(size as usize).unwrap();
    let range = ByteRange::new(GuestVa(CODE), size).unwrap();
    let mapping = mem.map(range, backing, 0, Protection::ReadWrite).unwrap();
    mem.write_exact(GuestVa(CODE), &bytes(words)).unwrap();
    (mem, mapping)
}

fn options() -> TranslateOptions {
    let mut options = TranslateOptions::compute(32, 8);
    options.strict_mode_writes = true;
    options
}

fn stats(hits: u64, revalidated: u64, misses: u64, evicted: u64) -> ModuleCacheStatistics {
    ModuleCacheStatistics {
        hits,
        revalidated,
        misses,
        evicted,
    }
}

#[test]
fn modules_are_reused_per_code_options_and_lowering() {
    let code = program(7);
    let (mem, mapping) = fixture(&code);
    let range = mapping.range();
    let mut cache = ModuleCache::new();
    let first = cache
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    let again = cache
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(cache.statistics(), stats(1, 0, 1, 0));
    // Another float mode or workgroup size is another variant.
    let mut ieee = options();
    ieee.float_mode = FloatMode {
        mode: 0xF0,
        ieee: true,
        ..FloatMode::default()
    };
    let other = cache.module(&mem, mapping, range, &ieee, LOCAL).unwrap();
    let wide = Lowering::Compute {
        local_size: [64, 1, 1],
        lds_bytes: 0,
        wave: WaveLowering::Native { subgroup: 32 },
    };
    let larger = cache
        .module(&mem, mapping, range, &options(), wide)
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &other) && !Arc::ptr_eq(&first, &larger));
    assert_eq!(larger.module.interface().local_size, [64, 1, 1]);
    assert_eq!(cache.statistics(), stats(1, 0, 3, 0));
    assert_eq!(cache.len(), 3);
}

#[test]
fn a_variant_never_serves_another_wave_lowering() {
    let code = program(7);
    let (mem, mapping) = fixture(&code);
    let range = mapping.range();
    let mut wave64 = options();
    wave64.wave_size = 64;
    let lowering = |wave| Lowering::Compute {
        local_size: [64, 1, 1],
        lds_bytes: 0,
        wave,
    };
    let native = WaveLowering::Native { subgroup: 64 };
    let mut cache = ModuleCache::new();
    let first = cache
        .module(&mem, mapping, range, &wave64, lowering(native))
        .unwrap();
    assert_eq!(first.module.interface().wave_lowering, Some(native));
    // The same code and options paired on 32-lane subgroups are another
    // variant, with its own host shape.
    let paired = cache
        .module(
            &mem,
            mapping,
            range,
            &wave64,
            lowering(WaveLowering::Paired),
        )
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &paired));
    let interface = paired.module.interface();
    assert_eq!(interface.wave_lowering, Some(WaveLowering::Paired));
    assert_eq!(interface.host_local_size, [32, 1, 1]);
    assert_eq!(first.module.interface().host_local_size, [64, 1, 1]);
    assert_ne!(first.module.words(), paired.module.words());
    // Lowerings the emitter doesn't implement (or that don't fit the wave)
    // fail; neither module is returned for them, and nothing is retained.
    for other in [
        WaveLowering::Native { subgroup: 32 },
        WaveLowering::QuadWave,
        WaveLowering::LaneWave,
    ] {
        assert_eq!(
            cache
                .module(&mem, mapping, range, &wave64, lowering(other))
                .unwrap_err(),
            Error::Emit(spirv::Error::WaveLowering(other)),
        );
    }
    assert_eq!(cache.len(), 2);
    let again = cache
        .module(&mem, mapping, range, &wave64, lowering(native))
        .unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    let paired_again = cache
        .module(
            &mem,
            mapping,
            range,
            &wave64,
            lowering(WaveLowering::Paired),
        )
        .unwrap();
    assert!(Arc::ptr_eq(&paired, &paired_again));
    assert_eq!(cache.statistics(), stats(2, 0, 2, 0));
    // Wave32 options with the wave32 lowering are a separate variant.
    let narrow = cache
        .module(
            &mem,
            mapping,
            range,
            &options(),
            lowering(WaveLowering::Native { subgroup: 32 }),
        )
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &narrow));
    assert_eq!(
        narrow.module.interface().wave_lowering,
        Some(WaveLowering::Native { subgroup: 32 })
    );
    // Wave32 code is never paired.
    assert_eq!(
        cache
            .module(
                &mem,
                mapping,
                range,
                &options(),
                lowering(WaveLowering::Paired)
            )
            .unwrap_err(),
        Error::Emit(spirv::Error::WaveLowering(WaveLowering::Paired)),
    );
    assert_eq!(cache.len(), 3);
}

#[test]
fn wave_shared_vgprs_are_refused_before_any_module_exists() {
    let code = program(7);
    let (mem, mapping) = fixture(&code);
    let range = mapping.range();
    let mut cache = ModuleCache::new();
    let cases = [
        (64, Some(1), "1 wave-shared VGPR blocks in wave64"),
        (64, Some(15), "15 wave-shared VGPR blocks in wave64"),
        (32, Some(1), "1 wave-shared VGPR blocks in wave32"),
        // Unknown is refused, never taken as 0.
        (32, None, "unknown wave-shared VGPR count"),
        (64, None, "unknown wave-shared VGPR count"),
    ];
    for (wave, blocks, expected) in cases {
        let mut shared = options();
        shared.wave_size = wave;
        shared.shared_vgpr_blocks = blocks;
        let error = cache
            .module(
                &mem,
                mapping,
                range,
                &shared,
                Lowering::Compute {
                    local_size: [64, 1, 1],
                    lds_bytes: 0,
                    wave: WaveLowering::Native { subgroup: wave },
                },
            )
            .unwrap_err();
        assert!(
            matches!(
                &error,
                Error::Memory(memory::Error::Translate(
                    nw_shader::translate::TranslateError::Unsupported { opcode, reason, .. }
                )) if opcode == "SHARED_VGPR_CNT" && reason == expected
            ),
            "{error:?}"
        );
    }
    assert!(cache.is_empty());
    // A known zero compiles.
    let mut zero = options();
    zero.shared_vgpr_blocks = Some(0);
    assert!(cache.module(&mem, mapping, range, &zero, LOCAL).is_ok());
}

#[test]
fn code_writes_and_remaps_revalidate_or_recompile() {
    let code = program(7);
    let (mem, mapping) = fixture(&code);
    let range = mapping.range();
    let mut cache = ModuleCache::new();
    let first = cache
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    let mut ieee = options();
    ieee.float_mode.ieee = true;
    cache.module(&mem, mapping, range, &ieee, LOCAL).unwrap();
    // Rewriting the same bytes makes the snapshot stale, not the module.
    mem.write_exact(GuestVa(CODE), &bytes(&code)).unwrap();
    let same = cache
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    assert!(Arc::ptr_eq(&first, &same));
    assert_eq!(cache.statistics(), stats(0, 1, 2, 0));
    // A remap of the same backing at the same address: the new mapping's
    // bytes are unchanged.
    let backing = Snapshot::capture(&mem, mapping, range)
        .unwrap()
        .identity()
        .backing;
    mem.unmap(mapping).unwrap();
    let mapping = mem.map(range, backing, 0, Protection::ReadWrite).unwrap();
    let remapped = cache
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    assert!(Arc::ptr_eq(&first, &remapped));
    assert_eq!(cache.statistics(), stats(0, 2, 2, 0));
    // New code at the address evicts both variants and compiles.
    let changed = program(9);
    mem.write_exact(GuestVa(CODE), &bytes(&changed)).unwrap();
    let new = cache
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &new));
    assert_ne!(first.module.words(), new.module.words());
    assert_eq!(cache.statistics(), stats(0, 2, 3, 2));
    assert_eq!(cache.len(), 1);
    // The old code again is a new compilation, of the old module's words.
    mem.write_exact(GuestVa(CODE), &bytes(&code)).unwrap();
    let back = cache
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    assert_eq!(back.module.words(), first.module.words());
    assert_eq!(cache.statistics(), stats(0, 2, 4, 3));
}

/// Descriptors reach a module only through its control binding. New
/// descriptor words in the code's backing, written through an alias
/// mapping, make the code snapshot stale; its unchanged bytes revalidate the
/// module, and the new words materialize new bindings for it.
#[test]
fn descriptor_changes_rebind_without_recompiling() {
    let code = program(7);
    let code_bytes = code.len() as u64 * 4;
    let size = code_bytes + 64;
    let mem = Memory::new(size as usize);
    let backing = mem.allocate(size as usize).unwrap();
    let whole = ByteRange::new(GuestVa(CODE), size).unwrap();
    let mapping = mem.map(whole, backing, 0, Protection::ReadWrite).unwrap();
    mem.write_exact(GuestVa(CODE), &bytes(&code)).unwrap();
    let range = ByteRange::new(GuestVa(CODE), code_bytes).unwrap();
    let alias_range = ByteRange::new(GuestVa(0x8000), size).unwrap();
    let alias = mem
        .map(alias_range, backing, 0, Protection::ReadWrite)
        .unwrap();
    let table = |base: u64| GuestVa(base + code_bytes);
    let descriptor = |base: u64| raw_buffer_descriptor(base, 128);
    let mut cache = ModuleCache::new();
    let lowered = cache
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    for (k, base) in [0x2_0000_0000u64, 0x3_0000_0000].into_iter().enumerate() {
        mem.write_exact(table(0x8000), &bytes(&descriptor(base)))
            .unwrap();
        let again = cache
            .module(&mem, mapping, range, &options(), LOCAL)
            .unwrap();
        assert!(Arc::ptr_eq(&lowered, &again));
        assert_eq!(cache.statistics(), stats(0, k as u64 + 1, 1, 0));
        // The module's plan resolves the new descriptor from user data.
        let source = Snapshot::capture(&mem, mapping, whole).unwrap();
        let mut user = vec![0; 4];
        user.extend(descriptor(base));
        let resolved = memory::materialize(&lowered.plan, &user, &source).unwrap();
        assert_eq!(resolved.0.buffers[0].as_slice(), descriptor(base));
    }
    let _ = alias;
}

/// A mapping that no longer covers the code is never a hit, even while the
/// cached snapshot is current through the live one.
#[test]
fn a_stale_mapping_argument_is_not_a_hit() {
    let code = program(7);
    let (mem, mapping) = fixture(&code);
    let range = mapping.range();
    let mut cache = ModuleCache::new();
    cache
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    let backing = Snapshot::capture(&mem, mapping, range)
        .unwrap()
        .identity()
        .backing;
    mem.unmap(mapping).unwrap();
    let live = mem.map(range, backing, 0, Protection::ReadWrite).unwrap();
    cache.module(&mem, live, range, &options(), LOCAL).unwrap();
    assert!(
        cache
            .module(&mem, mapping, range, &options(), LOCAL)
            .is_err()
    );
    assert_eq!(cache.statistics(), stats(0, 1, 1, 0));
}

/// Failed compilations leave nothing cached, and options whose user data
/// is not in s0 onwards are rejected.
#[test]
fn errors_cache_nothing() {
    let code = program(7);
    let (mem, mapping) = fixture(&code);
    let range = mapping.range();
    let mut cache = ModuleCache::new();
    // A compute function lowered as a vertex module.
    assert_eq!(
        cache
            .module(&mem, mapping, range, &options(), Lowering::Vertex)
            .err(),
        Some(Error::Emit(spirv::Error::Stage(Stage::Compute)))
    );
    let mut moved = options();
    moved.sgprs[0].0 = 9;
    assert_eq!(
        cache.module(&mem, mapping, range, &moved, LOCAL).err(),
        Some(Error::UserDataLayout)
    );
    assert!(cache.is_empty());
    assert_eq!(cache.statistics(), stats(0, 0, 0, 0));
}

#[test]
fn sparse_or_overridden_user_data_is_rejected() {
    let (mem, mapping) = fixture(&program(7));
    let mut cases = Vec::new();
    let mut hole = options();
    hole.sgprs.remove(0);
    cases.push(hole);
    let mut constant = options();
    constant.sgprs[0].1 = InputValue::Const(0);
    cases.push(constant);
    let mut duplicate = options();
    duplicate.sgprs.push((0, InputValue::Const(0)));
    cases.push(duplicate);
    for opts in cases {
        assert_eq!(
            ModuleCache::new()
                .module(&mem, mapping, mapping.range(), &opts, LOCAL)
                .err(),
            Some(Error::UserDataLayout)
        );
    }
}

#[test]
fn vcc_is_reserved_in_the_module_entry_layout() {
    let (mem, mapping) = fixture(&program(7));
    let range = mapping.range();
    let mut cache = ModuleCache::new();
    let mut options = TranslateOptions::with_user_data(32, Stage::Compute, 106);
    options.strict_mode_writes = true;
    cache.module(&mem, mapping, range, &options, LOCAL).unwrap();
    for (register, value) in [
        (106, InputValue::UserData(106)),
        (106, InputValue::Const(1)),
        (107, InputValue::Const(1)),
    ] {
        options.sgprs.push((register, value));
        assert_eq!(
            cache.module(&mem, mapping, range, &options, LOCAL).err(),
            Some(Error::UserDataLayout)
        );
        options.sgprs.pop();
    }
}

#[test]
fn partial_entry_exec_cannot_prune_resource_branches() {
    let mut code = vec![
        vop1(OP_V_MOV_B32, 1, inline_u32(7)),
        sopc(0x06, nw_shader::EXEC_LO, inline_neg(1)), // s_cmp_eq_u32 exec_lo, -1
        branch(SOPP_CBRANCH_SCC1, 3),
    ];
    code.extend(mubuf(
        OP_BUFFER_STORE_DWORD,
        1,
        0,
        0,
        inline_u32(0),
        0,
        false,
        false,
        false,
    ));
    code.push(branch(SOPP_BRANCH, 2));
    code.extend(mubuf(
        OP_BUFFER_STORE_DWORD,
        1,
        0,
        1,
        inline_u32(0),
        0,
        false,
        false,
        false,
    ));
    code.push(S_ENDPGM);
    let (mem, mapping) = fixture(&code);
    let range = mapping.range();
    let lowering = Lowering::Compute {
        local_size: [1, 1, 1],
        lds_bytes: 0,
        wave: WaveLowering::Native { subgroup: 32 },
    };
    // A one-thread group has a partial wave: options for full waves are
    // refused, rather than running the absent lanes.
    let mut cache = ModuleCache::new();
    assert_eq!(
        cache
            .module(&mem, mapping, range, &options(), lowering)
            .err(),
        Some(Error::Emit(spirv::Error::PartialWave { threads: 1 }))
    );
    let mut options = options();
    options.initial_exec = InitialExec::compute(32, 1);
    assert_eq!(options.initial_exec, InitialExec::Present);
    let lowered = cache
        .module(&mem, mapping, range, &options, lowering)
        .unwrap();
    let source = Snapshot::capture(&mem, mapping, range).unwrap();
    let left = raw_buffer_descriptor(0x2_0000_0000, 4);
    let right = raw_buffer_descriptor(0x3_0000_0000, 4);
    let (resolved, _) =
        memory::materialize(&lowered.plan, &[left, right].concat(), &source).unwrap();

    // The full-wave path may write right. A partial wave takes the left arm,
    // so the host cannot bind a zero descriptor there based on entry EXEC.
    assert_eq!(resolved.buffers[0].as_slice(), left);
    assert_eq!(resolved.buffers[1].as_slice(), right);
}

#[test]
fn entry_exec_cannot_supply_a_buffer_base() {
    let mut code = vec![
        s_mov_b32(4, nw_shader::EXEC_LO),
        vop1(OP_V_MOV_B32, 1, inline_u32(7)),
    ];
    code.extend(store(1));
    code.push(S_ENDPGM);
    let (mem, mapping) = fixture(&code);
    let err = ModuleCache::new().module(&mem, mapping, mapping.range(), &options(), LOCAL);
    assert!(matches!(
        err,
        Err(Error::Emit(spirv::Error::Unplanned { pc: 8 }))
    ));
}

#[test]
fn capacity_bounds_retention_without_changing_results() {
    let (mem, mapping) = fixture(&program(7));
    let range = mapping.range();
    let mut cache = ModuleCache::with_capacity(1);
    let first = cache
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    let mut other = options();
    other.float_mode.ieee = true;
    for attempts in [1, 10, 100] {
        for _ in 0..attempts {
            let a = cache.module(&mem, mapping, range, &other, LOCAL).unwrap();
            let b = cache.module(&mem, mapping, range, &other, LOCAL).unwrap();
            assert!(!Arc::ptr_eq(&a, &b));
            assert_eq!(a.module.words(), b.module.words());
            assert_eq!(cache.len(), 1);
        }
        let hit = cache
            .module(&mem, mapping, range, &options(), LOCAL)
            .unwrap();
        assert!(Arc::ptr_eq(&first, &hit));
    }
    // Errors at an existing address must preserve its good variants.
    assert!(
        cache
            .module(&mem, mapping, range, &options(), Lowering::Vertex)
            .is_err()
    );
    let hit = cache
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    assert!(Arc::ptr_eq(&first, &hit));
    cache.clear();
    assert!(cache.is_empty());
    let replaced = cache
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &replaced));
    assert_eq!(first.module.words(), replaced.module.words());
    let mut disabled = ModuleCache::with_capacity(0);
    let uncached = disabled
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    assert_eq!(uncached.module.words(), first.module.words());
    assert!(disabled.is_empty());
}

/// Another range at the same address is other code: never a hit of the
/// first, which it replaces.
#[test]
fn a_different_range_at_the_address_is_new_code() {
    let mut code = program(7);
    let short = code.len() as u64 * 4;
    code.extend(program(9));
    let (mem, mapping) = fixture(&code);
    let mut cache = ModuleCache::new();
    let head = ByteRange::new(GuestVa(CODE), short).unwrap();
    cache
        .module(&mem, mapping, head, &options(), LOCAL)
        .unwrap();
    cache
        .module(&mem, mapping, mapping.range(), &options(), LOCAL)
        .unwrap();
    assert_eq!(cache.statistics(), stats(0, 0, 2, 1));
    assert_eq!(cache.len(), 1);
}
