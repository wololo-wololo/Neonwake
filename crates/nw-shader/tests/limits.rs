//! Hostile or very large inputs must be rejected or compiled within limits. They
//! must never panic, overflow the stack or take unbounded time.

use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use nw_shader::cfg::CfgError;
use nw_shader::cfg::graph::{BranchCond, Exit, MAX_BLOCKS};
use nw_shader::cfg::structurize::{MAX_LOWERED_VALUES, MAX_NESTING};
use nw_shader::memory::{self, CompiledShader, Error, MAX_COMPILE_INSTRUCTIONS, Snapshot};
use nw_shader::resources::{ShaderResourcePlan, ShaderStage};
use nw_shader::ssa::{Merge, Terminator};
use nw_shader::testing::asm::{
    LITERAL, OP_BUFFER_LOAD_DWORD, OP_BUFFER_STORE_DWORD, OP_V_MOV_B32, inline_u32, mubuf, smem,
    sop1, sop2, vop1,
};
use nw_shader::testing::{ComputeRun, raw_buffer_descriptor};
use nw_shader::translate::{MAX_IR_VALUES, TranslateError, TranslateOptions};
use std::time::{Duration, Instant};

const S_NOP: u32 = 0xbf80_0000;
const S_ENDPGM: u32 = 0xbf81_0000;
const S_CBRANCH_SCC1: u32 = 0xbf85_0000;
/// The main thread's stack on Windows, the smallest one we expect.
const SMALL_STACK: usize = 1 << 20;

fn snapshot(words: &[u32]) -> Result<Snapshot, Error> {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let memory = Memory::with_backend(bytes.len(), Backend::Model);
    let range = ByteRange::new(GuestVa(0x1000), bytes.len() as u64)?;
    let backing = memory.allocate(bytes.len())?;
    let mapping = memory.map(range, backing, 0, Protection::ReadWrite)?;
    memory.write_exact(range.start(), &bytes)?;
    Snapshot::capture(&memory, mapping, range)
}

fn compile(words: &[u32], wave_size: u32) -> Result<CompiledShader, Error> {
    let mut options = TranslateOptions::compute(wave_size, 0);
    options.strict_mode_writes = true;
    memory::compile(snapshot(words)?, &options)
}

/// Runs `f` on a stack of the given size. An overflow ends the test.
fn on_stack<T: Send + 'static>(size: usize, f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(size)
        .spawn(f)
        .unwrap()
        .join()
        .expect("the work must not panic")
}

/// Compiles and drops the result on a small stack.
fn compile_on_small_stack(words: Vec<u32>) -> Result<(), Error> {
    on_stack(SMALL_STACK, move || compile(&words, 32).map(drop))
}

/// Compiles and plans `code`, then loads its buffer descriptor from address
/// 0x1000 in s[0:1], all on a small stack.
fn materialize_on_small_stack(mut code: Vec<u32>) -> Vec<u32> {
    // s_load_dwordx4 s[4:7], s[0:1], then buffer_load_dword v1 with s[4:7].
    code.extend(smem(0x02, 4, 0, 0, 0x7d));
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
    on_stack(SMALL_STACK, move || {
        let program = compile(&code, 32).unwrap().program;
        let stage = ShaderStage::Compute;
        let plan = ShaderResourcePlan::extract(program, stage, 0, 0, 3, None, 32).unwrap();
        let data = snapshot(&raw_buffer_descriptor(0x8000, 64)).unwrap();
        let (resources, _) = memory::materialize(&plan, &[0x1000, 0, 0], &data).unwrap();
        resources.buffers[0].to_vec()
    })
}

