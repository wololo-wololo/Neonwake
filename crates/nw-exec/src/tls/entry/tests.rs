use std::sync::Barrier;

use nw_memory::{Error as MemoryError, Memory, MemoryStats};

use super::*;
use crate::tls::pool::tests::{BACKENDS, Faulty, pool, read, word};

/// `LAYOUT.self_pointer` in the pool tests' plan.
const SELF_POINTER: u64 = 0;
const FILL: u8 = 0xcc;

/// Records what a guest would observe at entry, using only guest memory.
struct ModelCaller<'m> {
    memory: &'m Memory,
    entries: usize,
}
impl GuestCaller for ModelCaller<'_> {
    /// A guest that checks its entry state and returns RDI.
    fn run(&mut self, context: &EntryContext<'_>) -> Result<u64, crate::Error> {
        let load = |at: u64| -> Result<u64, crate::Error> {
            let mut bytes = [0; 8];
            self.memory.read_exact(GuestVa(at), &mut bytes)?;
            Ok(u64::from_le_bytes(bytes))
        };
        // `mov rax, fs:0` through the self-pointer word.
        if load(context.tp().0 + SELF_POINTER)? != context.tp().0 {
            return Err(crate::Error::Range);
        }
        let rsp = context.rsp().0;
        match context.return_to() {
            // A call: `ret` pops the sentinel, which the bridge's compare
            // recognises as the return; RSP + 8 is 16-aligned.
            Some(_)
                if context.is_return(GuestVa(load(rsp)?), GuestVa(rsp + 8)) == Ok(true)
                    && rsp % 16 == 8 => {}
            // A process entry: argc at an aligned RSP.
            None if rsp.is_multiple_of(16) && load(rsp).is_ok() => {}
            _ => return Err(crate::Error::Stack),
        }
        self.entries += 1;
        Ok(context.args()[0])
    }
}

/// Independent oracle: lays the block out top-down from the aligned stack top,
/// strings first. Returns (rsp, frame bytes).
fn oracle(kind: EntryKind, block: Option<&ArgBlock>, top: u64) -> (u64, Vec<u8>) {
    let mut bytes = Vec::new();
    let mut at = top;
    if let Some(b) = block {
        let mut info = Vec::new();
        let mut offsets = Vec::new();
        for s in b.argv.iter().chain(b.envp) {
            offsets.push(info.len() as u64);
            info.extend_from_slice(s);
            info.push(0);
        }
        let words = 1 + b.argv.len() + 1 + b.envp.len() + 1 + 2 * b.auxv.len() + 2;
        let unpadded = (8 * words + info.len()) as u64;
        let size = unpadded.div_ceil(16) * 16;
        at = top - size;
        let strings = at + 8 * words as u64;
        let mut w = vec![b.argv.len() as u64];
        w.extend(offsets[..b.argv.len()].iter().map(|o| strings + o));
        w.push(0);
        w.extend(offsets[b.argv.len()..].iter().map(|o| strings + o));
        w.push(0);
        for &(k, v) in b.auxv {
            w.extend([k, v]);
        }
        w.extend([0, 0]);
        bytes = w.iter().flat_map(|v| v.to_le_bytes()).collect();
        bytes.extend(info);
        bytes.resize(size as usize, 0);
    }
    if kind == EntryKind::Call {
        at -= 8;
        let mut framed = RETURN_SENTINEL.0.to_le_bytes().to_vec();
        framed.extend(bytes);
        bytes = framed;
    }
    (at, bytes)
}

