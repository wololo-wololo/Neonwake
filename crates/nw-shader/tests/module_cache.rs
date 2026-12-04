// SPDX-License-Identifier: GPL-2.0-only

//! The module cache reuses a lowered module exactly while its code is
//! unchanged: code writes and remaps are revalidated against the bytes, and
//! changed code evicts and recompiles. Descriptors are not part of a module.

use nw_gpu::ngg::{
    ExportFormat, InputPrimitive, NggModule, NggRegister, NggRegisters, NggStage, OutputPrimitive,
    Passthrough, PolygonMode, PolygonType, ProvokingVertex, SubgroupLimits, VertexTransform,
    WaveSize,
};
use nw_memory::{ByteRange, GuestVa, Mapping, Memory, Protection};
use nw_shader::{
    memory::{self, Snapshot},
    mesh::MeshLowering,
    module_cache::{
        Error, Lowering, ModuleCache, ModuleCacheStatistics, Served, check_mesh_lowering,
    },
    spirv,
    ssa::Stage,
    testing::{asm::*, int_programs::store, raw_buffer_descriptor},
    translate::{FloatMode, InitialExec, InputValue, TranslateOptions},
    wave::WaveLowering,
};
use std::sync::Arc;
use std::time::Duration;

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

/// A wave64 NGG stage as Mesa programs one, decoded by `nw_gpu::ngg`: 8 user
/// SGPRs, the default float mode, clip-space positions in pos0.
fn ngg() -> NggStage {
    use NggRegister as R;
    let mut r = NggRegisters::default();
    for (register, value) in [
        (R::SpiShaderPgmRsrc1Gs, 7 | 0xC0 << 12 | 1 << 21 | 1 << 29),
        (R::SpiShaderPgmRsrc2Gs, 8 << 1 | 3 << 16 | 8 << 19),
        (R::SpiShaderPgmLoEs, 0x10),
        (R::SpiShaderPgmHiEs, 0),
        (R::VgtShaderStagesEn, 2 << 3 | 1 << 13),
        (R::GeCntl, 64 | 128 << 9),
        (R::GeNggSubgrpCntl, 1),
        (R::GeMaxOutputPerSubgroup, 128),
        (R::VgtGsOnchipCntl, 128 | 64 << 11 | 64 << 22),
        (R::VgtPrimitiveType, 4),
        (R::VgtGsOutPrimType, 2),
        (R::VgtPrimitiveidEn, 0),
        (R::PaClVteCntl, 0x3F | 1 << 10),
        (R::PaSuScModeCntl, 0),
        (R::PaScModeCntl0, 0),
        (R::PaClVsOutCntl, 0),
        (R::PaClNggCntl, 0),
        (R::SpiVsOutConfig, 1 << 1),
        (R::SpiShaderPosFormat, 4),
        (R::SpiShaderIdxFormat, 1),
    ] {
        r.set(register, value);
    }
    NggStage::decode(&r).unwrap()
}

/// The NGG translation of `module` in `wave` lanes.
fn geometry(module: &NggModule, wave: u32) -> TranslateOptions {
    let mut options = TranslateOptions::ngg(module);
    options.wave_size = wave;
    options
}

/// Native wave32 for a wave64 stage: a lowering the policy and launch
/// checks run before refusing.
const REFUSED: MeshLowering = MeshLowering {
    wave: WaveLowering::Native { subgroup: 32 },
    waves: 1,
};

/// What a request that passes every check but the lowering fails with.
const REFUSED_ERROR: Error = Error::MeshLowering(WaveLowering::Native { subgroup: 32 });

/// The error of a mesh request for `module` with `options`, lowered
/// [`REFUSED`]: a request that passes every other check fails with
/// [`REFUSED_ERROR`].
fn mesh_error(options: &TranslateOptions, module: NggModule) -> Option<Error> {
    let code = program(7);
    let (mem, mapping) = fixture(&code);
    let mut cache = ModuleCache::new();
    let error = cache
        .module(
            &mem,
            mapping,
            mapping.range(),
            options,
            Lowering::Mesh {
                ngg: module,
                mesh: REFUSED,
            },
        )
        .err();
    // A refused request caches nothing.
    assert!(cache.is_empty());
    assert_eq!(cache.statistics(), stats(0, 0, 0, 0));
    error
}