/// `count` jump tables in a row, all using the selector in s4. Table `t` jumps
/// to one of the `targets` copies of `fill` right after it, and the rest then
/// run in order. `tail` comes next, and then the entries, which all share.
fn jump_tables(count: usize, targets: usize, fill: u32, tail: &[u32]) -> Vec<u32> {
    let entries = count * (12 + targets) + tail.len();
    let mut words = Vec::new();
    for _ in 0..count {
        // The base is 0x1000 bytes past the first target, so that the
        // entries can be subtracted from it.
        let after_getpc = words.len() as i32 * 4 + 16;
        let base = words.len() as i32 * 4 + 48 + 0x1000;
        words.extend([
            sop2(0x07, 4, 4, LITERAL), // s_min_u32 s4, s4, targets - 1
            targets as u32 - 1,
            sop2(0x1e, 4, 4, inline_u32(2)), // s_lshl_b32 s4, s4, 2
            sop1(0x1f, 2, 0),                // s_getpc_b64 s[2:3]
            sop2(0x00, 2, 2, LITERAL),       // s_add_u32 s2, s2, base
            (base - after_getpc) as u32,
            sop2(0x04, 3, 3, inline_u32(0)), // s_addc_u32 s3, s3, 0
            // s_load_dword s6, s[2:3], s4 offset:(entries - base)
            0xf400_0000 | 6 << 6 | 1,
            4 << 25 | ((entries as i32 * 4 - base) as u32 & 0x1f_ffff),
            sop2(0x01, 2, 2, 6),             // s_sub_u32 s2, s2, s6
            sop2(0x05, 3, 3, inline_u32(0)), // s_subb_u32 s3, s3, 0
            sop1(0x20, 0, 2),                // s_setpc_b64 s[2:3]
        ]);
        words.extend(std::iter::repeat_n(fill, targets));
    }
    words.extend(tail);
    words.extend((0..targets as u32).map(|target| 0x1000 - 4 * target));
    words
}

/// Builds a program of the given size.
type Build = fn(usize) -> Vec<u32>;

/// `depth` forward branches that all skip to the end.
fn nested_branches(depth: usize) -> Vec<u32> {
    let mut words = Vec::new();
    for i in 0..depth {
        // Skip the remaining branches, then one nop per level still open.
        let skip = (2 * (depth - i) - 1) as u32;
        words.push(S_CBRANCH_SCC1 | skip);
    }
    words.extend(std::iter::repeat_n(S_NOP, depth));
    words.push(S_ENDPGM);
    words
}

/// `depth` loops, each inside the last.
fn nested_loops(depth: usize) -> Vec<u32> {
    let mut words = vec![S_NOP; depth];
    for i in 0..depth {
        let back = -(2 * i as i32 + 2);
        words.push(S_CBRANCH_SCC1 | (back as u32 & 0xffff));
    }
    words.push(S_ENDPGM);
    words
}

#[test]
fn literal_opcodes_reject_every_modifier_encoding() {
    // MADMK, MADAK, FMAMK, FMAAK and their 16-bit forms.
    for opcode in [0x20u32, 0x21, 0x2c, 0x2d, 0x37, 0x38] {
        for modifier in [0xe9u32, 0xea, 0xf9, 0xfa] {
            let word = opcode << 25 | modifier;
            assert!(nw_shader::decode_instruction(0, &[word, 0]).is_err());
            for wave_size in [32, 64] {
                assert!(compile(&[word, 0, S_ENDPGM], wave_size).is_err());
            }
        }
        // The ordinary form still has its three operands.
        let word = opcode << 25 | 0x100;
        let instruction = nw_shader::decode_instruction(0, &[word, 0x3f80_0000]).unwrap();
        assert_eq!(instruction.sources.len(), 3, "{opcode:#x}");
    }
}

#[test]
fn reported_crashes_are_rejected() {
    for word in [0x4076_e4f9, 0x6fc9_3af9] {
        for wave_size in [32, 64] {
            assert!(compile(&[word, S_ENDPGM, S_ENDPGM], wave_size).is_err());
        }
    }
}

#[test]
fn nesting_is_limited_on_a_small_stack() {
    let too_deep = Err(Error::Translate(TranslateError::Cfg(CfgError::TooDeep)));
    // Each branch here takes one level of the tree. Each loop takes two, and the
    // flags for leaving loops reach the IR limit before the nesting limit.
    let builders: [(Build, usize); 2] = [(nested_branches, MAX_NESTING), (nested_loops, 128)];
    for (build, deepest) in builders {
        assert_eq!(compile_on_small_stack(build(deepest)), Ok(()));
        for depth in [MAX_NESTING + 1, 1000] {
            assert_eq!(compile_on_small_stack(build(depth)), too_deep, "{depth}");
        }
    }
}

