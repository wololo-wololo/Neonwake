// SPDX-License-Identifier: GPL-2.0-only

//! The module cache reuses a lowered module exactly while its code is
//! unchanged: code writes and remaps are revalidated against the bytes, and
//! changed code evicts and recompiles. Descriptors are not part of a module.

use nw_memory::{ByteRange, GuestVa, Mapping, Memory, Protection};
use nw_shader::{
    memory::{self, Snapshot},
    module_cache::{Error, Lowering, ModuleCache, ModuleCacheStatistics, Served},
    spirv,
    ssa::Stage,
    testing::{asm::*, int_programs::store, raw_buffer_descriptor},
    translate::{FloatMode, InputValue, TranslateOptions},
};
use std::sync::Arc;
use std::time::Duration;

const CODE: u64 = 0x1000;
const LOCAL: Lowering = Lowering::Compute {
    local_size: [32, 1, 1],
    lds_bytes: 0,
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
    };
    let lowered = ModuleCache::new()
        .module(&mem, mapping, range, &options(), lowering)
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