/// A mesh request must match the stage's translation and launch, then its
/// lowering is checked: only Native wave64 and Paired with 1..=4 waves are
/// implemented.
#[test]
fn mesh_requests_are_checked_and_refused() {
    let module = ngg().module;
    assert_eq!(
        mesh_error(&TranslateOptions::compute(64, 8), module),
        Some(Error::NggStage(Stage::Compute))
    );
    assert_eq!(
        mesh_error(&geometry(&module, 32), module),
        Some(Error::NggWaveSize {
            options: 32,
            registers: 64
        })
    );
    // RSRC1_GS float controls must be the translation's.
    let registers = FloatMode::default();
    for options in [
        FloatMode {
            mode: 0xF0,
            ..registers
        },
        FloatMode {
            dx10_clamp: false,
            ..registers
        },
        FloatMode {
            ieee: true,
            ..registers
        },
        FloatMode {
            fp16_overflow: true,
            ..registers
        },
    ] {
        let mut request = geometry(&module, 64);
        request.float_mode = options;
        assert_eq!(
            mesh_error(&request, module),
            Some(Error::NggFloatMode { options, registers })
        );
    }
    let mut float = module;
    float.float.ieee = true;
    let request = geometry(&float, 64);
    assert!(request.float_mode.ieee);
    assert_eq!(mesh_error(&request, float), Some(REFUSED_ERROR));
    // At most the user SGPRs RSRC2_GS loads.
    assert_eq!(
        mesh_error(
            &TranslateOptions::with_user_data(64, Stage::Geometry, 9),
            module
        ),
        Some(Error::NggUserData {
            options: 9,
            registers: 8
        })
    );
    // Anything but the NGG launch registers.
    for user in [0, 8] {
        assert_eq!(
            mesh_error(
                &TranslateOptions::with_user_data(64, Stage::Geometry, user),
                module
            ),
            Some(Error::NggLaunch)
        );
    }
    let launch = geometry(&module, 64);
    let mut changes = vec![launch.clone(); 4];
    changes[0].sgprs.pop();
    changes[1].vgprs.pop();
    changes[2].sgprs.swap(0, 1);
    changes[3].initial_exec = InitialExec::All;
    for options in changes {
        assert_ne!(options, launch);
        assert_eq!(mesh_error(&options, module), Some(Error::NggLaunch));
    }
    assert_eq!(mesh_error(&launch, module), Some(REFUSED_ERROR));
    // Only Native with the stage's wave size or Paired, and 1..=4 waves
    // of 64.
    let native = |subgroup, waves| MeshLowering {
        wave: WaveLowering::Native { subgroup },
        waves,
    };
    let paired = |waves| MeshLowering {
        wave: WaveLowering::Paired,
        waves,
    };
    let other = |wave| MeshLowering { wave, waves: 1 };
    for (mesh, error) in [
        (
            native(32, 1),
            Error::MeshLowering(WaveLowering::Native { subgroup: 32 }),
        ),
        (
            other(WaveLowering::LaneWave),
            Error::MeshLowering(WaveLowering::LaneWave),
        ),
        (
            other(WaveLowering::QuadWave),
            Error::MeshLowering(WaveLowering::QuadWave),
        ),
        (native(64, 0), Error::MeshWaves(0)),
        (native(64, 5), Error::MeshWaves(5)),
        (paired(0), Error::MeshWaves(0)),
        (paired(5), Error::MeshWaves(5)),
    ] {
        assert_eq!(check_mesh_lowering(&module, mesh), Err(error), "{mesh:?}");
    }
    for waves in 1..=4 {
        assert!(check_mesh_lowering(&module, native(64, waves)).is_ok());
        assert!(check_mesh_lowering(&module, paired(waves)).is_ok());
    }
    // Paired pairs the lanes of a wave64 stage only.
    let mut wave32 = module;
    wave32.wave = WaveSize::Wave32;
    assert_eq!(
        check_mesh_lowering(&wave32, paired(1)),
        Err(Error::MeshLowering(WaveLowering::Paired))
    );
    assert!(check_mesh_lowering(&wave32, native(32, 1)).is_ok());
    // No mesh shape for what check_mesh refuses by output type.
    for (output, field, value) in [
        (OutputPrimitive::PointList, "PA_SU_POINT_SIZE", 0),
        (OutputPrimitive::RectList, "OUTPRIM_TYPE", 3),
    ] {
        let mut other = module;
        other.output = output;
        assert_eq!(
            check_mesh_lowering(&other, native(64, 1)),
            Err(Error::MeshPolicy { field, value })
        );
    }
}