#[test]
fn programs_at_the_limits_are_far_below_the_lowering_budget() {
    let lowered = |words: &[u32]| {
        let shader = compile(words, 32).unwrap();
        shader.compiled.structured.stats.lowered_values as usize
    };
    // `count` jump tables inside `depth` nested loops.
    let tables_in_loops = |depth: usize, count: usize, targets: usize| {
        let end = depth + count * (12 + targets);
        let mut tail: Vec<u32> = (0..depth)
            .map(|i| {
                let back = (depth - 1 - i) as i32 - (end + i) as i32 - 1;
                S_CBRANCH_SCC1 | (back as u32 & 0xffff)
            })
            .collect();
        tail.push(S_ENDPGM);
        let mut words = vec![S_NOP; depth];
        words.extend(jump_tables(count, targets, S_NOP, &tail));
        words
    };
    // Each table's targets are blocks nested in each other, so the guards
    // after them grow with the square of the targets. Seven of these tables
    // go over the IR budget in translation.
    let end = [S_NOP, S_ENDPGM];
    let mut cases = vec![
        ("512 branches", lowered(&nested_branches(MAX_NESTING))),
        ("128 loops", lowered(&nested_loops(128))),
        ("table", lowered(&jump_tables(1, 256, S_NOP, &[S_ENDPGM]))),
        ("6 tables", lowered(&jump_tables(6, 250, S_NOP, &end))),
        ("tables in loops", lowered(&tables_in_loops(64, 4, 64))),
    ];
    // 256 loops go over the IR budget in translation, after lowering.
    let words = nested_loops(256);
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let program = nw_shader::program::decode_blob(&bytes, 0x1000).unwrap();
    let cfg = nw_shader::cfg::Cfg::build(&program, None).unwrap();
    let deep = nw_shader::cfg::structurize(&cfg).unwrap();
    cases.push(("256 loops", deep.stats.lowered_values as usize));
    for (name, values) in cases {
        eprintln!("{name}: {values} lowered values");
        assert!(values <= MAX_LOWERED_VALUES / 2, "{name}: {values}");
    }
}

/// The fastest of three runs, so that other work on the machine matters less.
fn fastest(words: &[u32]) -> Duration {
    let time = || {
        let start = Instant::now();
        let _ = compile(words, 32);
        start.elapsed()
    };
    (0..3).map(|_| time()).min().unwrap()
}

#[test]
fn compile_time_grows_in_proportion_to_the_program() {
    // v_add_f32 v0, v0, v0, then s_swappc_b64 s[2:3], s[0:1].
    fn repeated(word: u32, count: usize) -> Vec<u32> {
        let mut words = vec![word; count];
        words.push(S_ENDPGM);
        words
    }
    // Nested loops aren't here, because their flags grow faster than that. The IR
    // limit bounds them.
    let cases: [(&str, Build, usize); 6] = [
        ("adds", |count| repeated(0x0600_0100, count), 1000),
        ("calls", |count| repeated(0xbe82_2100, count), 2000),
        // s_andn2_saveexec_b64 s[0:1], s[0:1]
        ("masks", |count| repeated(0xbe80_2700, count), 1000),
        // flat_load_dword v0, v[5:6]
        (
            "flat",
            |count| [0xdc30_0000, 0x007d_0005].repeat(count),
            500,
        ),
        ("branches", nested_branches, 120),
        (
            "tables",
            |count| jump_tables(count, 30, S_NOP, &[S_ENDPGM]),
            8,
        ),
    ];
    for (name, program, small) in cases {
        let before = fastest(&program(small));
        let after = fastest(&program(small * 4));
        // Linear growth takes about 4 times as long, and quadratic 16 times.
        // Allow for noise, and ignore times too short to compare.
        let limit = (before * 10).max(Duration::from_millis(100));
        assert!(after < limit, "{name}: {before:?} -> {after:?}");
    }
}

#[test]
fn deep_loops_are_rejected_quickly() {
    // 256 loops aren't too deep, but reach the IR limit instead.
    for depth in [256, 1000] {
        assert!(compile(&nested_loops(depth), 32).is_err());
        let time = fastest(&nested_loops(depth));
        assert!(time < Duration::from_secs(2), "{depth}: {time:?}");
    }
}

#[test]
fn long_mask_chains_fit_on_a_small_stack() {
    // s_andn2_saveexec_b32 s0, s1, and the NOR and NAND versions.
    for word in [0xbe85_2701, 0xbe85_2a01, 0xbe85_2901] {
        let mut words = vec![word; 16_000];
        words.push(S_ENDPGM);
        let result = compile_on_small_stack(words);
        assert!(
            matches!(result, Ok(()) | Err(Error::Translate(_))),
            "{result:?}"
        );
    }
}

