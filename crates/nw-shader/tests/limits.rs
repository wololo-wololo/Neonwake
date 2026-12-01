//! Hostile or very large inputs must be rejected or compiled within limits. They
//! must never panic, overflow the stack or take unbounded time.

use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use nw_shader::cfg::CfgError;
use nw_shader::cfg::structurize::MAX_NESTING;
use nw_shader::memory::{self, CompiledShader, Error, MAX_COMPILE_INSTRUCTIONS, Snapshot};
use nw_shader::ssa::{Merge, Terminator};
use nw_shader::translate::{MAX_IR_VALUES, TranslateError, TranslateOptions};
use std::time::{Duration, Instant};

const S_NOP: u32 = 0xbf80_0000;
const S_ENDPGM: u32 = 0xbf81_0000;
const S_CBRANCH_SCC1: u32 = 0xbf85_0000;
/// The main thread's stack on Windows, the smallest one we expect.
const SMALL_STACK: usize = 1 << 20;

fn compile(words: &[u32], wave_size: u32) -> Result<CompiledShader, Error> {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let memory = Memory::with_backend(bytes.len(), Backend::Model);
    let range = ByteRange::new(GuestVa(0x1000), bytes.len() as u64)?;
    let backing = memory.allocate(bytes.len())?;
    let mapping = memory.map(range, backing, 0, Protection::ReadWrite)?;
    memory.write_exact(range.start(), &bytes)?;
    let snapshot = Snapshot::capture(&memory, mapping, range)?;
    let mut options = TranslateOptions::compute(wave_size, 0);
    options.strict_mode_writes = true;
    memory::compile(snapshot, &options)
}

/// Compiles and drops the result on a small stack. An overflow ends the test.
fn compile_on_small_stack(words: Vec<u32>) -> Result<(), Error> {
    std::thread::Builder::new()
        .stack_size(SMALL_STACK)
        .spawn(move || compile(&words, 32).map(drop))
        .unwrap()
        .join()
        .expect("compilation must not panic")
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
    // Each branch here takes one level of the tree, and each loop takes two.
    let builders: [(Build, usize); 2] = [
        (nested_branches, MAX_NESTING),
        (nested_loops, MAX_NESTING / 2),
    ];
    for (build, deepest) in builders {
        assert_eq!(compile_on_small_stack(build(deepest)), Ok(()));
        for depth in [MAX_NESTING + 1, 300, 1000] {
            assert_eq!(compile_on_small_stack(build(depth)), too_deep, "{depth}");
        }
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
    // The last two are too deep, so they time how fast that is rejected.
    let cases: [(&str, Build, usize); 4] = [
        ("adds", |count| repeated(0x0600_0100, count), 1000),
        ("calls", |count| repeated(0xbe82_2100, count), 2000),
        ("loops", nested_loops, 250),
        ("branches", nested_branches, 250),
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