/// The mesh lowering's v1 policy rejects each unsupported decoded field by
/// name; the supported alternatives pass.
#[test]
fn mesh_policy_rejections_name_their_field() {
    let base = ngg().module;
    let rejected = |change: &dyn Fn(&mut NggModule), field, value| {
        let mut module = base;
        change(&mut module);
        assert_eq!(
            mesh_error(&geometry(&module, 64), module),
            Some(Error::MeshPolicy { field, value }),
            "{field}"
        );
    };
    rejected(&|m| m.fast_launch = true, "GS_FAST_LAUNCH", 1);
    rejected(&|m| m.wave = WaveSize::Wave32, "GS_W32_EN", 1);
    rejected(&|m| m.output = OutputPrimitive::RectList, "OUTPRIM_TYPE", 3);
    rejected(
        &|m| m.output = OutputPrimitive::PointList,
        "PA_SU_POINT_SIZE",
        0,
    );
    rejected(
        &|m| {
            m.polygon_mode = PolygonMode::Dual {
                front: PolygonType::Lines,
                back: PolygonType::Triangles,
            }
        },
        "POLY_MODE",
        1,
    );
    rejected(&|m| m.line_stipple = true, "LINE_STIPPLE_ENABLE", 1);
    rejected(&|m| m.exports.primitive_params = 2, "PRIM_EXPORT_COUNT", 2);
    rejected(&|m| m.exports.half_pack = true, "VS_HALF_PACK", 1);
    for (format, value) in [
        (ExportFormat::None, 0),
        (ExportFormat::TwoComponents, 2),
        (ExportFormat::FourCompressed, 3),
        (ExportFormat::FourComponents, 4),
    ] {
        rejected(&|m| m.exports.index = format, "IDX0_EXPORT_FORMAT", value);
    }
    for (format, value) in [
        (ExportFormat::OneComponent, 1),
        (ExportFormat::TwoComponents, 2),
        (ExportFormat::FourCompressed, 3),
    ] {
        rejected(
            &|m| m.exports.positions[3] = format,
            "POS_EXPORT_FORMAT",
            value,
        );
    }
    rejected(
        &|m| m.outputs.render_target_index = true,
        "USE_VTX_RENDER_TARGET_INDX",
        1,
    );
    rejected(
        &|m| m.outputs.viewport_index = true,
        "USE_VTX_VIEWPORT_INDX",
        1,
    );
    rejected(&|m| m.outputs.edge_flag = true, "USE_VTX_EDGE_FLAG", 1);
    rejected(&|m| m.outputs.vrs_rate = true, "USE_VTX_VRS_RATE", 1);
    rejected(&|m| m.outputs.line_width = true, "USE_VTX_LINE_WIDTH", 1);
    rejected(&|m| m.transform.w0_fmt = false, "PA_CL_VTE_CNTL", 0);
    rejected(&|m| m.transform.offset[1] = false, "PA_CL_VTE_CNTL", 0);
    // Slice 1: clip-space pos0 and parameters only.
    rejected(
        &|m| {
            m.transform = VertexTransform {
                scale: [false; 3],
                offset: [false; 3],
                xy_fmt: true,
                z_fmt: true,
                w0_fmt: false,
            }
        },
        "PA_CL_VTE_CNTL",
        0x300,
    );
    rejected(
        &|m| m.exports.positions[0] = ExportFormat::None,
        "POS0_EXPORT_FORMAT",
        0,
    );
    for (k, field) in [
        "POS1_EXPORT_FORMAT",
        "POS2_EXPORT_FORMAT",
        "POS3_EXPORT_FORMAT",
        "POS4_EXPORT_FORMAT",
    ]
    .into_iter()
    .enumerate()
    {
        rejected(
            &|m| m.exports.positions[k + 1] = ExportFormat::FourComponents,
            field,
            4,
        );
    }
    rejected(&|m| m.outputs.clip_distances = 0x81, "CLIP_DIST_ENA", 0x81);
    rejected(&|m| m.outputs.cull_distances = 2, "CULL_DIST_ENA", 2);
    rejected(&|m| m.outputs.point_size = true, "USE_VTX_POINT_SIZE", 1);
    rejected(&|m| m.outputs.kill_flag = true, "USE_VTX_KILL_FLAG", 1);
    rejected(&|m| m.outputs.misc_vector = true, "VS_OUT_MISC_VEC_ENA", 1);
    rejected(
        &|m| m.outputs.clip_cull_vectors[0] = true,
        "VS_OUT_CCDIST0_VEC_ENA",
        1,
    );
    rejected(
        &|m| m.outputs.clip_cull_vectors[1] = true,
        "VS_OUT_CCDIST1_VEC_ENA",
        1,
    );

    let accepted = |change: &dyn Fn(&mut NggModule)| {
        let mut module = base;
        change(&mut module);
        assert_eq!(
            mesh_error(&geometry(&module, 64), module),
            Some(REFUSED_ERROR)
        );
    };
    accepted(&|_| {});
    accepted(&|m| m.provoking = ProvokingVertex::Last);
    accepted(&|m| m.output = OutputPrimitive::LineStrip);
    accepted(&|m| m.passthrough = Passthrough::NoMessage);
    accepted(&|m| m.passthrough = Passthrough::On);
    accepted(&|m| m.exports.param_count_minus_one = 7);
    accepted(&|m| m.exports.no_param_export = true);
}