#[test]
fn long_descriptor_chains_fit_on_a_small_stack() {
    // s_xor_b32 s0, s0, s2. s2 is zero, so the address doesn't change.
    let code = vec![sop2(0x12, 0, 0, 2); 16_000];
    let expected = raw_buffer_descriptor(0x8000, 64);
    assert_eq!(materialize_on_small_stack(code), expected);
}

#[test]
fn nested_first_lane_reads_do_not_take_exponential_time() {
    // Each step reads both earlier values, so trying every path through them
    // would never finish. v1 is always s2 (zero), so v0 stays 0x1000.
    let mov = |v: u32, s: u32| 0x7e00_0200 | v << 17 | s;
    let first_lane = |s: u32, v: u32| 0x7e00_0500 | s << 17 | (256 + v);
    let xor = |v: u32, a: u32, b: u32| 0x1d << 25 | v << 17 | b << 9 | (256 + a);
    let mut code = vec![mov(0, 0), mov(1, 2)];
    for _ in 0..500 {
        // s4 = v0, s5 = v1; v2 = s4, v3 = s5; v0 = v2 ^ v3; v1 = v3 ^ v3
        code.extend([first_lane(4, 0), first_lane(5, 1)]);
        code.extend([mov(2, 4), mov(3, 5), xor(0, 2, 3), xor(1, 3, 3)]);
    }
    code.push(first_lane(0, 0));
    let expected = raw_buffer_descriptor(0x8000, 64);
    assert_eq!(materialize_on_small_stack(code), expected);
}

#[test]
fn jump_tables_reach_every_target() {
    const OUTPUT: u64 = 0x2_0000_0000;
    // Each target adds 1 to s1 and goes on to the next one. Then store s1.
    let mut tail = vec![vop1(OP_V_MOV_B32, 1, 1)];
    tail.extend(mubuf(
        OP_BUFFER_STORE_DWORD,
        1,
        0,
        2,
        inline_u32(0),
        0,
        false,
        false,
        false,
    ));
    tail.push(S_ENDPGM);
    for targets in [2, 97, 98, 256] {
        let words = jump_tables(1, targets, sop2(0x00, 1, 1, inline_u32(1)), &tail);
        assert_eq!(compile_on_small_stack(words.clone()), Ok(()), "{targets}");
        for selector in [0, 1, targets as u32 / 2, targets as u32 - 1, 1000] {
            let mut user = vec![0; 12];
            user[4] = selector;
            user[8..12].copy_from_slice(&raw_buffer_descriptor(OUTPUT, 64));
            let words = words.clone();
            // This low-level runner compiles on its caller's stack.
            let result = on_stack(64 << 20, move || {
                let setup = |m: &mut nw_shader::interp::Machine| {
                    m.memory.write_words(OUTPUT, &[0xdead_beef]);
                };
                let run = ComputeRun::new(words, 32, 1, user);
                let machine = run.run_checked(&setup, &[(OUTPUT, 1)]).unwrap();
                machine.memory.read_words(OUTPUT, 1)[0]
            });
            let expected = targets as u32 - selector.min(targets as u32 - 1);
            assert_eq!(result, expected, "{targets} {selector}");
        }
    }
}

#[test]
fn jump_tables_compare_repeated_targets_once() {
    // The entries go to targets 0, 1 and 0, so 0 is the default and only 1
    // needs a comparison. Target 0 is the instruction after the table's 12
    // words, and target 1 the one after that.
    let mut words = jump_tables(1, 3, S_NOP, &[S_ENDPGM]);
    *words.last_mut().unwrap() = 0x1000;
    let cfg = compile(&words, 32).unwrap().compiled.structured.cfg;
    let Exit::Cond {
        cond,
        taken,
        fallthrough,
    } = cfg.blocks[cfg.entry].exit
    else {
        panic!("{cfg}");
    };
    let starts = [taken, fallthrough].map(|block| cfg.blocks[block].start_pc);
    assert_eq!(starts, [13 * 4, 12 * 4], "{cfg}");
    let target = 0x1000 + 13 * 4;
    assert_eq!(
        cond,
        BranchCond::SgprEquals {
            sgpr: 2,
            value: target
        }
    );
}

