//! Authored guest submissions executed in order on Vulkan against canonical
//! memory (#142): multi-operation fixtures that vary state and resources
//! between operations, with GPU-written inputs, indirect arguments read at
//! execution time and explicit refusals. Run with the validation layer
//! (including synchronization validation); any message fails the batch.

use nw_gpu::authoring::*;
use nw_gpu::decode::{Queue, decode};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};
use nw_shader::testing::{asm::*, buffer_descriptor};
use nw_vulkan::schedule::{Binding, Error as ScheduleError, Operation, Scheduler};
use nw_vulkan::submission::{Error, Executor};

const CODE: u64 = 0x10_0000_0000;
const COMMANDS: u64 = 0x10_0001_0000;
const A: u64 = 0x10_0010_0000;
const B: u64 = 0x10_0020_0000;
const C: u64 = 0x10_0030_0000;
const ARGS: u64 = 0x10_0040_0000;
const FLAG: u64 = 0x10_0040_0100;
/// Threads per group and groups: 128 words per buffer.
const THREADS: u32 = 64;
const GROUPS: u32 = 2;
const WORDS: usize = (THREADS * GROUPS) as usize;

/// `out[g * 64 + t] = in[g * 64 + t] + s8`, with V#s in s0..s7, the addend
/// in s8 and the workgroup ID X in s9.
fn program() -> Vec<u32> {
    let mut code = vop3(0x143, 0, 9, inline_u32(THREADS), vgpr(0)); // v_mad_u32_u24 v0, s9, 64, v0
    code.extend(mubuf(
        OP_BUFFER_LOAD_DWORD,
        1,
        0,
        0,
        inline_u32(0),
        0,
        true,
        false,
        false,
    ));
    code.push(sopp(0x0C, 0)); // s_waitcnt 0
    code.push(vop2(0x25, 1, 8, 1)); // v_add_nc_u32 v1, s8, v1
    code.extend(mubuf(
        OP_BUFFER_STORE_DWORD,
        1,
        0,
        1,
        inline_u32(0),
        0,
        true,
        false,
        false,
    ));
    code.push(S_ENDPGM);
    code
}

fn v_sharp(base: u64) -> [u32; 4] {
    buffer_descriptor(base, 4, WORDS as u32, 0x1101_6FAC)
}

fn user(input: u64, output: u64, addend: u32) -> Vec<u32> {
    [&v_sharp(input)[..], &v_sharp(output)[..], &[addend]].concat()
}

fn bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn read(m: &Memory, address: u64, words: usize) -> Vec<u32> {
    let mut b = vec![0; words * 4];
    m.read_exact(GuestVa(address), &mut b).unwrap();
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .collect()
}