/// The cache keys mesh variants on the module part of the stage and the
/// mesh lowering only: what the subgroup former consumes can't split
/// variants, and every module field, the wave lowering and the waves per
/// subgroup (which fix the host subgroup size, the local size, the output
/// limits and T_max) can.
#[test]
fn the_mesh_key_is_the_module_part_of_the_stage() {
    let base = ngg();
    let native = MeshLowering {
        wave: WaveLowering::Native { subgroup: 64 },
        waves: 2,
    };
    let key = |stage: NggStage| Lowering::Mesh {
        ngg: stage.module,
        mesh: native,
    };
    // Former and draw fields: the same key.
    let former = [
        NggStage {
            program: 0x2000,
            ..base
        },
        NggStage { vgprs: 64, ..base },
        NggStage {
            limits: SubgroupLimits {
                vertices: 96,
                primitives: 32,
                group_primitives: 32,
                break_at_instance_end: true,
                ..base.limits
            },
            ..base
        },
        NggStage {
            input: InputPrimitive::TriStrip,
            ..base
        },
        NggStage {
            primitive_id_no_reset: true,
            ..base
        },
        NggStage {
            vertex_reuse_off: true,
            vertex_reuse_depth: 14,
            ..base
        },
    ];
    for stage in former {
        assert_ne!(stage, base);
        assert_eq!(key(stage), key(base));
    }
    // Each module field: a distinct key.
    let changes: [&dyn Fn(&mut NggModule); 19] = [
        &|m| m.wave = WaveSize::Wave32,
        &|m| m.fast_launch = true,
        &|m| m.passthrough = Passthrough::On,
        &|m| m.lds_bytes += 512,
        &|m| m.user_sgprs += 1,
        &|m| m.es_vgpr_components = 0,
        &|m| m.gs_vgpr_components = 2,
        &|m| m.float.mode = 0xF0,
        &|m| m.output = OutputPrimitive::LineStrip,
        &|m| m.provoking = ProvokingVertex::Last,
        &|m| m.provoking_reuse_disabled = true,
        &|m| m.primitive_id = true,
        &|m| m.index_buffer_edge_flags = true,
        &|m| m.outputs.clip_distances = 1,
        &|m| m.exports.param_count_minus_one = 0,
        &|m| m.exports.index = ExportFormat::TwoComponents,
        &|m| m.transform.w0_fmt = false,
        &|m| {
            m.polygon_mode = PolygonMode::Dual {
                front: PolygonType::Points,
                back: PolygonType::Points,
            }
        },
        &|m| m.line_stipple = true,
    ];
    let mut keys = vec![key(base)];
    for change in changes {
        let mut stage = base;
        change(&mut stage.module);
        keys.push(key(stage));
    }
    for mesh in [
        MeshLowering { waves: 1, ..native },
        MeshLowering { waves: 4, ..native },
        MeshLowering {
            wave: WaveLowering::Paired,
            ..native
        },
        MeshLowering {
            wave: WaveLowering::Native { subgroup: 32 },
            ..native
        },
    ] {
        keys.push(Lowering::Mesh {
            ngg: base.module,
            mesh,
        });
    }
    keys.extend([LOCAL, Lowering::Vertex, Lowering::Pixel]);
    for (i, a) in keys.iter().enumerate() {
        for (j, b) in keys.iter().enumerate() {
            assert_eq!(a == b, i == j, "{a:?} {b:?}");
        }
    }
}