/// What the tests need from a thread while a context borrows it mutably.
#[derive(Clone, Copy)]
struct Seen {
    stack: ByteRange,
    tp: GuestVa,
}
fn seen(thread: &ThreadBlock) -> Seen {
    Seen {
        stack: thread.stack(),
        tp: thread.tp(),
    }
}
fn top(s: Seen) -> u64 {
    s.stack.start().0 + s.stack.len()
}
fn fill_stack(memory: &Memory, s: Seen) {
    memory
        .write_exact(s.stack.start(), &vec![FILL; s.stack.len() as usize])
        .unwrap();
}
fn stack_unchanged(memory: &Memory, s: Seen) -> bool {
    read(memory, s.stack).iter().all(|&b| b == FILL)
}
const VALUES: [Arg; 6] = [
    Arg::Value(1),
    Arg::Value(2),
    Arg::Value(3),
    Arg::Value(4),
    Arg::Value(5),
    Arg::Value(6),
];
fn request<'a>(kind: EntryKind, args: [Arg; 6], block: Option<ArgBlock<'a>>) -> EntryRequest<'a> {
    EntryRequest {
        target: GuestVa(0x1000_0040),
        kind,
        args,
        block,
    }
}
/// Checks the frame against the oracle, and that nothing below rsp changed.
fn assert_frame(
    memory: &Memory,
    s: Seen,
    context: &EntryContext,
    block: Option<&ArgBlock>,
    kind: EntryKind,
) {
    let (rsp, expected) = oracle(kind, block, top(s));
    assert_eq!(context.rsp().0, rsp);
    assert_eq!(
        context.frame(),
        ByteRange::new(GuestVa(rsp), expected.len() as u64).unwrap()
    );
    assert_eq!(read(memory, context.frame()), expected);
    let stack = s.stack;
    let below = read(memory, stack);
    let used = (rsp - stack.start().0) as usize;
    assert!(
        below[..used].iter().all(|&b| b == FILL),
        "bytes below rsp changed"
    );
    assert_eq!(context.tp(), s.tp);
}

#[test]
fn frame_bytes_and_registers_match_a_hand_written_oracle() {
    let argv: [&[u8]; 2] = [b"a", b"bc"];
    let envp: [&[u8]; 1] = [b"X=1"];
    let block = ArgBlock {
        argv: &argv,
        envp: &envp,
        auxv: &[(6, 0x4000)],
    };
    let args = [
        Arg::Value(2),
        Arg::Argv,
        Arg::Envp,
        Arg::Auxv,
        Arg::Block,
        Arg::Value(7),
    ];
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let mut pool = pool(&memory, 1).unwrap();
        let mut thread = pool.start().unwrap();
        let s = seen(&thread);
        let t = top(s);
        // 10 words (80 bytes) + "a\0bc\0X=1\0" (9) = 89, padded to 96.
        let b = t - 96;
        let words = [2, b + 80, b + 82, 0, b + 85, 0, 6, 0x4000, 0, 0u64];
        let mut block_bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        block_bytes.extend(b"a\0bc\0X=1\0\0\0\0\0\0\0\0");
        assert_eq!(block_bytes.len(), 96);
        for kind in [EntryKind::Process, EntryKind::Call] {
            fill_stack(&memory, s);
            let context = pool
                .prepare_entry(&mut thread, &request(kind, args, Some(block)))
                .unwrap();
            let mut expected = block_bytes.clone();
            let rsp = match kind {
                EntryKind::Process => b,
                EntryKind::Call => {
                    expected.splice(0..0, RETURN_SENTINEL.0.to_le_bytes());
                    b - 8
                }
            };
            assert_eq!(context.rsp(), GuestVa(rsp));
            assert_eq!(read(&memory, context.frame()), expected);
            assert_eq!(context.args(), [2, b + 8, b + 32, b + 48, b, 7]);
            assert_eq!(context.pc(), GuestVa(0x1000_0040));
            assert_frame(&memory, s, &context, Some(&block), kind);
            let mut caller = ModelCaller {
                memory: &memory,
                entries: 0,
            };
            assert_eq!(caller.run(&context), Ok(2));
            assert_eq!(caller.entries, 1);
        }
        pool.exit(thread).unwrap();
        pool.close().unwrap();
        assert_eq!(memory.stats().unwrap(), MemoryStats::default());
    }
}

