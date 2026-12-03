//! Disposable worker: authored diagnostics only, no executable-file argument.
#[cfg(all(windows, target_arch = "x86_64"))]
fn main() {
    if let Err(error) = worker() {
        eprintln!("{}", error.code());
        std::process::exit(1);
    }
}
#[cfg(not(all(windows, target_arch = "x86_64")))]
fn main() {
    eprintln!("unsupported-host");
    std::process::exit(2);
}

/// The longest the probe waits for any one event (a worker reaching its
/// first import, a quiescence): microseconds normally, so this only bounds
/// a failure, and a loaded machine never reaches it. It stays below the
/// process tests' 120 s deadline, so the probe reports its own error first.
#[cfg(all(windows, target_arch = "x86_64"))]
const WAIT: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(all(windows, target_arch = "x86_64"))]
fn worker() -> Result<(), nw_exec::Error> {
    use nw_exec::{Error, Runtime, audit, fixture as f};
    use nw_host::fault::FaultHandler;
    use nw_memory::{ByteRange, GuestVa, MemoryStats, Protection};
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Instant,
    };
    let handler = FaultHandler::install().map_err(|_| Error::Host)?;
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("illegal" | "access" | "divide" | "stack") => {
            let mode = args[0].clone();
            std::thread::Builder::new()
                .stack_size(1 << 20)
                .spawn(move || fault_probe(&mode))
                .map_err(|_| Error::Thread)?
                .join()
                .map_err(|_| Error::Thread)?;
            return Err(Error::Host);
        }
        Some("hang") => {
            use std::io::Write;
            println!("ready");
            std::io::stdout().flush().map_err(|_| Error::Host)?;
            loop {
                std::thread::park();
            }
        }
        Some("bench") => {
            bench()?;
            return handler.close().map_err(|_| Error::Host);
        }
        Some("suite" | "loops" | "imports") => {}
        _ => return Err(Error::UnsupportedInstruction),
    }
    let rounds = args
        .get(1)
        .map(|s| s.parse::<usize>().map_err(|_| Error::Limit))
        .transpose()?
        .unwrap_or(1);
    if !(1..=100).contains(&rounds) {
        return Err(Error::Limit);
    }
    if args[0] == "loops" {
        loops(rounds)?;
        return handler.close().map_err(|_| Error::Host);
    }
    if args[0] == "imports" {
        imports(rounds)?;
        return handler.close().map_err(|_| Error::Host);
    }
    let functions = vec![
        f::service_function(f::TEXT),
        f::callback(),
        f::sum_arguments(),
        f::clobber(),
        f::redzone(),
        vec![0x48, 0x89, 0xe0, 0x83, 0xe0, 0x0f, 0xc3],
        f::tls_load(),
        f::tls_after_service(f::TEXT + 7 * 4096),
        f::tls_preserves_arguments(),
        f::tls_preserves_flags(),
        vec![0x64, 0x48, 0x8b, 0x04, 0x25, 0xc8, 0xff, 0xff, 0xff, 0xc3],
        vec![
            0x48, 0x83, 0xec, 8, 0x64, 0x48, 0x8b, 0x04, 0x25, 0xc0, 0xff, 0xff, 0xff, 0x48, 0x83,
            0xc4, 8, 0xc3,
        ],
        // mov edi, 99 (no such service); call service; mov eax, 42; ret
        [
            &[0xbf, 99, 0, 0, 0][..],
            &f::service_function(f::TEXT + 12 * 4096 + 5)[..14],
            &[0xb8, 42, 0, 0, 0, 0xc3],
        ]
        .concat(),
    ];
    let (program, declarations) = f::load(&functions)?;
    let memory = program.memory();
    let data = &program.modules()[0].segments()[2];
    let alias = memory.map(
        ByteRange::new(GuestVa(0x400000), 64)?,
        data.backing(),
        0,
        Protection::ReadWrite,
    )?;
    let baseline = memory.stats()?;
    let runtime = Runtime::new(audit(&program, &declarations)?)?;
    let run = |index: usize, args, seed: u64| {
        runtime.run(
            declarations[index].address,
            args,
            &seed.to_le_bytes(),
            Arc::new(AtomicBool::new(false)),
        )
    };
    let check = |actual, expected| {
        if actual == expected {
            Ok(())
        } else {
            Err(Error::Host)
        }
    };
    // Two runtimes over one Memory: while the first holds TLS slot 0, the
    // second's slot 0 must map elsewhere and still see its own template.
    let second = Runtime::new(audit(&program, &declarations)?)?;
    let cancel = Arc::new(AtomicBool::new(false));
    std::thread::scope(|scope| -> Result<(), Error> {
        let held = {
            let cancel = cancel.clone();
            let runtime = &runtime;
            let entry = declarations[0].address;
            scope.spawn(move || runtime.run(entry, [6, 0, 0, 0, 0, 0], &[], cancel))
        };
        let deadline = Instant::now() + WAIT;
        while runtime.import_calls() == 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let entered = runtime.import_calls() != 0;
        let other = second.run(
            declarations[6].address,
            [0; 6],
            &7u64.to_le_bytes(),
            Arc::new(AtomicBool::new(false)),
        );
        cancel.store(true, Ordering::Release);
        let held = held.join().map_err(|_| Error::Thread)?;
        if !entered || other != Ok(7) || held != Err(Error::Cancelled) {
            return Err(Error::Host);
        }
        Ok(())
    })?;
    second.close()?;
    runtime.check_host_preservation(declarations[3].address)?;
    // A failed service is the run's error, reported before the sentinel result.
    if runtime.check_host_preservation(declarations[12].address) != Err(Error::MissingImport) {
        return Err(Error::Host);
    }
    runtime.check_guest_preservation(declarations[0].address, declarations[1].address)?;
    runtime.check_tls_preservation(declarations[6].address)?;
    check(run(6, [0; 6], 42)?, 42)?;
    check(run(8, [1, 2, 3, 4, 5, 6], 21)?, 42)?;
    check(run(9, [0; 6], 41)?, 42)?;
    check(run(10, [0; 6], 42)?, 0)?;
    check(run(11, [0; 6], 42)?, 42)?;
    check(run(2, [1, 2, 3, 4, 5, 6], 0)?, 21)?;
    check(run(4, [0; 6], 0)?, 42)?;
    check(run(5, [0; 6], 0)?, 8)?;
    check(run(0, [2, 25, declarations[1].address.0, 0, 0, 0], 0)?, 42)?;
    check(run(0, [3, f::DATA, 0x12345678, 0, 0, 0], 0)?, 0x12345678)?;
    let mut visible = [0; 8];
    memory.read_exact(alias.range().start(), &mut visible)?;
    check(u64::from_le_bytes(visible), 0x12345678)?;
    check(run(0, [4, 0x400000, 0, 0, 0, 0], 0)?, 0x12345678)?;
    check(run(0, [7, 0, 0, 0, 0, 0], 99)?, 0)?;
    // The TLS service reads only TP-64..=TP-8, the 64-byte block below TP.
    check(run(0, [8, -64i64 as u64, 0, 0, 0, 0], 99)?, 99)?;
    check(run(0, [8, -8i64 as u64, 0, 0, 0, 0], 99)?, 0)?;
    for offset in [-72i64, -65, -7, 0] {
        if run(0, [8, offset as u64, 0, 0, 0, 0], 99) != Err(Error::Range) {
            return Err(Error::Host);
        }
    }
    if run(0, [5, 0, 0, 0, 0, 0], 0) != Err(Error::ImportPanic) {
        return Err(Error::Host);
    }
    if run(0, [2, 2, declarations[0].address.0, 0, 0, 0], 0) != Err(Error::Reentry) {
        return Err(Error::Host);
    }
    if run(0, [4, 0, 0, 0, 0, 0], 0) != Err(Error::Memory(nw_memory::Error::OutOfBounds)) {
        return Err(Error::Host);
    }
    // Code and import slot mutations through aliases cannot invalidate RX code.
    if memory.write_exact(GuestVa(f::GOT), &[0]) != Err(nw_memory::Error::Busy) {
        return Err(Error::Host);
    }
    for _ in 0..rounds {
        // Hold every worker inside a real import so peak TLS ownership is
        // observable, rather than relying on scheduler timing for overlap.
        for count in [1, 8, 64] {
            let cancel = Arc::new(AtomicBool::new(false));
            let before = runtime.import_calls();
            std::thread::scope(|scope| -> Result<(), Error> {
                let mut workers = Vec::new();
                for _ in 0..count {
                    let cancel = cancel.clone();
                    let runtime = &runtime;
                    let entry = declarations[0].address;
                    workers.push(
                        scope.spawn(move || runtime.run(entry, [6, 0, 0, 0, 0, 0], &[], cancel)),
                    );
                }
                let deadline = Instant::now() + WAIT;
                while runtime.import_calls() < before + count as u64 && Instant::now() < deadline {
                    std::thread::yield_now();
                }
                let entered = runtime.import_calls() == before + count as u64;
                let peak = memory.stats();
                let capped = count != 64
                    || runtime.run(declarations[0].address, [0; 6], &[], cancel.clone())
                        == Err(Error::Limit);
                // Release workers on every outcome before inspecting assertions.
                cancel.store(true, Ordering::Release);
                for worker in workers {
                    if worker.join().map_err(|_| Error::Thread)? != Err(Error::Cancelled) {
                        return Err(Error::Host);
                    }
                }
                let peak = peak?;
                if !entered
                    || !capped
                    || peak.logical_bytes != baseline.logical_bytes + count * 64
                    || peak.backings != baseline.backings + count
                    || peak.mappings != baseline.mappings + count
                {
                    return Err(Error::Host);
                }
                Ok(())
            })?;
            if memory.stats()? != baseline {
                return Err(Error::Host);
            }
        }
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| -> Result<(), Error> {
            let mut workers = Vec::new();
            for i in 0..8u64 {
                let barrier = &barrier;
                let run = &run;
                workers.push(scope.spawn(move || {
                    barrier.wait();
                    run(7, [1, 1, 0, 0, 0, 0], i * 100)
                }));
            }
            for (i, worker) in workers.into_iter().enumerate() {
                check(
                    worker.join().map_err(|_| Error::Thread)??,
                    i as u64 * 100 + 1,
                )?;
            }
            Ok(())
        })?;
        let cancel = Arc::new(AtomicBool::new(false));
        let before = runtime.import_calls();
        std::thread::scope(|scope| -> Result<(), Error> {
            let cancel2 = cancel.clone();
            let runtime = &runtime;
            let signal = scope.spawn(move || {
                let deadline = Instant::now() + WAIT;
                while runtime.import_calls() == before && Instant::now() < deadline {
                    std::thread::yield_now();
                }
                let entered = runtime.import_calls() > before;
                cancel2.store(true, Ordering::Release);
                entered
            });
            if runtime.run(declarations[0].address, [6, 0, 0, 0, 0, 0], &[], cancel)
                != Err(Error::Cancelled)
            {
                return Err(Error::Host);
            }
            if !signal.join().map_err(|_| Error::Thread)? {
                return Err(Error::Host);
            }
            Ok(())
        })?;
        if memory.stats()? != baseline {
            return Err(Error::Host);
        }
    }
    runtime.close()?;
    memory.write_exact(GuestVa(f::GOT), &[0])?;
    memory.shutdown()?;
    if memory.stats()? != MemoryStats::default() {
        return Err(Error::Host);
    }
    handler.close().map_err(|_| Error::Host)?;
    println!(
        "suite passed rounds={rounds} return=42 args=21 callback=42 redzone=42 alignment=8 tls_threads=8 cleanup=0"
    );
    Ok(())
}