/// A mesh request compiles through the cache, keyed by its lowering and
/// waves: the same request hits, another wave count or lowering is another
/// variant of the same code.
#[test]
fn mesh_requests_compile_and_are_cached_per_lowering() {
    use nw_shader::testing::ngg;
    let module = ngg::module(
        OutputPrimitive::TriStrip,
        ProvokingVertex::First,
        Passthrough::Off,
    );
    let code = ngg::program(false);
    let (mem, mapping) = fixture(&code);
    let mut options = TranslateOptions::ngg(&module);
    options.strict_mode_writes = true;
    let mut cache = ModuleCache::new();
    let request_as = |cache: &mut ModuleCache, wave, waves| {
        cache
            .module(
                &mem,
                mapping,
                mapping.range(),
                &options,
                Lowering::Mesh {
                    ngg: module,
                    mesh: MeshLowering { wave, waves },
                },
            )
            .unwrap()
    };
    let request = |cache: &mut ModuleCache, waves| {
        request_as(cache, WaveLowering::Native { subgroup: 64 }, waves)
    };
    let two = request(&mut cache, 2);
    let interface = two.module.interface();
    assert_eq!(interface.stage, Stage::Geometry);
    // The guest workgroup is T_max threads; the host one W x waves.
    assert_eq!(interface.local_size, [128, 1, 1]);
    assert_eq!(
        interface.mesh_requirements().unwrap().local_size,
        [64, 2, 1]
    );
    assert_eq!(interface.mesh.unwrap().max_threads, 128);
    // User data from s8: ten words.
    assert_eq!(interface.user_data_words, 10);
    assert!(Arc::ptr_eq(&two, &request(&mut cache, 2)));
    let four = request(&mut cache, 4);
    assert!(!Arc::ptr_eq(&two, &four));
    let requirements = four.module.interface().mesh_requirements().unwrap();
    assert_eq!(requirements.local_size, [64, 4, 1]);
    assert_eq!(cache.statistics(), stats(1, 0, 2, 0));
    // Paired: the same guest workgroup and T_max on [32, waves, 1].
    let paired = request_as(&mut cache, WaveLowering::Paired, 2);
    let interface = paired.module.interface();
    assert_eq!(interface.local_size, [128, 1, 1]);
    assert_eq!(interface.wave_lowering, Some(WaveLowering::Paired));
    let requirements = interface.mesh_requirements().unwrap();
    assert_eq!(requirements.local_size, [32, 2, 1]);
    assert_eq!(requirements.subgroup_size, Some(32));
    assert_eq!(interface.mesh.unwrap().max_threads, 128);
    assert!(!Arc::ptr_eq(&two, &paired));
    assert!(Arc::ptr_eq(
        &paired,
        &request_as(&mut cache, WaveLowering::Paired, 2)
    ));
    // One more miss for the Paired variant, one more hit for its repeat.
    assert_eq!(cache.statistics(), stats(2, 0, 3, 0));
}