#[test]
fn rsp_alignment_holds_for_every_block_length_mod_16() {
    let memory = Memory::with_backend(16 << 20, nw_memory::Backend::Model);
    let mut pool = pool(&memory, 1).unwrap();
    let mut thread = pool.start().unwrap();
    let s = seen(&thread);
    let long = [b'x'; 64];
    for kind in [EntryKind::Process, EntryKind::Call] {
        for auxv in 0..3u64 {
            let pairs: Vec<(u64, u64)> = (1..=auxv).map(|k| (k, k * 3)).collect();
            // String bytes 1..=48 (NUL included) cover every residue mod 16
            // three times; the envp count shifts the word count's parity.
            for length in 0..48 {
                for envc in 0..2 {
                    let argv: [&[u8]; 1] = [&long[..length]];
                    let envp: Vec<&[u8]> = vec![b"E"; envc];
                    let block = ArgBlock {
                        argv: &argv,
                        envp: &envp,
                        auxv: &pairs,
                    };
                    fill_stack(&memory, s);
                    let context = pool
                        .prepare_entry(&mut thread, &request(kind, VALUES, Some(block)))
                        .unwrap();
                    let expect = if kind == EntryKind::Call { 8 } else { 0 };
                    assert_eq!(
                        context.rsp().0 % 16,
                        expect,
                        "{kind:?} {length} {auxv} {envc}"
                    );
                    assert_frame(&memory, s, &context, Some(&block), kind);
                    let mut caller = ModelCaller {
                        memory: &memory,
                        entries: 0,
                    };
                    assert_eq!(caller.run(&context), Ok(1));
                }
            }
        }
    }
    // A call without a block pushes only the sentinel.
    fill_stack(&memory, s);
    let context = pool
        .prepare_entry(&mut thread, &request(EntryKind::Call, VALUES, None))
        .unwrap();
    assert_eq!(context.rsp().0 % 16, 8);
    assert_eq!(context.args(), [1, 2, 3, 4, 5, 6]);
    assert_eq!(context.return_to(), Some(RETURN_SENTINEL));
    assert_frame(&memory, s, &context, None, EntryKind::Call);
    pool.exit(thread).unwrap();
}

#[test]
fn caps_and_malformed_requests_reject_before_writing() {
    let memory = Memory::with_backend(16 << 20, nw_memory::Backend::Model);
    let mut pool = pool(&memory, 1).unwrap();
    let mut thread = pool.start().unwrap();
    let s = seen(&thread);
    fill_stack(&memory, s);
    let empty: &[u8] = b"";
    let strings = vec![empty; MAX_ENTRY_STRINGS + 1];
    let pairs = vec![(1, 1); MAX_ENTRY_AUXV + 1];
    let big = vec![b'y'; MAX_ENTRY_FRAME_BYTES as usize];
    // Strings fit the cap alone, but the words push the frame over it.
    let near = vec![b'y'; MAX_ENTRY_FRAME_BYTES as usize - 8];
    // Over the byte cap and containing NUL: the cap is checked first, so the
    // NUL scan never runs past it.
    let mut big_nul = big.clone();
    big_nul[0] = 0;
    let big_list: [&[u8]; 1] = [&big];
    let near_list: [&[u8]; 1] = [&near];
    let big_nul_list: [&[u8]; 1] = [&big_nul];
    let cases: Vec<(EntryKind, [Arg; 6], Option<ArgBlock>, Error)> = vec![
        (
            EntryKind::Process,
            VALUES,
            Some(ArgBlock {
                argv: &strings,
                ..Default::default()
            }),
            Error::Limit,
        ),
        (
            EntryKind::Process,
            VALUES,
            Some(ArgBlock {
                argv: &strings[..MAX_ENTRY_STRINGS / 2 + 1],
                envp: &strings[..MAX_ENTRY_STRINGS / 2],
                auxv: &[],
            }),
            Error::Limit,
        ),
        (
            EntryKind::Process,
            VALUES,
            Some(ArgBlock {
                auxv: &pairs,
                ..Default::default()
            }),
            Error::Limit,
        ),
        (
            EntryKind::Process,
            VALUES,
            Some(ArgBlock {
                argv: &big_list,
                ..Default::default()
            }),
            Error::Limit,
        ),
        (
            EntryKind::Process,
            VALUES,
            Some(ArgBlock {
                argv: &big_nul_list,
                ..Default::default()
            }),
            Error::Limit,
        ),
        (
            EntryKind::Call,
            VALUES,
            Some(ArgBlock {
                envp: &near_list,
                ..Default::default()
            }),
            Error::Limit,
        ),
        (
            EntryKind::Process,
            VALUES,
            Some(ArgBlock {
                argv: &[b"a\0b"],
                ..Default::default()
            }),
            Error::Entry,
        ),
        (
            EntryKind::Process,
            VALUES,
            Some(ArgBlock {
                auxv: &[(3, 1), (0, 9)],
                ..Default::default()
            }),
            Error::Entry,
        ),
        (EntryKind::Process, VALUES, None, Error::Entry),
        (
            EntryKind::Call,
            [
                Arg::Value(0),
                Arg::Argv,
                Arg::Value(0),
                Arg::Value(0),
                Arg::Value(0),
                Arg::Value(0),
            ],
            None,
            Error::Entry,
        ),
        (EntryKind::Call, [Arg::Block; 6], None, Error::Entry),
    ];
    for (i, (kind, args, block, error)) in cases.into_iter().enumerate() {
        assert_eq!(
            pool.prepare_entry(&mut thread, &request(kind, args, block))
                .err(),
            Some(error),
            "case {i}"
        );
        assert!(stack_unchanged(&memory, s), "case {i} wrote");
    }
    // Exactly at the caps is accepted.
    let ok = ArgBlock {
        argv: &strings[..MAX_ENTRY_STRINGS],
        auxv: &pairs[..MAX_ENTRY_AUXV],
        ..Default::default()
    };
    let context = pool
        .prepare_entry(&mut thread, &request(EntryKind::Call, VALUES, Some(ok)))
        .unwrap();
    // 8 + round_up(8 * (1,024 + 2 * 64 + 5) + 1,024, 16): one write.
    assert_eq!(context.frame().len(), 10_296);
    assert_frame(&memory, s, &context, Some(&ok), EntryKind::Call);
    pool.exit(thread).unwrap();
}