/// Raises the named native fault. `worker` installs the fatal handler first,
/// so each mode ends this process with that fault's category.
#[cfg(all(windows, target_arch = "x86_64"))]
fn fault_probe(mode: &str) {
    // SAFETY: `asm!` needs the code to obey its options and declared operands.
    // Each block writes only the registers it declares, and `nostack` blocks
    // do not touch the stack. A `noreturn` block must never fall through:
    // `ud2` always raises an illegal-instruction exception and the stack loop
    // has no exit. Execution never resumes after any of these faults: the
    // handler that `worker` installed is this program's only exception
    // handler, and it terminates the process.
    unsafe {
        match mode {
            "illegal" => std::arch::asm!("ud2", options(noreturn)),
            "access" => {
                std::arch::asm!("xor rax,rax", "mov rax,[rax]", out("rax") _, options(nostack))
            }
            "divide" => {
                std::arch::asm!("xor ecx,ecx", "xor edx,edx", "mov eax,1", "div ecx", out("rax") _,out("rcx") _,out("rdx") _, options(nostack))
            }
            "stack" => std::arch::asm!(
                "2:",
                "sub rsp,4096",
                "mov byte ptr [rsp],0",
                "jmp 2b",
                options(noreturn)
            ),
            _ => {}
        }
    }
}