#[test]
fn mesh_user_data_index_cannot_wrap_the_register_bound() {
    let mut request = geometry(&ngg().module, 64);
    request.sgprs = vec![(8, InputValue::UserData(u32::MAX))];
    assert!(matches!(
        nw_shader::module_cache::check_mesh(&request, &ngg().module),
        Err(Error::NggUserData { .. })
    ));
}

/// A cold lookup compiles and measures each stage, with the sizes the
/// compiler itself reports; a warm hit measures no capture and no stage; a
/// revalidation captures again and compiles nothing.
#[test]
fn measured_lookups_report_cold_and_warm_stages() {
    let code = program(7);
    let (mem, mapping) = fixture(&code);
    let range = mapping.range();
    let mut cache = ModuleCache::new();
    let (cold, measured) = cache
        .module_measured(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    assert_eq!(measured.served, Served::Compiled);
    let stages = measured.stages.unwrap();
    // The same compilation through the unmeasured boundary.
    let source = Snapshot::capture(&mem, mapping, range).unwrap();
    let compiled = memory::compile(source, &options()).unwrap();
    let statistics = &compiled.compiled.stats;
    // v_mov_b32, buffer_store_dword and s_endpgm.
    assert_eq!(stages.guest_instructions, 3);
    assert_eq!(stages.ir_blocks_before_opt, statistics.ir_blocks);
    assert_eq!(stages.ir_blocks, compiled.compiled.function.order.len());
    assert_eq!(
        stages.ir_instructions_before_opt,
        statistics.instructions_before_opt
    );
    assert_eq!(stages.ir_instructions, statistics.instructions);
    assert_eq!(stages.spirv_words, cold.module.words().len());
    assert!(stages.spirv_words > 5, "a header and more");
    // IR building and planning each start a large-stack thread.
    assert!(stages.ir > Duration::ZERO && stages.plan > Duration::ZERO);
    // The compiler's phases run inside the IR stage's thread.
    assert!(Duration::ZERO < stages.phases && stages.phases <= stages.ir);
    let parts = measured.capture + stages.decode + stages.ir + stages.plan + stages.emit;
    assert!(parts <= measured.total, "{measured:?}");

    let (warm, measured) = cache
        .module_measured(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    assert!(Arc::ptr_eq(&cold, &warm));
    assert_eq!(measured.served, Served::Hit);
    assert_eq!((measured.capture, measured.stages), (Duration::ZERO, None));

    mem.write_exact(GuestVa(CODE), &bytes(&code)).unwrap();
    let (same, measured) = cache
        .module_measured(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    assert!(Arc::ptr_eq(&cold, &same));
    assert_eq!(measured.served, Served::Revalidated);
    assert_eq!(measured.stages, None);
    assert!(measured.capture <= measured.total);
    // Measured and unmeasured lookups share one set of statistics.
    cache
        .module(&mem, mapping, range, &options(), LOCAL)
        .unwrap();
    assert_eq!(cache.statistics(), stats(2, 1, 1, 0));
}

/// Without retention every lookup is cold, and a failed measured lookup
/// returns only its error.
#[test]
fn unretained_and_failed_measured_lookups() {
    let code = program(7);
    let (mem, mapping) = fixture(&code);
    let range = mapping.range();
    let mut disabled = ModuleCache::with_capacity(0);
    for _ in 0..2 {
        let (_, measured) = disabled
            .module_measured(&mem, mapping, range, &options(), LOCAL)
            .unwrap();
        assert_eq!(measured.served, Served::Compiled);
        assert!(measured.stages.is_some());
    }
    assert_eq!(
        disabled
            .module_measured(&mem, mapping, range, &options(), Lowering::Vertex)
            .err(),
        Some(Error::Emit(spirv::Error::Stage(Stage::Compute)))
    );
    assert_eq!(disabled.statistics(), stats(0, 0, 2, 0));
}

/// The authored compute and graphics fixtures, compiled cold (an empty
/// cache) and looked up warm (a hit): each stage's time and size. Run with
/// `cargo test -p nw-shader --release --locked --test module_cache --
/// --ignored --nocapture compile_stage_report`.
#[test]
#[ignore = "prints a timing report"]
fn compile_stage_report() {
    use nw_shader::testing::{graphics_programs as g, int_programs};

    let mut fixtures = Vec::new();
    for wave in [32, 64] {
        for program in int_programs::all(wave) {
            let run = program.io_test(wave).run;
            let lowering = Lowering::Compute {
                local_size: [program.lanes as u32, 1, 1],
                lds_bytes: program.lds_bytes,
                wave: WaveLowering::Native { subgroup: wave },
            };
            let name = format!("{} wave{wave}", program.name);
            let options = run.options(true);
            fixtures.push((name, run.code, run.code_address, options, lowering));
        }
        for (stage, lowering) in [
            (Stage::Vertex, Lowering::Vertex),
            (Stage::Pixel, Lowering::Pixel),
        ] {
            let name = format!("graphics {stage:?} wave{wave}");
            let (code, options) = (g::code(wave, stage), g::options(wave, stage));
            fixtures.push((name, code, g::CODE_ADDRESS, options, lowering));
        }
    }
    let us = |d: Duration| d.as_secs_f64() * 1e6;
    eprintln!(
        "{:<26} {:>5} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9} {:>11} {:>11} {:>6} {:>8}",
        "fixture",
        "guest",
        "decode us",
        "ir us",
        "phases us",
        "plan us",
        "emit us",
        "cold us",
        "ir blocks",
        "ir insts",
        "words",
        "warm us"
    );
    for (name, code, address, options, lowering) in fixtures {
        let size = code.len() as u64 * 4;
        let mem = Memory::new(size as usize);
        let backing = mem.allocate(size as usize).unwrap();
        let range = ByteRange::new(GuestVa(address), size).unwrap();
        let mapping = mem.map(range, backing, 0, Protection::ReadWrite).unwrap();
        mem.write_exact(GuestVa(address), &bytes(&code)).unwrap();
        let mut cache = ModuleCache::new();
        let (_, cold) = cache
            .module_measured(&mem, mapping, range, &options, lowering)
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let (_, warm) = cache
            .module_measured(&mem, mapping, range, &options, lowering)
            .unwrap();
        assert_eq!((cold.served, warm.served), (Served::Compiled, Served::Hit));
        let s = cold.stages.unwrap();
        eprintln!(
            "{name:<26} {:>5} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>5}->{:<5} {:>5}->{:<5} {:>6} {:>8.2}",
            s.guest_instructions,
            us(s.decode),
            us(s.ir),
            us(s.phases),
            us(s.plan),
            us(s.emit),
            us(cold.total),
            s.ir_blocks_before_opt,
            s.ir_blocks,
            s.ir_instructions_before_opt,
            s.ir_instructions,
            s.spirv_words,
            us(warm.total),
        );
    }
}
