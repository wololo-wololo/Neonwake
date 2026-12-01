use nw_memory::{ByteRange, GuestVa, Mapping, Memory, Protection};
use nw_shader::{
    CodeSource,
    memory::{self, Error, Snapshot},
    testing::{IoTest, asm::*},
    translate::TranslateOptions,
};

fn range(start: u64, size: u64) -> ByteRange {
    ByteRange::new(GuestVa(start), size).unwrap()
}
fn fixture(words: &[u32]) -> (Memory, Mapping, Snapshot) {
    let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mem = Memory::new(bytes.len());
    let backing = mem.allocate(bytes.len()).unwrap();
    let mapping = mem
        .map(
            range(0x1000, bytes.len() as u64),
            backing,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    mem.lease(mapping)
        .unwrap()
        .write(GuestVa(0x1000), &bytes)
        .unwrap();
    let snapshot = Snapshot::capture(&mem, mapping, mapping.range()).unwrap();
    (mem, mapping, snapshot)
}
fn strict() -> TranslateOptions {
    let mut options = TranslateOptions::compute(32, 0);
    options.strict_mode_writes = true;
    options
}

#[test]
fn alias_writes_invalidate_without_changing_captured_code() {
    let (mem, map, old) = fixture(&[S_ENDPGM]);
    let alias = mem
        .map(
            range(0x2000, 4),
            old.identity().backing,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    assert!(old.is_current(&mem).unwrap());
    mem.lease(alias)
        .unwrap()
        .write(GuestVa(0x2000), &[0; 4])
        .unwrap();
    assert!(!old.is_current(&mem).unwrap());
    assert_eq!(old.read_u32(0x1000), Some(S_ENDPGM));
    assert_eq!(
        Snapshot::capture(&mem, map, map.range())
            .unwrap()
            .read_u32(0x1000),
        Some(0)
    );
    // Compilation is of an explicit historical snapshot, not permission to submit it.
    memory::compile(old, &strict()).unwrap();
}

#[test]
fn remap_and_permission_changes_are_revalidated() {
    let (mem, map, snapshot) = fixture(&[S_ENDPGM]);
    mem.protect(map, Protection::None).unwrap();
    assert_eq!(
        snapshot.is_current(&mem),
        Err(Error::Memory(nw_memory::Error::Permission))
    );
    assert!(matches!(
        Snapshot::capture(&mem, map, map.range()),
        Err(Error::Memory(nw_memory::Error::Permission))
    ));
    mem.unmap(map).unwrap();
    let replacement = mem
        .map(
            map.range(),
            snapshot.identity().backing,
            0,
            Protection::Read,
        )
        .unwrap();
    assert_ne!(map.generation(), replacement.generation());
    assert_eq!(
        snapshot.is_current(&mem),
        Err(Error::Memory(nw_memory::Error::StaleMapping))
    );
    assert!(Snapshot::capture(&mem, replacement, replacement.range()).is_ok());
}

#[test]
fn capture_rejects_cross_mapping_and_unaligned_ranges() {
    let (mem, map, snapshot) = fixture(&[S_ENDPGM, 123]);
    mem.map(
        range(0x1008, 8),
        snapshot.identity().backing,
        0,
        Protection::Read,
    )
    .unwrap();
    assert!(matches!(
        Snapshot::capture(&mem, map, range(0x1000, 12)),
        Err(Error::Memory(nw_memory::Error::OutOfBounds))
    ));
    assert!(matches!(
        Snapshot::capture(&mem, map, range(0x1001, 4)),
        Err(Error::InvalidRange)
    ));
    assert!(matches!(
        Snapshot::capture(&mem, map, range(0x1000, 3)),
        Err(Error::InvalidRange)
    ));
    for address in [0, 0xffc, 0x1001, 0x1008, u64::MAX] {
        assert_eq!(snapshot.read_u32(address), None);
    }
}

#[test]
fn descriptor_tables_use_captured_alias_bytes_and_fail_on_missing_reads() {
    let mut code = smem(0x02, 4, 0, 0, 0x7d); // load V# from s[0:1]
    code.extend(mubuf(
        OP_BUFFER_LOAD_DWORD,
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
    let (_, _, shader) = fixture(&code);
    let program = memory::compile(shader, &strict()).unwrap().program;
    let plan = nw_shader::resources::ShaderResourcePlan::extract(
        program,
        nw_shader::resources::ShaderStage::Compute,
        0,
        0,
        2,
        None,
        32,
    )
    .unwrap();
    let descriptor = nw_shader::testing::raw_buffer_descriptor(0x8000, 64);
    let (mem, map, old) = fixture(&descriptor);
    let user = [0x1000, 0];
    let (resolved, _) = memory::materialize(&plan, &user, &old).unwrap();
    assert_eq!(resolved.buffers[0].as_slice(), descriptor);
    let alias = mem
        .map(
            range(0x2000, 16),
            old.identity().backing,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let new_descriptor = nw_shader::testing::raw_buffer_descriptor(0x9000, 128);
    let bytes: Vec<_> = new_descriptor
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect();
    mem.lease(alias)
        .unwrap()
        .write(GuestVa(0x2000), &bytes)
        .unwrap();
    assert!(!old.is_current(&mem).unwrap());
    assert_eq!(
        memory::materialize(&plan, &user, &old).unwrap().0.buffers[0].as_slice(),
        descriptor
    );
    let fresh = Snapshot::capture(&mem, map, map.range()).unwrap();
    assert_eq!(
        memory::materialize(&plan, &user, &fresh).unwrap().0.buffers[0].as_slice(),
        new_descriptor
    );
    assert!(matches!(
        memory::materialize(&plan, &[], &old),
        Err(Error::InvalidUserData)
    ));
    let short = Snapshot::capture(&mem, map, range(0x1000, 12)).unwrap();
    assert!(matches!(
        memory::materialize(&plan, &user, &short),
        Err(Error::MissingDescriptorData)
    ));
    assert!(matches!(
        memory::materialize(&plan, &[0x3000, 0], &old),
        Err(Error::MissingDescriptorData)
    ));
}

#[test]
fn snapshot_translation_executes_divergent_loops_with_independent_expected_values() {
    let mut code = mubuf(
        OP_BUFFER_LOAD_DWORD,
        2,
        0,
        0,
        inline_u32(0),
        0,
        true,
        false,
        false,
    );
    code.push(vop1(OP_V_MOV_B32, 3, inline_u32(0)));
    code.push(sop1(0x04, 12, EXEC_LO));
    let loop_start = code.len();
    code.push(vopc(0xD1, vgpr(3), 2));
    code.push(branch(SOPP_CBRANCH_EXECZ, 2));
    code.push(vop2(0x25, 3, inline_u32(1), 3));
    code.push(branch(
        SOPP_BRANCH,
        loop_start as i32 - (code.len() as i32 + 1),
    ));
    code.push(sop1(0x04, EXEC_LO, 12));
    code.extend(mubuf(
        OP_BUFFER_STORE_DWORD,
        3,
        0,
        1,
        inline_u32(0),
        0,
        true,
        false,
        false,
    ));
    code.push(S_ENDPGM);
    let (_, _, snapshot) = fixture(&code);
    for wave in [32, 64] {
        let t = IoTest::with_wave(&code, wave, wave, wave as usize);
        let input: Vec<u32> = (0..wave).map(|i| i % 7).collect();
        for optimized in [false, true] {
            let compiled = memory::compile(snapshot.clone(), &t.run.options(optimized)).unwrap();
            nw_shader::ssa::verify::verify(&compiled.compiled.function, true).unwrap();
            let machine = t
                .run
                .run_function(&compiled.compiled.function, &|m| {
                    m.memory.write_words(t.input_base, &input);
                    m.memory
                        .write_words(t.output_base, &vec![0xdeadbeef; wave as usize]);
                })
                .unwrap();
            assert_eq!(
                machine.memory.read_words(t.output_base, wave as usize),
                input,
                "wave{wave}, optimized={optimized}"
            );
        }
    }
}

#[test]
fn strict_boundary_rejects_raw_truncated_and_inexact_inputs() {
    for code in [vec![0xd5ff0000, 0, S_ENDPGM], vec![0xbe8003ff]] {
        let (_, _, snapshot) = fixture(&code);
        assert!(memory::compile(snapshot, &strict()).is_err());
    }
    let (_, _, snapshot) = fixture(&[S_ENDPGM]);
    for variant in 0..5 {
        let mut options = strict();
        match variant {
            0 => options.wave_size = 16,
            1 => options.strict_mode_writes = false,
            2 => options.fast_transcendental = true,
            3 => options.native_ftz = true,
            _ => options.float_rules = 0,
        }
        assert!(matches!(
            memory::compile(snapshot.clone(), &options),
            Err(Error::InvalidOptions)
        ));
    }
}

#[test]
fn compile_budgets_are_checked_before_cfg_construction() {
    let (_, _, large) = fixture(&vec![S_ENDPGM; memory::MAX_COMPILE_INSTRUCTIONS + 1]);
    assert!(matches!(
        memory::compile(large, &strict()),
        Err(Error::CompileBudget)
    ));
    let mut code = vec![branch(SOPP_CBRANCH_EXECZ, 0); memory::MAX_CONTROL_FLOW_INSTRUCTIONS + 1];
    code.push(S_ENDPGM);
    let (_, _, many_branches) = fixture(&code);
    assert!(matches!(
        memory::compile(many_branches, &strict()),
        Err(Error::CompileBudget)
    ));
}

#[test]
fn program_decoder_rejects_overflow_and_does_not_read_past_declared_end() {
    let reader = |address| {
        assert_eq!(address, 0x1000);
        Some(S_ENDPGM)
    };
    nw_shader::decode_segment(&reader, 0x1000, Some(4), true).unwrap();
    let no_read = |_| -> Option<u32> { panic!("invalid extent must be rejected before reading") };
    assert!(nw_shader::decode_segment(&no_read, u64::MAX - 3, Some(4), true).is_err());
    assert!(nw_shader::decode_segment(&no_read, 0x1000, Some(0), true).is_err());
    assert!(nw_shader::decode_segment(&no_read, 0x1000, Some(1024 * 1024 + 4), true).is_err());
}