#[test]
fn jump_tables_keep_to_the_block_and_ir_limits() {
    let end = [S_NOP, S_ENDPGM];
    // Each table adds 90 target blocks and 88 more comparisons.
    let too_many = jump_tables(MAX_BLOCKS / 178 + 2, 90, S_NOP, &end);
    assert_eq!(
        compile_on_small_stack(too_many),
        Err(Error::Translate(TranslateError::Cfg(
            CfgError::TooManyBlocks
        )))
    );
    // These have few enough blocks, but too many phis.
    let result = compile_on_small_stack(jump_tables(16, 250, S_NOP, &end));
    let Err(Error::Translate(TranslateError::Invalid { reason, .. })) = result else {
        panic!("the phis must go over the IR budget: {result:?}");
    };
    assert_eq!(reason, "compiler IR budget exceeded");
}

#[test]
fn ir_budget_stops_translation_inside_a_block() {
    // v_mov_b32 v255, 0 makes every register part of the program. Each
    // v_movreld_b32 v0, 0 after it may then write any of the 256 registers.
    let program = |count: usize| {
        let mut words = vec![0x7ffe_0280];
        words.extend(std::iter::repeat_n(0x7e00_8480, count));
        words.push(S_ENDPGM);
        words
    };
    assert!(compile(&program(1), 32).is_ok());
    // There are no branches, so this is a single block.
    let count = 8000;
    let Err(Error::Translate(TranslateError::Invalid { pc, reason })) =
        compile(&program(count), 32)
    else {
        panic!("the program must go over the IR budget");
    };
    assert_eq!(reason, "compiler IR budget exceeded");
    // Each instruction adds at least one value per register, so translation
    // must stop by this one, long before the end of the block.
    let last = MAX_IR_VALUES / 256 + 1;
    assert!(last < count && pc as usize / 4 <= last, "{pc:#x}");
}

#[test]
fn the_largest_ordinary_program_is_within_the_ir_budget() {
    let mut words = vec![0x0600_0100; MAX_COMPILE_INSTRUCTIONS - 1];
    words.push(S_ENDPGM);
    let shader = compile(&words, 32).unwrap();
    assert!(shader.compiled.stats.instructions_before_opt <= MAX_IR_VALUES);
}

#[test]
fn code_after_an_endless_loop_is_unreachable() {
    // Either skip the loop, or enter it and never leave.
    let endless = [S_NOP, S_CBRANCH_SCC1 | 1, 0xbf82_ffff, S_ENDPGM];
    // The same loop, but with a way out.
    let finite = [S_NOP, S_CBRANCH_SCC1 | 1, S_CBRANCH_SCC1 | 0xffff, S_ENDPGM];
    for (words, expected) in [(endless, true), (finite, false)] {
        let function = compile(&words, 32).unwrap().compiled.function;
        // Other blocks can be unreachable too, such as the merge after an `if`
        // where both arms leave, so check only where the loop exits.
        let exits: Vec<bool> = function
            .order
            .iter()
            .filter_map(|&block| match function.block(block).merge {
                Merge::Loop { merge, .. } => Some(merge),
                _ => None,
            })
            .map(|merge| function.block(merge).term == Terminator::Unreachable)
            .collect();
        assert_eq!(exits, [expected], "{words:08x?}");
    }
}

#[test]
fn random_programs_never_panic_on_a_small_stack() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move || {
        // xorshift64: repeatable, and needs no dependency.
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let programs: Vec<Vec<u32>> = (0..4000)
        .map(|_| {
            let mut words: Vec<u32> = (0..1 + random() % 6)
                .map(|_| {
                    let word = random() as u32;
                    match random() % 4 {
                        // VOP2, often with a modifier or literal as its source.
                        0 => (word & 0x7fff_fe00) | [0xf9, 0xfa, 0xe9, 0xff][word as usize % 4],
                        // Scalar operations, including branches and calls.
                        1 => 0x8000_0000 | (word & 0x3fff_ffff),
                        // Short branches.
                        2 => 0xbf82_0000 | (word & 0x000f_0007),
                        _ => word,
                    }
                })
                .collect();
            words.extend([S_ENDPGM; 3]);
            words
        })
        .collect();
    std::thread::Builder::new()
        .stack_size(SMALL_STACK)
        .spawn(move || {
            for (i, words) in programs.iter().enumerate() {
                let result = std::panic::catch_unwind(|| {
                    let _ = compile(words, if i % 2 == 0 { 32 } else { 64 });
                });
                assert!(result.is_ok(), "program {i}: {words:08x?}");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