#[test]
fn frames_larger_than_the_stack_window_reject() {
    let memory = Memory::with_backend(16 << 20, nw_memory::Backend::Model);
    let mut pool = pool(&memory, 1).unwrap();
    let mut thread = pool.start().unwrap();
    let s = seen(&thread);
    let stack = thread.stack().len();
    // One argv string: 48 bytes of words + (length + 1) string bytes.
    let exact = vec![b'z'; (stack - 48 - 1) as usize];
    let block = ArgBlock {
        argv: &[&exact],
        ..Default::default()
    };
    fill_stack(&memory, s);
    let context = pool
        .prepare_entry(
            &mut thread,
            &request(EntryKind::Process, VALUES, Some(block)),
        )
        .unwrap();
    assert_eq!(context.rsp(), s.stack.start());
    assert_frame(&memory, s, &context, Some(&block), EntryKind::Process);
    // The pushed sentinel needs 8 more bytes than the window has.
    fill_stack(&memory, s);
    assert_eq!(
        pool.prepare_entry(&mut thread, &request(EntryKind::Call, VALUES, Some(block)))
            .err(),
        Some(Error::Stack)
    );
    let over = vec![b'z'; exact.len() + 1];
    let block = ArgBlock {
        argv: &[&over],
        ..Default::default()
    };
    assert_eq!(
        pool.prepare_entry(
            &mut thread,
            &request(EntryKind::Process, VALUES, Some(block))
        )
        .err(),
        Some(Error::Stack)
    );
    assert!(stack_unchanged(&memory, s));
    pool.exit(thread).unwrap();
}

#[test]
fn tp_self_pointer_reads_back_as_tp_and_stale_threads_reject() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let mut pool = pool(&memory, 2).unwrap();
        let mut threads = [pool.start().unwrap(), pool.start().unwrap()];
        for thread in &mut threads {
            let tp = thread.tp();
            let context = pool
                .prepare_entry(thread, &request(EntryKind::Call, VALUES, None))
                .unwrap();
            assert_eq!(context.tp(), tp);
            let mut bytes = [0; 8];
            memory
                .read_exact(GuestVa(context.tp().0 + SELF_POINTER), &mut bytes)
                .unwrap();
            assert_eq!(u64::from_le_bytes(bytes), context.tp().0);
            let mut caller = ModelCaller {
                memory: &memory,
                entries: 0,
            };
            assert_eq!(caller.run(&context), Ok(1));
        }
        assert_ne!(threads[0].tp(), threads[1].tp());
        // A scribbled self-pointer is observed by the model, not hidden.
        memory.write_exact(threads[0].tp(), &[0; 8]).unwrap();
        let context = pool
            .prepare_entry(&mut threads[0], &request(EntryKind::Call, VALUES, None))
            .unwrap();
        let mut caller = ModelCaller {
            memory: &memory,
            entries: 0,
        };
        assert_eq!(caller.run(&context), Err(crate::Error::Range));

        let other_memory = Memory::with_backend(16 << 20, backend);
        let mut other = self::pool(&other_memory, 1).unwrap();
        let mut foreign = other.start().unwrap();
        assert_eq!(
            pool.prepare_entry(&mut foreign, &request(EntryKind::Call, VALUES, None))
                .err(),
            Some(Error::StaleThread)
        );
        other.exit(foreign).unwrap();
        for thread in threads {
            pool.exit(thread).unwrap();
        }
    }
}