/// Separate backings for code, commands and each buffer, so hazards are
/// tracked per backing rather than merged into one.
fn memory() -> Memory {
    let m = Memory::new(8 << 20);
    for (base, size) in [
        (CODE, 4096),
        (COMMANDS, 64 * 1024),
        (A, 4096),
        (B, 4096),
        (C, 4096),
        (ARGS, 4096),
    ] {
        let b = m.allocate(size).unwrap();
        m.map(
            ByteRange::new(GuestVa(base), size as u64).unwrap(),
            b,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    }
    m.write_exact(GuestVa(CODE), &bytes(&program())).unwrap();
    m.write_exact(GuestVa(B), &bytes(&[0xDEAD_BEEF; WORDS]))
        .unwrap();
    m.write_exact(GuestVa(C), &bytes(&[0xDEAD_BEEF; WORDS]))
        .unwrap();
    m
}

fn program_state() -> Vec<u32> {
    // USER_SGPR 9, TGID_X only, one thread-ID VGPR.
    compute_program(
        CODE,
        [THREADS, 1, 1],
        0,
        rsrc2(9, [true, false, false], 1, 0),
    )
}

fn decode_submission(m: &Memory, words: &[u32]) -> nw_gpu::decode::Decoded {
    m.write_exact(GuestVa(COMMANDS), &bytes(words)).unwrap();
    decode(m, Queue::Compute, GuestVa(COMMANDS), words.len() as u32).unwrap()
}

/// Every device whose scheduler opens, as (index, scheduler).
fn schedulers(m: &Memory) -> Vec<(usize, Scheduler)> {
    let n = nw_vulkan::discover().unwrap().len();
    let found: Vec<_> = (0..n)
        .filter_map(|i| {
            Scheduler::new(m.clone(), i, 8, 64 << 20)
                .ok()
                .map(|s| (i, s))
        })
        .collect();
    assert!(!found.is_empty(), "no device opened a scheduler");
    found
}

/// The authored frame: the GPU writes the input, three dispatches change
/// user data and buffers between them (B is written then read, A is read
/// then written), the third takes its groups from arguments the GPU wrote
/// earlier in the same submission, and a release signals completion.
fn frame(wave32: bool, input: &[u32]) -> Vec<u32> {
    [
        program_state(),
        write_data(A, input),
        user_data(&user(A, B, 5)),
        dispatch([GROUPS, 1, 1], wave32),
        user_data(&user(B, C, 7)),
        dispatch([GROUPS, 1, 1], wave32),
        write_data(ARGS, &[GROUPS, 1, 1]),
        user_data(&user(C, A, 1)),
        dispatch_indirect(ARGS, wave32),
        release(FLAG, 1),
    ]
    .concat()
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn ordered_dispatches_use_their_own_state_hazards_and_indirect_arguments() {
    let input: Vec<u32> = (0..WORDS as u32).map(|i| i * 3 + 1).collect();
    let plus = |k: u32| input.iter().map(|v| v + k).collect::<Vec<_>>();
    let mut ran = 0;
    for wave32 in [false, true] {
        let m = memory();
        for (device, mut scheduler) in schedulers(&m) {
            m.write_exact(GuestVa(A), &bytes(&[0; WORDS])).unwrap();
            m.write_exact(GuestVa(FLAG), &[0; 4]).unwrap();
            let decoded = decode_submission(&m, &frame(wave32, &input));
            let mut executor = Executor::new(scheduler.device_waves());
            let report = match executor.execute(&mut scheduler, &decoded) {
                Ok(report) => report,
                Err(Error::Wave { .. }) => {
                    eprintln!("device {device}: wave32={wave32} skipped (wave)");
                    continue;
                }
                Err(error) => panic!("device {device} wave32={wave32}: {error:?}"),
            };
            assert_eq!(report.dispatches, 3);
            assert_eq!(report.transfers, 3, "two writes and the release write");
            // Publication across backings is not atomic, so the release
            // write publishes in a batch after every earlier output.
            assert_eq!(report.tokens.len(), 2, "the work, then the release");
            assert_eq!(report.interrupts, [decoded.commands.len() - 1]);
            assert_eq!(read(&m, B, WORDS), plus(5));
            assert_eq!(read(&m, C, WORDS), plus(12));
            assert_eq!(read(&m, A, WORDS), plus(13));
            assert_eq!(read(&m, FLAG, 1), [1]);
            assert_eq!(read(&m, ARGS, 3), [GROUPS, 1, 1]);
            assert!(scheduler.validation_messages().is_empty());
            assert_eq!(executor.cache().statistics().misses, 1, "one program");
            scheduler.finish().unwrap();
            assert_eq!(scheduler.retained_device_objects(), 0, "batch retired");
            eprintln!("device {device}: wave32={wave32} passed");
            ran += 1;
        }
    }
    assert!(ran > 0);
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn changed_code_recompiles_and_a_reused_program_hits() {
    let input: Vec<u32> = (0..WORDS as u32).collect();
    let m = memory();
    for (device, mut scheduler) in schedulers(&m) {
        let mut executor = Executor::new(scheduler.device_waves());
        let words = [
            program_state(),
            write_data(A, &input),
            user_data(&user(A, B, 2)),
            dispatch([GROUPS, 1, 1], false),
        ]
        .concat();
        let decoded = decode_submission(&m, &words);
        if let Err(Error::Wave { .. }) = executor.execute(&mut scheduler, &decoded) {
            continue;
        }
        executor.execute(&mut scheduler, &decoded).unwrap();
        assert_eq!(executor.cache().statistics().misses, 1);
        assert_eq!(executor.cache().statistics().hits, 1);
        // The addend now comes from an inline constant: new bytes, a new
        // module, a new result.
        let mut code = program();
        code[5] = vop2(0x25, 1, inline_u32(40), 1);
        m.write_exact(GuestVa(CODE), &bytes(&code)).unwrap();
        executor.execute(&mut scheduler, &decoded).unwrap();
        assert_eq!(executor.cache().statistics().misses, 2, "device {device}");
        assert_eq!(
            read(&m, B, WORDS),
            input.iter().map(|v| v + 40).collect::<Vec<_>>()
        );
        m.write_exact(GuestVa(CODE), &bytes(&program())).unwrap();
        scheduler.finish().unwrap();
        assert!(scheduler.validation_messages().is_empty());
    }
}

/// Code written through one alias of a backing and run through another
/// after the compute barrier (the compute partial flush, then an acquire):
/// the program read for the dispatch is the one the copy wrote, because
/// the executor compares canonical bytes, not guest addresses, before it
/// reads code from canonical memory.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn code_written_through_an_alias_runs_after_the_barrier() {
    use nw_gpu::builder::{ACQUIRE_CACHE, CS_PARTIAL_FLUSH, acquire, event};
    const ALIASED: u64 = 0x10_0050_0000;
    const ALIAS: u64 = 0x10_0060_0000;
    let input: Vec<u32> = (0..WORDS as u32).collect();
    let m = memory();
    let backing = m.allocate(4096).unwrap();
    for base in [ALIASED, ALIAS] {
        let range = ByteRange::new(GuestVa(base), 4096).unwrap();
        m.map(range, backing, 0, Protection::ReadWrite).unwrap();
    }
    // The new program takes its addend from an inline constant.
    let mut new = program();
    new[5] = vop2(0x25, 1, inline_u32(40), 1);
    let len = new.len() as u32 * 4;
    for (device, mut scheduler) in schedulers(&m) {
        m.write_exact(GuestVa(ALIASED), &bytes(&program())).unwrap();
        m.write_exact(GuestVa(C), &bytes(&new)).unwrap();
        let mut executor = Executor::new(scheduler.device_waves());
        let words = [
            compute_program(
                ALIASED,
                [THREADS, 1, 1],
                0,
                rsrc2(9, [true, false, false], 1, 0),
            ),
            write_data(A, &input),
            copy(C, ALIAS, len),
            event(CS_PARTIAL_FLUSH).unwrap().to_vec(),
            acquire(ACQUIRE_CACHE, 0, 0).unwrap().to_vec(),
            user_data(&user(A, B, 2)),
            dispatch([GROUPS, 1, 1], false),
        ]
        .concat();
        let decoded = decode_submission(&m, &words);
        match executor.execute(&mut scheduler, &decoded) {
            Ok(report) => assert_eq!(report.dispatches, 1),
            Err(Error::Wave { .. }) => continue,
            Err(error) => panic!("device {device}: {error:?}"),
        }
        assert_eq!(
            read(&m, B, WORDS),
            input.iter().map(|v| v + 40).collect::<Vec<_>>(),
            "device {device}: the copied program ran"
        );
        scheduler.finish().unwrap();
        assert!(scheduler.validation_messages().is_empty());
        eprintln!("device {device}: passed");
    }
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn stale_descriptor_pointer_errors_retry_after_the_alias_writer_publishes() {
    check_descriptor_pointer_retry(false);
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn split_descriptor_word_retries_after_the_alias_writer_publishes() {
    check_descriptor_pointer_retry(true);
}

fn check_descriptor_pointer_retry(split_word: bool) {
    const TABLE: u64 = 0x10_0070_0000;
    const ALIAS: u64 = 0x10_0080_0000;
    let m = memory();
    let backing = m.allocate(4096).unwrap();
    let table_views: &[(u64, u64, u64)] = if split_word {
        &[(TABLE, 0, 2), (TABLE + 2, 2, 4094)]
    } else {
        &[(TABLE, 0, 4096)]
    };
    for (base, offset, len) in table_views.iter().copied().chain([(ALIAS, 0, 4096)]) {
        m.map(
            ByteRange::new(GuestVa(base), len).unwrap(),
            backing,
            offset,
            Protection::ReadWrite,
        )
        .unwrap();
    }
    // Load the table pointer into s[16:17], then the two V#s into
    // s[0:7]. The original program still takes its addend from s8.
    let code = [
        smem(0x01, 16, 0, 0, NULL),
        vec![sopp(0x0C, 0)],
        smem(0x03, 0, 8, 0, NULL),
        vec![sopp(0x0C, 0)],
        program(),
    ]
    .concat();
    m.write_exact(GuestVa(CODE), &bytes(&code)).unwrap();
    m.write_exact(GuestVa(C), &bytes(&user(A, B, 0)[..8]))
        .unwrap();
    let input: Vec<u32> = (0..WORDS as u32).collect();
    m.write_exact(GuestVa(A), &bytes(&input)).unwrap();
    let data = [TABLE as u32, (TABLE >> 32) as u32, 0, 0, 0, 0, 0, 0, 17];
    let mut executed = 0;
    for (device, mut scheduler) in schedulers(&m) {
        for wave32 in [true, false] {
            let mut executor = Executor::new(scheduler.device_waves());
            m.write_exact(GuestVa(TABLE), &[0; 8]).unwrap();
            let launch = [
                program_state(),
                user_data(&data),
                dispatch([GROUPS, 1, 1], wave32),
            ]
            .concat();
            // Without a producer the same null pointer must still refuse.
            let decoded = decode_submission(&m, &launch);
            match executor.execute(&mut scheduler, &decoded) {
                Err(Error::Wave { .. }) => continue,
                Err(Error::Resources {
                    what: "descriptors",
                    ..
                }) => {}
                other => panic!("device {device}: missing pointer: {other:?}"),
            }
            // The initially missing data is provisional: an earlier alias
            // write publishes the pointer that materialization must retry.
            let words = [write_data(ALIAS, &[C as u32, (C >> 32) as u32]), launch].concat();
            let decoded = decode_submission(&m, &words);
            m.write_exact(GuestVa(B), &bytes(&[0xDEAD_BEEF; WORDS]))
                .unwrap();
            let report = executor.execute(&mut scheduler, &decoded).unwrap();
            assert_eq!(report.dispatches, 1);
            assert_eq!(
                report.tokens.len(),
                2,
                "producer and dispatch publish separately"
            );
            assert_eq!(
                read(&m, B, WORDS),
                input.iter().map(|value| value + 17).collect::<Vec<_>>(),
                "device {device}, wave32 {wave32}: the published table was used"
            );
            executed += 1;
        }
        scheduler.finish().unwrap();
        assert!(scheduler.validation_messages().is_empty());
    }
    assert!(executed > 0, "no supported wave executed the regression");
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn unexecutable_commands_are_refused_after_earlier_work_publishes() {
    let input: Vec<u32> = (0..WORDS as u32).collect();
    let m = memory();
    for (device, mut scheduler) in schedulers(&m) {
        let mut executor = Executor::new(scheduler.device_waves());
        // A wait nothing on the queue satisfies: the earlier write is
        // published, the dispatch after it never runs.
        m.write_exact(GuestVa(B), &bytes(&[0xDEAD_BEEF; WORDS]))
            .unwrap();
        let words = [
            program_state(),
            write_data(A, &input),
            wait_equal(FLAG, 77),
            user_data(&user(A, B, 2)),
            dispatch([GROUPS, 1, 1], false),
        ]
        .concat();
        let decoded = decode_submission(&m, &words);
        let wait = decoded
            .commands
            .iter()
            .position(|c| matches!(c.op, nw_gpu::decode::Op::Wait { .. }))
            .unwrap();
        assert_eq!(
            executor.execute(&mut scheduler, &decoded),
            Err(Error::WaitUnsatisfied { command: wait })
        );
        assert_eq!(read(&m, A, WORDS), input);
        assert_eq!(read(&m, B, WORDS), [0xDEAD_BEEF; WORDS]);
        // Indirect arguments the GPU wrote ask for more groups than the
        // host runs: the batch is cancelled unpublished, and the scheduler
        // and memory stay usable.
        let words = [
            program_state(),
            write_data(ARGS, &[70_000, 1, 1]),
            user_data(&user(A, B, 2)),
            dispatch_indirect(ARGS, false),
        ]
        .concat();
        let decoded = decode_submission(&m, &words);
        // The whole batch is cancelled, so the error names its first
        // command: the write before the refused dispatch.
        let first = decoded
            .commands
            .iter()
            .position(|c| matches!(c.op, nw_gpu::decode::Op::WriteData { .. }))
            .unwrap();
        match executor.execute(&mut scheduler, &decoded) {
            Err(Error::Wave { .. }) => continue,
            Err(Error::Schedule {
                command,
                error: ScheduleError::GuestGroups,
            }) => assert_eq!(command, first, "device {device}"),
            other => panic!("device {device}: {other:?}"),
        }
        assert_eq!(read(&m, B, WORDS), [0xDEAD_BEEF; WORDS]);
        assert_ne!(read(&m, ARGS, 1), [70_000], "the batch was not published");
        // Missing launch state is refused before any work is admitted.
        let words = [
            write_data(A, &[9; WORDS]),
            nw_gpu::authoring::sh(nw_gpu::decode::reg::COMPUTE_NUM_THREAD_X, &[64, 1, 1]),
            nw_gpu::authoring::sh(
                nw_gpu::decode::reg::COMPUTE_PGM_LO,
                &[(CODE >> 8) as u32, 0x10],
            ),
            dispatch([1, 1, 1], false),
        ]
        .concat();
        let decoded = decode_submission(&m, &words);
        assert!(matches!(
            executor.execute(&mut scheduler, &decoded),
            Err(Error::Launch { command: 3, .. })
        ));
        // Commands before the refused one still ran, in order.
        assert_eq!(read(&m, A, WORDS), [9; WORDS]);
        // A workgroup whose thread count overflows 32 bits is refused, not
        // wrapped: this one would wrap to 64 threads.
        let words = [
            compute_program(
                CODE,
                [1613, 41_605, 64],
                0,
                rsrc2(9, [true, false, false], 1, 0),
            ),
            user_data(&user(A, B, 2)),
            dispatch([1, 1, 1], false),
        ]
        .concat();
        let decoded = decode_submission(&m, &words);
        assert_eq!(
            executor.execute(&mut scheduler, &decoded),
            Err(Error::Wave {
                command: decoded.commands.len() - 1
            })
        );
        // And the scheduler still runs the full frame afterwards.
        m.write_exact(GuestVa(A), &bytes(&input)).unwrap();
        let decoded = decode_submission(&m, &frame(false, &input));
        executor.execute(&mut scheduler, &decoded).unwrap();
        assert_eq!(
            read(&m, A, WORDS),
            input.iter().map(|v| v + 13).collect::<Vec<_>>()
        );
        scheduler.finish().unwrap();
        assert!(scheduler.validation_messages().is_empty());
    }
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn work_the_scheduler_still_holds_publishes_before_memory_is_read() {
    let m = memory();
    for (device, mut scheduler) in schedulers(&m) {
        let mut executor = Executor::new(scheduler.device_waves());
        m.write_exact(GuestVa(A), &bytes(&[0; WORDS])).unwrap();
        // Earlier work, admitted and never polled: A becomes 40s.
        let range = ByteRange::new(GuestVa(A), WORDS as u64 * 4).unwrap();
        let fill = Binding {
            mapping: m.resolve(range).unwrap(),
            range,
            write: true,
        };
        scheduler
            .submit(
                &[fill],
                &[Operation::Fill {
                    target: 0,
                    value: 40,
                }],
            )
            .unwrap();
        let words = [
            program_state(),
            user_data(&user(A, B, 2)),
            dispatch([GROUPS, 1, 1], false),
        ]
        .concat();
        let decoded = decode_submission(&m, &words);
        match executor.execute(&mut scheduler, &decoded) {
            Ok(_) => {}
            Err(Error::Wave { .. }) => continue,
            Err(error) => panic!("device {device}: {error:?}"),
        }
        assert_eq!(read(&m, A, WORDS), [40; WORDS]);
        assert_eq!(read(&m, B, WORDS), [42; WORDS], "device {device}");
        scheduler.finish().unwrap();
        assert!(scheduler.validation_messages().is_empty());
    }
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn a_flip_without_a_display_is_refused_after_the_work_before_it() {
    let m = memory();
    for (device, mut scheduler) in schedulers(&m) {
        let mut executor = Executor::new(scheduler.device_waves());
        m.write_exact(GuestVa(A), &bytes(&[0; 2])).unwrap();
        let flip = nw_gpu::builder::Flip {
            display: 1,
            index: 0,
            mode: 0,
            argument: 0,
        };
        let words = [
            write_data(A, &[1]),
            flip.encode().to_vec(),
            write_data(A + 4, &[2]),
        ]
        .concat();
        m.write_exact(GuestVa(COMMANDS), &bytes(&words)).unwrap();
        let decoded = decode(&m, Queue::Graphics, GuestVa(COMMANDS), words.len() as u32).unwrap();
        assert_eq!(
            executor.execute(&mut scheduler, &decoded),
            Err(Error::Unsupported {
                command: 1,
                what: "flip without a display",
            }),
            "device {device}"
        );
        assert_eq!(read(&m, A, 2), [1, 0], "only the write before it ran");
        scheduler.finish().unwrap();
        assert!(scheduler.validation_messages().is_empty());
    }
}