/// Authored loops with inserted safepoint polls and no import inside the loop:
/// exact counts, register/flag/XMM preservation, cancellation, and stops by a
/// coordinator (three quiesce/resume rounds then cancel, cancel while running,
/// close while parked).
#[cfg(all(windows, target_arch = "x86_64"))]
fn loops(rounds: usize) -> Result<(), nw_exec::Error> {
    use nw_exec::coordinator::{AddressMode, Coordinator, ModelPort};
    use nw_exec::{Error, Runtime, audit, fixture as f};
    use nw_memory::{Backend, ByteRange, GuestVa, Memory, MemoryStats, Protection};
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };
    const LONG: Duration = WAIT;
    let at = |index: u64| f::TEXT + index * 4096;
    // Spin variant v (0: depth 0, 1: depth 8, 2 and 3: the same after an
    // import, so a driver can see it start) of back-edge form EDGES[e]: the
    // `Jnz` spins are functions 4 to 7, the other forms 21 to 32.
    let spin_at = |e: usize, v: usize| if e == 0 { 4 + v } else { 17 + 4 * e + v };
    let mut functions = vec![
        f::counted_loop(false, false),
        f::counted_loop(false, true),
        f::counted_loop(true, false),
        f::counted_loop(true, true),
        f::spin(at(4), false, false, f::Edge::Jnz),
        f::spin(at(5), true, false, f::Edge::Jnz),
        f::spin(at(6), false, true, f::Edge::Jnz),
        f::spin(at(7), true, true, f::Edge::Jnz),
        f::poll_preserves_flags(),
        f::poll_preserves_arguments(),
        f::service_then_spin(at(10)),
        f::service_twice(at(11)),
        f::tls_then_write(at(12), None),
        f::write_data(at(13)),
        f::tls_then_write(at(14), Some(at(13))),
        // Unconditional back-edges with forward exits, then their polls'
        // preservation fixtures (#63).
        f::jmp_counted_loop(false, false),
        f::jmp_counted_loop(false, true),
        f::jmp_counted_loop(true, false),
        f::jmp_counted_loop(true, true),
        f::jmp_poll_preserves_flags(),
        f::jmp_poll_preserves_arguments(),
    ];
    for (e, edge) in f::EDGES.into_iter().enumerate().skip(1) {
        for v in 0..4 {
            let index = spin_at(e, v);
            assert_eq!(index, functions.len(), "spin_at must match the push order");
            functions.push(f::spin(at(index as u64), v % 2 == 1, v >= 2, edge));
        }
    }
    // JMPs taken with ZF set (back-edge, forward): functions 33 and 34.
    let zf = functions.len();
    functions.push(f::jmp_with_zf_set());
    functions.push(f::forward_jmp_with_zf_set());
    let (program, declarations) = f::load(&functions)?;
    let memory = program.memory();
    let baseline = memory.stats()?;
    let runtime = Runtime::new(audit(&program, &declarations)?)?;
    let ensure = |ok: bool| if ok { Ok(()) } else { Err(Error::Host) };
    let idle = || Arc::new(AtomicBool::new(false));
    // The coordinator's model port has its own Memory: the native runtime's
    // guest memory is not routed through a port in this slice.
    let model = Memory::with_backend(1 << 20, Backend::Model);
    let data = model.allocate(4096)?;
    let range = ByteRange::new(GuestVa(0x10000), 4096)?;
    model.map(range, data, 0, Protection::ReadWrite)?;
    // The guest entry RSP of participant runs. No run here posts a request,
    // so nothing is copied there.
    let stack = GuestVa(0x10ff8);
    // The longest quiescence of a running loop, start to every participant
    // parked: evidence for the bound, which `quiesce(LONG)` enforces.
    let slowest = std::cell::Cell::new(Duration::ZERO);
    for round in 0..rounds {
        // Exact counts on the poll's fast path: no slow poll is taken. Each
        // `JMP` loop (15 to 18) returns what its `Jnz` twin (0 to 3) does.
        let polls = runtime.safepoint_polls();
        for (index, entry) in declarations[..4].iter().enumerate() {
            let twin = declarations[15 + index].address;
            for n in [1u64, 1000, 1_000_000] {
                let value = runtime.run(entry.address, [n, 0, 0, 0, 0, 0], &[], idle())?;
                let jmp = runtime.run(twin, [n, 0, 0, 0, 0, 0], &[], idle())?;
                ensure(value == 3 * n && jmp == value)?;
            }
        }
        // A JMP is unconditional: taken with ZF set, back and forward.
        let back = runtime.run(declarations[zf].address, [0; 6], &[], idle())?;
        let forward = runtime.run(declarations[zf + 1].address, [0; 6], &[], idle())?;
        ensure(back == 9 && forward == 0)?;
        ensure(runtime.safepoint_polls() == polls)?;
        // Three slow polls per forced check, none on the fast path: `Jnz`
        // back-edges, then `JMP` back-edges and a conditional self-loop.
        runtime.check_poll_preservation(declarations[8].address, declarations[9].address)?;
        ensure(runtime.safepoint_polls() == polls + 9)?;
        runtime.check_poll_preservation(declarations[19].address, declarations[20].address)?;
        ensure(runtime.safepoint_polls() == polls + 18)?;
        // Cancellation stops an entered loop of every form at its next poll
        // (depth 0 and 8).
        let entered: Vec<_> = (0..f::EDGES.len())
            .flat_map(|e| [spin_at(e, 2), spin_at(e, 3)])
            .map(|index| declarations[index])
            .collect();
        for entry in &entered {
            let cancel = idle();
            let (calls, polls) = (runtime.import_calls(), runtime.safepoint_polls());
            let (entered, result) = std::thread::scope(|scope| {
                let worker = {
                    let cancel = cancel.clone();
                    let runtime = &runtime;
                    scope.spawn(move || runtime.run(entry.address, [0; 6], &[], cancel))
                };
                let deadline = Instant::now() + LONG;
                while runtime.import_calls() == calls && Instant::now() < deadline {
                    std::thread::yield_now();
                }
                let entered = runtime.import_calls() == calls + 1;
                cancel.store(true, Ordering::Release);
                (entered, worker.join().map_err(|_| Error::Thread))
            });
            ensure(entered && result? == Err(Error::Cancelled))?;
            ensure(runtime.safepoint_polls() == polls + 1)?;
        }
        // A coordinator stops a loop that makes no import: three quiesce and
        // resume rounds then cancel while sealed, cancel while running, and
        // close while parked, for every back-edge form. Alternate depth 0
        // and depth 8 loops.
        let ends = [(3, 0), (0, 1), (0, 2)];
        for (e, (resumes, ending)) in (0..f::EDGES.len()).flat_map(|e| ends.map(|end| (e, end))) {
            let spin = declarations[spin_at(e, round % 2)].address;
            let port = ModelPort::new(model.clone());
            let coordinator = Coordinator::start(port, AddressMode::CheckedTranslated)?;
            let participant = coordinator.enter()?;
            let polls = runtime.safepoint_polls();
            std::thread::scope(|scope| -> Result<(), Error> {
                let runtime = &runtime;
                let worker = scope
                    .spawn(move || runtime.run_participant(spin, [0; 6], &[], participant, stack));
                let stop = || {
                    let start = Instant::now();
                    let quiesced = coordinator.quiesce(LONG);
                    slowest.set(slowest.get().max(start.elapsed()));
                    quiesced.and_then(|q| coordinator.seal(q).map_err(|e| e.1))
                };
                let mut driven = Ok(());
                for resume in 0..resumes {
                    driven = stop().and_then(|sealed| {
                        // Parked at a poll: exactly one slow poll per stop.
                        ensure(runtime.safepoint_polls() == polls + resume + 1)?;
                        coordinator.resume(sealed).map_err(|e| e.1)
                    });
                    if driven.is_err() {
                        break;
                    }
                }
                let mut sealed = None;
                if driven.is_ok() {
                    match ending {
                        0 => match stop() {
                            Ok(stopped) => sealed = Some(stopped),
                            Err(error) => driven = Err(error),
                        },
                        1 => {}
                        _ => driven = stop().and_then(|s| coordinator.close(s).map_err(|e| e.1)),
                    }
                }
                // Cancels (endings 0 and 1) and releases the worker on every
                // outcome before checking results. A closed session stays
                // Closed: the parked participant sees the close first.
                coordinator.cancel();
                let result = worker.join().map_err(|_| Error::Thread)?;
                if let Some(sealed) = sealed {
                    driven = coordinator.close(sealed).map_err(|e| e.1);
                }
                driven?;
                let expected = if ending == 2 {
                    Error::Closed
                } else {
                    Error::Cancelled
                };
                ensure(result == Err(expected))?;
                // Cancel while running (ending 1) may land before entry: the
                // pre-entry stack check then ends the run with `Cancelled`
                // before any guest code, with no poll.
                let taken = runtime.safepoint_polls() - polls;
                ensure(taken == resumes + 1 || (ending == 1 && taken == 0))?;
                ensure(coordinator.failure().is_none())
            })?;
        }
        // A sticky import error (or import panic) leaves the frame at the poll
        // after the import, before the spin that follows it.
        for (operation, error) in [(99, Error::MissingImport), (5, Error::ImportPanic)] {
            let (calls, polls) = (runtime.import_calls(), runtime.safepoint_polls());
            let result = runtime.run(
                declarations[10].address,
                [operation, 0, 0, 0, 0, 0],
                &[],
                idle(),
            );
            ensure(result == Err(error))?;
            ensure(runtime.import_calls() == calls + 1 && runtime.safepoint_polls() == polls + 1)?;
        }
        // A TLS load fails: the guest is held at its first poll while its TLS
        // block is made inaccessible. The service call after the failed load,
        // a write or a callback that writes, has no effect and the run returns
        // the TLS error. Two service entries in all, the TLS load and that
        // call: the callback, which would make a third, never runs.
        for index in [12, 14] {
            let calls = runtime.import_calls();
            memory.write_exact(GuestVa(f::DATA), &0u64.to_le_bytes())?;
            let port = ModelPort::new(model.clone());
            let coordinator = Coordinator::start(port, AddressMode::CheckedTranslated)?;
            let participant = coordinator.enter()?;
            std::thread::scope(|scope| -> Result<(), Error> {
                // Request the stop first, so the guest parks at its first poll.
                let quiesced = scope.spawn(|| coordinator.quiesce(LONG));
                while !coordinator.wait_for_request(LONG)? {}
                let runtime = &runtime;
                let entry = declarations[index].address;
                let worker = scope
                    .spawn(move || runtime.run_participant(entry, [0; 6], &[], participant, stack));
                let sealed = quiesced
                    .join()
                    .map_err(|_| Error::Thread)
                    .and_then(|q| q)
                    .and_then(|q| coordinator.seal(q).map_err(|e| e.1));
                // The parked run's TLS block: worker slot 0 of the first window.
                let blocked = ByteRange::new(GuestVa(0x60000000), 64)
                    .and_then(|range| memory.resolve(range))
                    .and_then(|mapping| memory.protect(mapping, Protection::None));
                // Release the worker on every outcome before checking results.
                let resumed = match sealed {
                    Ok(sealed) if blocked.is_ok() => coordinator.resume(sealed).map_err(|e| e.1),
                    Ok(sealed) => {
                        coordinator.cancel();
                        coordinator.close(sealed).map_err(|e| e.1)
                    }
                    Err(error) => {
                        coordinator.cancel();
                        Err(error)
                    }
                };
                let result = worker.join().map_err(|_| Error::Thread)?;
                blocked?;
                resumed?;
                ensure(result == Err(Error::Memory(nw_memory::Error::Permission)))?;
                let sealed = coordinator
                    .seal(coordinator.quiesce(LONG)?)
                    .map_err(|e| e.1)?;
                coordinator.close(sealed).map_err(|e| e.1)
            })?;
            let mut data = [0; 8];
            memory.read_exact(GuestVa(f::DATA), &mut data)?;
            ensure(u64::from_le_bytes(data) == 0 && runtime.import_calls() == calls + 2)?;
        }
        let port = ModelPort::new(model.clone());
        let coordinator = Coordinator::start(port, AddressMode::CheckedTranslated)?;
        // A participant whose run returns, or fails before entering guest
        // code, exits: the next quiescence succeeds with an empty roster.
        let counted = declarations[0].address;
        let value = runtime.run_participant(
            counted,
            [1000, 0, 0, 0, 0, 0],
            &[],
            coordinator.enter()?,
            stack,
        );
        ensure(value == Ok(3000))?;
        let failed =
            runtime.run_participant(counted, [0; 6], &[0; 65], coordinator.enter()?, stack);
        ensure(failed == Err(Error::Limit))?;
        let missing = runtime.run_participant(GuestVa(1), [0; 6], &[], coordinator.enter()?, stack);
        ensure(missing == Err(Error::MissingFunction))?;
        let sealed = coordinator
            .seal(coordinator.quiesce(LONG)?)
            .map_err(|e| e.1)?;
        coordinator.close(sealed).map_err(|e| e.1)?;
        ensure(coordinator.failure().is_none())?;
        // A loop in a fixture callback (participant runs have no callbacks)
        // is cancelled once entered: the callback frame leaves at its poll,
        // and so does the outer frame, at the poll after its import, so its
        // second import never runs. Two imports: the callback request and the
        // callback's own import before its loop.
        let (calls, polls) = (runtime.import_calls(), runtime.safepoint_polls());
        let callback = declarations[6].address.0;
        let cancel = idle();
        let (entered, result) = std::thread::scope(|scope| {
            let worker = {
                let cancel = cancel.clone();
                let runtime = &runtime;
                let outer = declarations[11].address;
                scope.spawn(move || runtime.run(outer, [2, 0, callback, 0, 0, 0], &[], cancel))
            };
            let deadline = Instant::now() + LONG;
            while runtime.import_calls() < calls + 2 && Instant::now() < deadline {
                std::thread::yield_now();
            }
            let entered = runtime.import_calls() == calls + 2;
            cancel.store(true, Ordering::Release);
            (entered, worker.join().map_err(|_| Error::Thread))
        });
        ensure(entered && result? == Err(Error::Cancelled))?;
        ensure(runtime.import_calls() == calls + 2 && runtime.safepoint_polls() == polls + 2)?;
        ensure(memory.stats()? == baseline)?;
    }
    runtime.close()?;
    memory.shutdown()?;
    ensure(memory.stats()? == MemoryStats::default())?;
    println!(
        "loops passed rounds={rounds} counts=26 preserved=18 cancelled=8 coordinator=12 sticky=2 exits=3 callback=1 tls-error=2 max-quiesce-us={}",
        slowest.get().as_micros()
    );
    Ok(())
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod driver {
    use nw_exec::coordinator::{Coordinator, ModelPort, Participant, Sealed, ServiceAccess};
    use nw_exec::{Error, Runtime};
    use nw_memory::GuestVa;
    use std::time::Duration;

    pub const LONG: Duration = super::WAIT;

    /// One participant run: entry, arguments, participant and entry RSP.
    pub type Run = (GuestVa, [u64; 6], Participant<ModelPort>, GuestVa);

    /// Quiesces and seals the next epoch.
    pub fn epoch(coordinator: &Coordinator<ModelPort>) -> Result<Sealed, Error> {
        coordinator
            .seal(coordinator.quiesce(LONG)?)
            .map_err(|e| e.1)
    }

    /// Reads a guest word through checked service access.
    pub fn word(access: &mut ServiceAccess<'_, ModelPort>, address: GuestVa) -> Result<u64, Error> {
        let mut bytes = [0; 8];
        access.read(address, &mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    /// Runs each of `runs` on its own thread while `drive` drives the
    /// coordinator. A driver error cancels the session first, so every run
    /// ends before the results are checked. Returns the driver's result and
    /// each run's result, in order.
    pub fn with_runs<T>(
        runtime: &Runtime,
        coordinator: &Coordinator<ModelPort>,
        runs: Vec<Run>,
        drive: impl FnOnce() -> Result<T, Error>,
    ) -> Result<(T, Vec<Result<u64, Error>>), Error> {
        std::thread::scope(|scope| {
            let workers: Vec<_> = runs
                .into_iter()
                .map(|(entry, args, participant, stack)| {
                    scope.spawn(move || {
                        runtime.run_participant(entry, args, &[], participant, stack)
                    })
                })
                .collect();
            let driven = drive();
            if driven.is_err() {
                coordinator.cancel();
            }
            let mut results = Vec::new();
            for worker in workers {
                results.push(worker.join().map_err(|_| Error::Thread)?);
            }
            Ok((driven?, results))
        })
    }
}

/// Participant import calls through the coordinator: exact requests (import
/// id, six arguments, guest RSP, stack argument, return address) and replies
/// (RAX and RDX); a loop of imports across many epochs with a second
/// participant; a blocked import completed in a later epoch while another
/// participant runs; abort, cancel and close while parked or blocked; no
/// guest callbacks; stack failures that post no request; a stack reused at
/// once after its run's exit is observed; and one stack address shared by
/// runs of two coordinators.
#[cfg(all(windows, target_arch = "x86_64"))]
fn imports(rounds: usize) -> Result<(), nw_exec::Error> {
    use driver::{epoch, with_runs, word};
    use nw_exec::coordinator::{AddressMode, Coordinator, ImportId, ModelPort, Reply, Request};
    use nw_exec::{Error, Runtime, audit, fixture as f};
    use nw_memory::{Backend, ByteRange, GuestVa, Memory, MemoryStats, Protection};
    use std::sync::{Arc, atomic::AtomicBool};
    let at = |index: u64| f::TEXT + index * 4096;
    let functions = vec![
        f::import_frame(at(0), f::GOT),
        f::import_frame(at(1), f::GOT2),
        f::import_loop(at(2)),
        f::callback(),
        f::service_function(at(4)),
        f::import_keeps_slot(at(5)),
    ];
    let (program, declarations) = f::load(&functions)?;
    let memory = program.memory();
    let baseline = memory.stats()?;
    let runtime = Runtime::new(audit(&program, &declarations)?)?;
    let ensure = |ok: bool| if ok { Ok(()) } else { Err(Error::Host) };
    // A fixture import (operation 0, a TLS read) returns RDX = 0: the guest
    // returns RAX + RDX, exactly the TLS word.
    let fixture = runtime.run(
        declarations[0].address,
        [0; 6],
        &0x0123_4567u64.to_le_bytes(),
        Arc::new(AtomicBool::new(false)),
    );
    ensure(fixture == Ok(0x0123_4567))?;
    let ids = [GuestVa(f::GOT), GuestVa(f::GOT2)].map(|slot| runtime.import_id(slot));
    ensure(ids == [Some(ImportId(0)), Some(ImportId(1))])?;
    ensure(runtime.import_id(GuestVa(f::GOT + 16)).is_none())?;
    let ids = ids.map(|id| id.unwrap_or(ImportId(u32::MAX)));
    // Guest stacks in the model port's memory: one 4 KiB window each.
    let model = Memory::with_backend(1 << 20, Backend::Model);
    let backing = model.allocate(8192)?;
    model.map(
        ByteRange::new(GuestVa(0x20000), 8192)?,
        backing,
        0,
        Protection::ReadWrite,
    )?;
    // A read-only stack window, for the stack precondition.
    let read_only = model.allocate(4096)?;
    model.map(
        ByteRange::new(GuestVa(0x30000), 4096)?,
        read_only,
        0,
        Protection::Read,
    )?;
    // A second address space with the same stack window, for a second
    // coordinator.
    let other = Memory::with_backend(1 << 20, Backend::Model);
    let other_backing = other.allocate(4096)?;
    other.map(
        ByteRange::new(GuestVa(0x20000), 4096)?,
        other_backing,
        0,
        Protection::ReadWrite,
    )?;
    let stacks = [GuestVa(0x20ff8), GuestVa(0x21ff8)];
    let rsp = |stack: GuestVa| GuestVa(stack.0 - 16);
    let start = || {
        Coordinator::start(
            ModelPort::new(model.clone()),
            AddressMode::CheckedTranslated,
        )
    };
    let close = |coordinator: &Coordinator<ModelPort>| {
        coordinator.close(epoch(coordinator)?).map_err(|e| e.1)?;
        ensure(coordinator.failure().is_none())
    };
    const LOOP: u64 = 20;
    const REUSE: usize = 20;
    const RAX: u64 = 0x1234_5678_0000_0000;
    const RDX: u64 = 0x9abc;
    let args = [
        0x0123_4567_89ab_cdef,
        u64::MAX,
        1 << 63,
        3,
        0xfeed_face_0000_0000,
        42,
    ];
    let mut loop_epochs = 0;
    for _ in 0..rounds {
        // Exact request and reply, through each of the two import slots.
        for index in 0..2 {
            let coordinator = start()?;
            let participant = coordinator.enter()?;
            let id = participant.id();
            let entry = declarations[index].address;
            let runs = vec![(entry, args, participant, stacks[0])];
            let (seen, results) = with_runs(&runtime, &coordinator, runs, || {
                let mut sealed = epoch(&coordinator)?;
                let requests: Vec<_> = sealed.requests().collect();
                let at = requests.first().map(|r| r.1.rsp).ok_or(Error::Host)?;
                // The stack argument is readable at rsp + 8; the window ends
                // the copied frame: rsp + 16 is the (uncopied) entry slot.
                let frame = coordinator.service(&mut sealed, |access| {
                    Ok([word(access, at)?, word(access, GuestVa(at.0 + 8))?])
                })?;
                coordinator.respond(&mut sealed, id, Reply::Return { rax: RAX, rdx: RDX })?;
                coordinator.resume(sealed).map_err(|e| e.1)?;
                Ok((requests, frame))
            })?;
            let (requests, frame) = seen;
            let request = Request {
                import: ids[index],
                args,
                rsp: rsp(stacks[0]),
            };
            ensure(requests == [(id, request)])?;
            ensure(frame == [entry.0 + f::IMPORT_FRAME_RETURN, f::SEVENTH])?;
            ensure(results == [Ok(RAX + RDX)])?;
            close(&coordinator)?;
        }
        // Two participants loop over imports across many epochs; each
        // epoch serves whichever requests are posted (the other one may be
        // parked at its back-edge poll instead).
        let coordinator = start()?;
        let (a, b) = (coordinator.enter()?, coordinator.enter()?);
        let pids = [a.id(), b.id()];
        let entry = declarations[2].address;
        let calls = runtime.import_calls();
        let runs = vec![(entry, [0; 6], a, stacks[0]), (entry, [0; 6], b, stacks[1])];
        let (epochs, results) = with_runs(&runtime, &coordinator, runs, || {
            let mut served = [0u64; 2];
            let mut epochs = 0;
            while served != [LOOP; 2] {
                let mut sealed = epoch(&coordinator)?;
                epochs += 1;
                let requests: Vec<_> = sealed.requests().collect();
                for (pid, request) in requests {
                    let k = pids.iter().position(|&p| p == pid).ok_or(Error::Host)?;
                    let expected = Request {
                        import: ids[0],
                        args: [
                            1,
                            1,
                            request.args[2],
                            request.args[3],
                            request.args[4],
                            request.args[5],
                        ],
                        rsp: rsp(stacks[k]),
                    };
                    ensure(request == expected && served[k] < LOOP)?;
                    served[k] += 1;
                    let rax = if served[k] == LOOP {
                        u64::MAX
                    } else {
                        served[k]
                    };
                    coordinator.respond(&mut sealed, pid, Reply::Return { rax, rdx: 0 })?;
                }
                coordinator.resume(sealed).map_err(|e| e.1)?;
            }
            Ok(epochs)
        })?;
        ensure(results == [Ok(0), Ok(0)] && epochs >= LOOP)?;
        ensure(runtime.import_calls() == calls + 2 * LOOP)?;
        loop_epochs += epochs;
        close(&coordinator)?;
        // A blocked import: the other participant runs and is served in
        // later epochs; the wait is completed in a later epoch, and the
        // guest sees that reply.
        let coordinator = start()?;
        let (a, b) = (coordinator.enter()?, coordinator.enter()?);
        let (pa, pb) = (a.id(), b.id());
        let runs = vec![
            (declarations[0].address, args, a, stacks[0]),
            (declarations[2].address, [0; 6], b, stacks[1]),
        ];
        let (while_blocked, results) = with_runs(&runtime, &coordinator, runs, || {
            let mut token = None;
            let mut completed = false;
            let mut served = 0;
            let mut while_blocked = 0;
            while !(completed && served == LOOP) {
                let mut sealed = epoch(&coordinator)?;
                let requests: Vec<_> = sealed.requests().collect();
                let waiting = token.is_some();
                for (pid, request) in requests {
                    if pid == pa && token.is_none() && !completed {
                        ensure(request.import == ids[0] && request.args == args)?;
                        token = Some(coordinator.block(&mut sealed, pid)?);
                    } else if pid == pb && served < LOOP {
                        served += 1;
                        while_blocked += u64::from(waiting);
                        let rax = if served == LOOP { u64::MAX } else { served };
                        coordinator.respond(&mut sealed, pid, Reply::Return { rax, rdx: 0 })?;
                    } else {
                        return Err(Error::Host);
                    }
                }
                if waiting && (while_blocked >= 3 || served == LOOP) {
                    let token = token.take().ok_or(Error::Host)?;
                    ensure(token.participant() == pa)?;
                    let reply = Reply::Return { rax: RAX, rdx: RDX };
                    coordinator
                        .complete(&mut sealed, token, reply)
                        .map_err(|e| e.1)?;
                    completed = true;
                }
                coordinator.resume(sealed).map_err(|e| e.1)?;
            }
            Ok(while_blocked)
        })?;
        ensure(results == [Ok(RAX + RDX), Ok(0)] && while_blocked >= 3)?;
        close(&coordinator)?;
        // Abort while parked in an import: the session fails with the
        // driver's error and the run ends with `Closed`.
        let coordinator = start()?;
        let runs = vec![(
            declarations[0].address,
            args,
            coordinator.enter()?,
            stacks[0],
        )];
        let ((), results) = with_runs(&runtime, &coordinator, runs, || {
            let sealed = epoch(&coordinator)?;
            ensure(sealed.requests().count() == 1)?;
            coordinator.abort(sealed, Error::Host).map_err(|e| e.1)
        })?;
        ensure(results == [Err(Error::Closed)] && coordinator.failure() == Some(Error::Host))?;
        // Cancel and close while parked in an import, and cancel while
        // blocked in one. No reply reaches the guest.
        for ending in 0..3 {
            let coordinator = start()?;
            let participant = coordinator.enter()?;
            let id = participant.id();
            let runs = vec![(declarations[0].address, args, participant, stacks[0])];
            let (sealed, results) = with_runs(&runtime, &coordinator, runs, || {
                let mut sealed = epoch(&coordinator)?;
                ensure(sealed.requests().count() == 1)?;
                match ending {
                    0 => {
                        coordinator.cancel();
                        Ok(Some(sealed))
                    }
                    1 => coordinator.close(sealed).map_err(|e| e.1).map(|()| None),
                    _ => {
                        let token = coordinator.block(&mut sealed, id)?;
                        coordinator.resume(sealed).map_err(|e| e.1)?;
                        coordinator.cancel();
                        drop(token);
                        Ok(None)
                    }
                }
            })?;
            let expected = if ending == 1 {
                Error::Closed
            } else {
                Error::Cancelled
            };
            ensure(results == [Err(expected)])?;
            match (ending, sealed) {
                (0, Some(sealed)) => coordinator.close(sealed).map_err(|e| e.1)?,
                (1, None) => {}
                (_, None) => close(&coordinator)?,
                _ => return Err(Error::Host),
            }
            ensure(coordinator.failure().is_none())?;
        }
        // No guest callbacks in participant runs: the fixture's callback
        // operation is an ordinary request to the driver, a callback cannot
        // be admitted while it is served (Reentry), and the reply, not a
        // callback's result, is what the guest sees.
        let coordinator = start()?;
        let participant = coordinator.enter()?;
        let id = participant.id();
        let callback = declarations[3].address.0;
        let calls = runtime.import_calls();
        let runs = vec![(
            declarations[4].address,
            [2, 0, callback, 0, 0, 0],
            participant,
            stacks[0],
        )];
        let (reentry, results) = with_runs(&runtime, &coordinator, runs, || {
            let mut sealed = epoch(&coordinator)?;
            let requests: Vec<_> = sealed.requests().collect();
            ensure(requests.len() == 1 && requests[0].1.args[..3] == [2, 0, callback])?;
            let reentry = coordinator.service(&mut sealed, |_| Ok(coordinator.enter().err()))?;
            coordinator.respond(&mut sealed, id, Reply::Return { rax: 5, rdx: 0 })?;
            coordinator.resume(sealed).map_err(|e| e.1)?;
            Ok(reentry)
        })?;
        ensure(reentry == Some(Error::Reentry) && results == [Ok(5)])?;
        ensure(runtime.import_calls() == calls + 1)?;
        close(&coordinator)?;
        // The stack precondition is checked before entry: a misaligned
        // stack is `Stack`; an unmapped or read-only one fails the 16-byte
        // check write, even for a function with no import (the callback);
        // no guest code runs (no import is counted), no request is posted,
        // and every participant exits.
        let coordinator = start()?;
        let calls = runtime.import_calls();
        let entry = declarations[0].address;
        let leaf = declarations[3].address;
        let misaligned =
            runtime.run_participant(entry, args, &[], coordinator.enter()?, GuestVa(0x20ff0));
        let unmapped =
            runtime.run_participant(entry, args, &[], coordinator.enter()?, GuestVa(0x40ff8));
        let leaf_unmapped =
            runtime.run_participant(leaf, args, &[], coordinator.enter()?, GuestVa(0x40ff8));
        let read_only =
            runtime.run_participant(leaf, args, &[], coordinator.enter()?, GuestVa(0x30ff8));
        ensure(misaligned == Err(Error::Stack))?;
        let out_of_bounds = Err(Error::Memory(nw_memory::Error::OutOfBounds));
        ensure(unmapped == out_of_bounds && leaf_unmapped == out_of_bounds)?;
        ensure(read_only == Err(Error::Memory(nw_memory::Error::Permission)))?;
        ensure(runtime.import_calls() == calls)?;
        let sealed = epoch(&coordinator)?;
        ensure(sealed.requests().count() == 0)?;
        coordinator.close(sealed).map_err(|e| e.1)?;
        ensure(coordinator.failure().is_none())?;
        // Two concurrent runs with one stack: exactly one is `Stack` before
        // entry, the other posts the only request and takes its reply.
        let coordinator = start()?;
        let (a, b) = (coordinator.enter()?, coordinator.enter()?);
        let runs = vec![(entry, args, a, stacks[0]), (entry, args, b, stacks[0])];
        let (requests, results) = with_runs(&runtime, &coordinator, runs, || {
            let mut sealed = epoch(&coordinator)?;
            let requests: Vec<_> = sealed.requests().collect();
            for (id, _) in &requests {
                coordinator.respond(&mut sealed, *id, Reply::Return { rax: RAX, rdx: RDX })?;
            }
            coordinator.resume(sealed).map_err(|e| e.1)?;
            Ok(requests.len())
        })?;
        ensure(requests == 1)?;
        let mut sorted = results.clone();
        sorted.sort_by_key(|r| r.is_ok());
        ensure(sorted == [Err(Error::Stack), Ok(RAX + RDX)])?;
        close(&coordinator)?;
        // The claim is released before the participant exits: a driver that
        // observes the exit (an empty roster) starts the next run on the
        // same stack at once, from its own thread, and never gets `Stack`.
        let coordinator = start()?;
        for _ in 0..REUSE {
            let runs = vec![(entry, args, coordinator.enter()?, stacks[0])];
            let (next, results) = with_runs(&runtime, &coordinator, runs, || {
                loop {
                    let quiesced = coordinator.quiesce(driver::LONG)?;
                    let exited = quiesced.roster() == 0;
                    let mut sealed = coordinator.seal(quiesced).map_err(|e| e.1)?;
                    let requests: Vec<_> = sealed.requests().collect();
                    for (id, _) in requests {
                        coordinator.respond(
                            &mut sealed,
                            id,
                            Reply::Return { rax: RAX, rdx: RDX },
                        )?;
                    }
                    coordinator.resume(sealed).map_err(|e| e.1)?;
                    if exited {
                        break;
                    }
                }
                let next = coordinator.enter()?;
                Ok(runtime.run_participant(leaf, [1, 0, 0, 0, 0, 0], &[], next, stacks[0]))
            })?;
            ensure(results == [Ok(RAX + RDX)] && next == Ok(8))?;
        }
        close(&coordinator)?;
        // Claims are per address space: runs of two coordinators use the
        // same stack address at the same time (both requests are posted
        // before either is answered), and neither is `Stack`.
        let coordinators = [
            start()?,
            Coordinator::start(
                ModelPort::new(other.clone()),
                AddressMode::CheckedTranslated,
            )?,
        ];
        let participants = [coordinators[0].enter()?, coordinators[1].enter()?];
        let (served, results) = std::thread::scope(|scope| {
            let workers = participants.map(|participant| {
                let runtime = &runtime;
                scope.spawn(move || {
                    runtime.run_participant(entry, args, &[], participant, stacks[0])
                })
            });
            let drive = || {
                let mut sealed = [epoch(&coordinators[0])?, epoch(&coordinators[1])?];
                let mut served = Vec::new();
                for (coordinator, sealed) in coordinators.iter().zip(&mut sealed) {
                    let requests: Vec<_> = sealed.requests().collect();
                    for (id, request) in requests {
                        served.push(request);
                        let reply = Reply::Return { rax: RAX, rdx: RDX };
                        coordinator.respond(sealed, id, reply)?;
                    }
                }
                for (coordinator, sealed) in coordinators.iter().zip(sealed) {
                    coordinator.resume(sealed).map_err(|e| e.1)?;
                }
                Ok::<_, Error>(served)
            };
            let served = drive();
            if served.is_err() {
                coordinators.iter().for_each(|c| c.cancel());
            }
            let results = workers.map(|w| w.join().map_err(|_| Error::Thread));
            Ok::<_, Error>((served?, results))
        })?;
        let request = Request {
            import: ids[0],
            args,
            rsp: rsp(stacks[0]),
        };
        ensure(served == [request; 2])?;
        ensure(results == [Ok(Ok(RAX + RDX)), Ok(Ok(RAX + RDX))])?;
        coordinators.iter().try_for_each(close)?;
        // The frame copy is one-way: a service that overwrites the copied
        // seventh argument does not change the guest's own stack slot.
        let coordinator = start()?;
        let participant = coordinator.enter()?;
        let id = participant.id();
        let runs = vec![(declarations[5].address, args, participant, stacks[0])];
        let ((), results) = with_runs(&runtime, &coordinator, runs, || {
            let mut sealed = epoch(&coordinator)?;
            let at = sealed
                .requests()
                .next()
                .map(|r| r.1.rsp)
                .ok_or(Error::Host)?;
            coordinator.service(&mut sealed, |access| {
                access.write(GuestVa(at.0 + 8), &u64::MAX.to_le_bytes())
            })?;
            coordinator.respond(&mut sealed, id, Reply::Return { rax: RAX, rdx: RDX })?;
            coordinator.resume(sealed).map_err(|e| e.1)
        })?;
        ensure(results == [Ok(f::SEVENTH)])?;
        close(&coordinator)?;
        ensure(memory.stats()? == baseline)?;
    }
    runtime.close()?;
    memory.shutdown()?;
    ensure(memory.stats()? == MemoryStats::default())?;
    println!(
        "imports passed rounds={rounds} exact=2 loop={LOOP}x2 blocked=1 abort=1 cancel-close=3 callbacks=rejected stack=6 reuse={REUSE} spaces=2 one-way=1 fixture-rdx=0"
    );
    eprintln!("loop epochs: {loop_epochs}");
    Ok(())
}

/// Per-iteration cost of polled loops. Each measurement runs a loop of `n`
/// iterations (`dec rdi; jnz`) `k` times inside one call, with `n * k` fixed,
/// so worker setup is negligible: the translated loops (polled back-edges,
/// flag clear) against the same nested loop in inline asm with no poll, and
/// a translated loop whose body is also a TLS load. Then the cost of one
/// import call: a fixture import served on the guest thread, and a
/// participant import's round trip through the coordinator. Best of several
/// runs.
#[cfg(all(windows, target_arch = "x86_64"))]
fn bench() -> Result<(), nw_exec::Error> {
    use nw_exec::coordinator::{AddressMode, Coordinator, ModelPort, Reply};
    use nw_exec::{Error, Runtime, audit, fixture as f};
    use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
    use std::{
        sync::{Arc, atomic::AtomicBool},
        time::Instant,
    };
    // O: mov rax, rsi; mov rdi, rax; I: [TLS load]; dec rdi; jnz I;
    // dec edx; jnz O; ret. RSI = n, RDX = k.
    let nested = |tls: bool| {
        let mut code = vec![0x48, 0x89, 0xf0, 0x48, 0x89, 0xc7];
        if tls {
            code.extend_from_slice(&f::tls_load()[..9]);
        }
        let inner = if tls { 0xf2 } else { 0xfb };
        let outer = if tls { 0xe8 } else { 0xf1 };
        code.extend_from_slice(&[0x48, 0xff, 0xcf, 0x75, inner, 0xff, 0xca, 0x75, outer, 0xc3]);
        code
    };
    let (program, declarations) = f::load(&[
        nested(false),
        nested(true),
        f::import_loop(f::TEXT + 2 * 4096),
        // The same nested loop with an unconditional inner back-edge (#63):
        // O: mov rax, rsi; mov rdi, rax; I: dec rdi; jz X; jmp I;
        // X: dec edx; jnz O; ret.
        vec![
            0x48, 0x89, 0xf0, 0x48, 0x89, 0xc7, 0x48, 0xff, 0xcf, 0x74, 2, 0xeb, 0xf9, 0xff, 0xca,
            0x75, 0xef, 0xc3,
        ],
    ])?;
    let runtime = Runtime::new(audit(&program, &declarations)?)?;
    let best = |reps: usize, total: u64, run: &dyn Fn() -> Result<(), Error>| {
        let mut best = f64::MAX;
        for _ in 0..reps {
            let start = Instant::now();
            run()?;
            best = best.min(start.elapsed().as_secs_f64());
        }
        Ok::<_, Error>(best * 1e9 / total as f64)
    };
    let translated = |index: usize, n: u64, k: u64| {
        let entry = declarations[index].address;
        best(5, n * k, &|| {
            let cancel = Arc::new(AtomicBool::new(false));
            runtime
                .run(entry, [0, n, k, 0, 0, 0], &[], cancel)
                .map(|_| ())
        })
    };
    for n in [1_000u64, 1_000_000, 100_000_000] {
        let k = 100_000_000 / n;
        let none = best(5, n * k, &|| {
            baseline(n, k);
            Ok(())
        })?;
        let polled = translated(0, n, k)?;
        println!("n={n} k={k} no-poll={none:.3} ns/iter polled={polled:.3} ns/iter");
    }
    for n in [1_000u64, 1_000_000, 100_000_000] {
        let k = 100_000_000 / n;
        let none = best(5, n * k, &|| {
            baseline_jmp(n, k);
            Ok(())
        })?;
        let polled = translated(3, n, k)?;
        println!("n={n} k={k} jmp no-poll={none:.3} ns/iter polled={polled:.3} ns/iter");
    }
    for (n, k) in [(1_000u64, 100), (100_000, 1), (1_000_000, 1)] {
        let tls = translated(1, n, k)?;
        println!("n={n} k={k} polled+tls-load={tls:.3} ns/iter");
    }
    // Fixture (non-participant) import round trip: n imports in one run.
    for n in [1_000u64, 10_000, 100_000] {
        let entry = declarations[2].address;
        let template = (u64::MAX - n).to_le_bytes();
        let import = best(5, n, &|| {
            let cancel = Arc::new(AtomicBool::new(false));
            runtime.run(entry, [0; 6], &template, cancel).map(|_| ())
        })?;
        println!("n={n} fixture-import={import:.1} ns/import");
    }
    // Participant import round trip: the guest posts its request and parks,
    // the driver quiesces, seals, responds and resumes, and the guest takes
    // the reply. One participant, n imports in one run, over the model port.
    let model = Memory::with_backend(1 << 20, Backend::Model);
    let backing = model.allocate(4096)?;
    let window = ByteRange::new(GuestVa(0x20000), 4096)?;
    model.map(window, backing, 0, Protection::ReadWrite)?;
    for n in [100u64, 1_000, 10_000] {
        let entry = declarations[2].address;
        let import = best(5, n, &|| {
            let port = ModelPort::new(model.clone());
            let coordinator = Coordinator::start(port, AddressMode::CheckedTranslated)?;
            let runs = vec![(entry, [0; 6], coordinator.enter()?, GuestVa(0x20ff8))];
            let ((), results) = driver::with_runs(&runtime, &coordinator, runs, || {
                // An epoch can also find the guest at its back-edge poll.
                let mut served = 0;
                while served < n {
                    let mut sealed = driver::epoch(&coordinator)?;
                    let request = sealed.requests().next();
                    if let Some((id, _)) = request {
                        served += 1;
                        let rax = if served == n { u64::MAX } else { served };
                        coordinator.respond(&mut sealed, id, Reply::Return { rax, rdx: 0 })?;
                    }
                    coordinator.resume(sealed).map_err(|e| e.1)?;
                }
                Ok(())
            })?;
            if results != [Ok(0)] {
                return Err(Error::Host);
            }
            coordinator
                .close(driver::epoch(&coordinator)?)
                .map_err(|e| e.1)
        })?;
        println!("n={n} participant-import={import:.1} ns/import");
    }
    runtime.close()
}

/// `k` times a loop of `n` iterations (`dec; jz out; jmp`), with no poll;
/// `n` and `k` are at least 1.
#[cfg(all(windows, target_arch = "x86_64"))]
fn baseline_jmp(n: u64, k: u64) {
    // SAFETY: as for `baseline`: only the declared registers, no memory or
    // stack, and the two `dec`s count `n` and `k` (>= 1) down to zero.
    unsafe {
        std::arch::asm!(
            "2:",
            "mov {i}, {n}",
            "3:",
            "dec {i}",
            "jz 4f",
            "jmp 3b",
            "4:",
            "dec {k}",
            "jnz 2b",
            n = in(reg) std::hint::black_box(n),
            k = inout(reg) std::hint::black_box(k) => _,
            i = out(reg) _,
            options(nomem, nostack),
        );
    }
}

/// `k` times a loop of `n` iterations (`dec; jnz`), with no poll; `n` and
/// `k` are at least 1.
#[cfg(all(windows, target_arch = "x86_64"))]
fn baseline(n: u64, k: u64) {
    // SAFETY: `asm!` needs the code to obey its options and operands. It
    // writes only the registers it declares (`i` and the inout `k`), reads
    // and writes no memory (`nomem`) and does not touch the stack
    // (`nostack`). It terminates: callers pass `n` and `k` >= 1, which the
    // two `dec`s count down to zero.
    unsafe {
        std::arch::asm!(
            "2:",
            "mov {i}, {n}",
            "3:",
            "dec {i}",
            "jnz 3b",
            "dec {k}",
            "jnz 2b",
            n = in(reg) std::hint::black_box(n),
            k = inout(reg) std::hint::black_box(k) => _,
            i = out(reg) _,
            options(nomem, nostack),
        );
    }
}