#[test]
fn injected_write_failure_leaves_no_partial_frame() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(16 << 20, backend);
        let mut pool = pool(&memory, 1).unwrap();
        let mut thread = pool.start().unwrap();
        let s = seen(&thread);
        fill_stack(&memory, s);
        let argv: [&[u8]; 2] = [b"one", b"two"];
        let block = ArgBlock {
            argv: &argv,
            ..Default::default()
        };
        let request = request(EntryKind::Process, VALUES, Some(block));
        let port = Faulty::new(&memory, 0, false);
        assert_eq!(
            pool.prepare_entry_with(&port, &mut thread, &request).err(),
            Some(Error::Memory(MemoryError::Host(-7)))
        );
        assert!(stack_unchanged(&memory, s));
        // The retry writes exactly once.
        let port = Faulty::new(&memory, 1, false);
        let context = pool
            .prepare_entry_with(&port, &mut thread, &request)
            .unwrap();
        assert_frame(&memory, s, &context, Some(&block), EntryKind::Process);
        pool.exit(thread).unwrap();
    }
}

#[test]
fn sixty_four_concurrent_contexts_are_isolated() {
    for backend in BACKENDS {
        let memory = Memory::with_backend(64 << 20, backend);
        let mut pool = pool(&memory, 64).unwrap();
        let mut threads: Vec<_> = (0..64).map(|_| pool.start().unwrap()).collect();
        let names: Vec<Vec<u8>> = (0..64)
            .map(|i| vec![b'a' + (i % 26) as u8; i + 1])
            .collect();
        let barrier = Barrier::new(64);
        let shared = &pool;
        std::thread::scope(|scope| {
            for (i, thread) in threads.iter_mut().enumerate() {
                let (memory, barrier, name) = (&memory, &barrier, &names[i]);
                scope.spawn(move || {
                    let argv: [&[u8]; 1] = [name];
                    let pairs = [(i as u64 + 1, i as u64)];
                    let block = ArgBlock {
                        argv: &argv,
                        envp: &[],
                        auxv: &pairs,
                    };
                    let kind = if i % 2 == 0 {
                        EntryKind::Call
                    } else {
                        EntryKind::Process
                    };
                    let args = [
                        Arg::Value(i as u64),
                        Arg::Argv,
                        Arg::Block,
                        Arg::Auxv,
                        Arg::Envp,
                        Arg::Value(!0),
                    ];
                    let s = seen(thread);
                    barrier.wait();
                    for _ in 0..4 {
                        let context = shared
                            .prepare_entry(thread, &request(kind, args, Some(block)))
                            .unwrap();
                        assert_eq!(context.args()[0], i as u64);
                        assert_eq!(context.tp(), s.tp);
                        let (_, expected) = oracle(kind, Some(&block), top(s));
                        assert_eq!(read(memory, context.frame()), expected);
                        let mut caller = ModelCaller { memory, entries: 0 };
                        assert_eq!(caller.run(&context), Ok(i as u64));
                    }
                });
            }
        });
        // Every frame and every TLS self-pointer is still the owner's.
        for (i, thread) in threads.iter().enumerate() {
            let argv: [&[u8]; 1] = [&names[i]];
            let pairs = [(i as u64 + 1, i as u64)];
            let block = ArgBlock {
                argv: &argv,
                envp: &[],
                auxv: &pairs,
            };
            let kind = if i % 2 == 0 {
                EntryKind::Call
            } else {
                EntryKind::Process
            };
            let (rsp, expected) = oracle(kind, Some(&block), top(seen(thread)));
            let range = ByteRange::new(GuestVa(rsp), expected.len() as u64).unwrap();
            assert_eq!(read(&memory, range), expected);
            let tcb = read(&memory, ByteRange::new(thread.tp(), 8).unwrap());
            assert_eq!(word(&tcb, 0), thread.tp().0);
        }
        for thread in threads {
            pool.exit(thread).unwrap();
        }
        pool.close().unwrap();
        assert_eq!(memory.stats().unwrap(), MemoryStats::default());
    }
}

/// The FreeBSD amd64 process start, checked against its source: `exec_setregs`
/// sets `rsp = ((stack - 8) & !0xF) + 8` and `rdi = stack` (the argc word), and
/// `rtld_start` passes the exit procedure in RSI. Here: a call entry with the
/// block address in RDI and the exit value in RSI.
#[test]
fn call_entry_with_block_in_rdi_matches_the_freebsd_amd64_start() {
    const EXIT: u64 = 0x1000_2000;
    let memory = Memory::with_backend(16 << 20, nw_memory::Backend::Model);
    let mut pool = pool(&memory, 1).unwrap();
    let mut thread = pool.start().unwrap();
    let s = seen(&thread);
    let argv: [&[u8]; 1] = [b"prog"];
    let envp: [&[u8]; 1] = [b"K=V"];
    let block = ArgBlock {
        argv: &argv,
        envp: &envp,
        auxv: &[(6, 0x4000)],
    };
    fill_stack(&memory, s);
    let start = EntryRequest::freebsd_amd64_process(GuestVa(0x1000_0040), block, EXIT);
    assert_eq!(start.kind, EntryKind::Call);
    let context = pool.prepare_entry(&mut thread, &start).unwrap();
    let [rdi, rsi, ..] = context.args();
    let rsp = context.rsp().0;
    assert_eq!(rdi, rsp + 8);
    assert!(rdi.is_multiple_of(16));
    assert_eq!(rsp, ((rdi - 8) & !0xf) + 8);
    assert_eq!(rsi, EXIT);
    assert_eq!(context.args()[2..], [0; 4]);
    assert_eq!(context.pc(), GuestVa(0x1000_0040));
    let argc = read(&memory, ByteRange::new(GuestVa(rdi), 8).unwrap());
    assert_eq!(word(&argc, 0), 1);
    assert_frame(&memory, s, &context, Some(&block), EntryKind::Call);
    pool.exit(thread).unwrap();
}

/// The bridge's return check: only the sentinel, only for a call entry.
#[test]
fn only_the_sentinel_of_a_call_entry_is_a_return() {
    let memory = Memory::with_backend(16 << 20, nw_memory::Backend::Model);
    let mut pool = pool(&memory, 1).unwrap();
    let mut thread = pool.start().unwrap();
    let argv: [&[u8]; 1] = [b"p"];
    let block = ArgBlock {
        argv: &argv,
        ..ArgBlock::default()
    };
    {
        let call = pool
            .prepare_entry(&mut thread, &request(EntryKind::Call, VALUES, None))
            .unwrap();
        let balanced = GuestVa(call.rsp().0 + 8);
        assert_eq!(call.is_return(RETURN_SENTINEL, balanced), Ok(true));
        // The sentinel with an unbalanced stack is a typed fault.
        for rsp in [call.rsp().0, call.rsp().0 + 16, call.rsp().0 - 8, 0] {
            assert_eq!(
                call.is_return(RETURN_SENTINEL, GuestVa(rsp)),
                Err(Error::UnbalancedReturn),
                "{rsp:#x}"
            );
        }
        for other in [
            0,
            1,
            call.rsp().0,
            call.pc().0,
            RETURN_SENTINEL.0 - 1,
            u64::MAX,
        ] {
            assert_eq!(
                call.is_return(GuestVa(other), balanced),
                Ok(false),
                "{other:#x}"
            );
        }
    }
    let process = pool
        .prepare_entry(
            &mut thread,
            &request(EntryKind::Process, VALUES, Some(block)),
        )
        .unwrap();
    let after = GuestVa(process.rsp().0 + 8);
    assert_eq!(process.is_return(RETURN_SENTINEL, after), Ok(false));
    pool.exit(thread).unwrap();
}
