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
        time::{Duration, Instant},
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
        Some("suite" | "loops") => {}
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
        let deadline = Instant::now() + Duration::from_secs(10);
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
                let deadline = Instant::now() + Duration::from_secs(10);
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
                let deadline = Instant::now() + Duration::from_secs(5);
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
    const LONG: Duration = Duration::from_secs(10);
    let at = |index: u64| f::TEXT + index * 4096;
    let functions = vec![
        f::counted_loop(false, false),
        f::counted_loop(false, true),
        f::counted_loop(true, false),
        f::counted_loop(true, true),
        f::spin(at(4), false, false),
        f::spin(at(5), true, false),
        f::spin(at(6), false, true),
        f::spin(at(7), true, true),
        f::poll_preserves_flags(),
        f::poll_preserves_arguments(),
        f::service_then_spin(at(10)),
        f::service_twice(at(11)),
        f::tls_then_write(at(12), None),
        f::write_data(at(13)),
        f::tls_then_write(at(14), Some(at(13))),
    ];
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
    for round in 0..rounds {
        // Exact counts on the poll's fast path: no slow poll is taken.
        let polls = runtime.safepoint_polls();
        for entry in &declarations[..4] {
            for n in [1u64, 1000, 1_000_000] {
                let value = runtime.run(entry.address, [n, 0, 0, 0, 0, 0], &[], idle())?;
                ensure(value == 3 * n)?;
            }
        }
        ensure(runtime.safepoint_polls() == polls)?;
        // Three slow polls per forced check, none on the fast path.
        runtime.check_poll_preservation(declarations[8].address, declarations[9].address)?;
        ensure(runtime.safepoint_polls() == polls + 9)?;
        // Cancellation stops an entered loop at its next poll (depth 0 and 8).
        for entry in &declarations[6..8] {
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
        // close while parked. Alternate depth 0 and depth 8 loops.
        let spin = declarations[4 + round % 2].address;
        for (resumes, ending) in [(3, 0), (0, 1), (0, 2)] {
            let port = ModelPort::new(model.clone());
            let coordinator = Coordinator::start(port, AddressMode::CheckedTranslated)?;
            let participant = coordinator.enter()?;
            let polls = runtime.safepoint_polls();
            std::thread::scope(|scope| -> Result<(), Error> {
                let runtime = &runtime;
                let worker =
                    scope.spawn(move || runtime.run_participant(spin, [0; 6], &[], participant));
                let stop = || {
                    coordinator
                        .quiesce(LONG)
                        .and_then(|q| coordinator.seal(q).map_err(|e| e.1))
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
                ensure(runtime.safepoint_polls() == polls + resumes + 1)?;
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
                let worker =
                    scope.spawn(move || runtime.run_participant(entry, [0; 6], &[], participant));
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
        let value =
            runtime.run_participant(counted, [1000, 0, 0, 0, 0, 0], &[], coordinator.enter()?);
        ensure(value == Ok(3000))?;
        let failed = runtime.run_participant(counted, [0; 6], &[0; 65], coordinator.enter()?);
        ensure(failed == Err(Error::Limit))?;
        let missing = runtime.run_participant(GuestVa(1), [0; 6], &[], coordinator.enter()?);
        ensure(missing == Err(Error::MissingFunction))?;
        let sealed = coordinator
            .seal(coordinator.quiesce(LONG)?)
            .map_err(|e| e.1)?;
        coordinator.close(sealed).map_err(|e| e.1)?;
        ensure(coordinator.failure().is_none())?;
        // A loop in a callback is stopped while parked and cancelled: the
        // callback frame leaves, and so does the outer frame, at the poll after
        // its import, so its second import never runs.
        let port = ModelPort::new(model.clone());
        let coordinator = Coordinator::start(port, AddressMode::CheckedTranslated)?;
        let participant = coordinator.enter()?;
        let (calls, polls) = (runtime.import_calls(), runtime.safepoint_polls());
        let callback = declarations[4].address.0;
        std::thread::scope(|scope| -> Result<(), Error> {
            let runtime = &runtime;
            let outer = declarations[11].address;
            let worker = scope.spawn(move || {
                runtime.run_participant(outer, [2, 0, callback, 0, 0, 0], &[], participant)
            });
            let sealed = coordinator
                .quiesce(LONG)
                .and_then(|q| coordinator.seal(q).map_err(|e| e.1));
            let parked = runtime.safepoint_polls() == polls + 1;
            coordinator.cancel();
            let result = worker.join().map_err(|_| Error::Thread)?;
            coordinator.close(sealed?).map_err(|e| e.1)?;
            ensure(parked && result == Err(Error::Cancelled))?;
            ensure(runtime.import_calls() == calls + 1 && runtime.safepoint_polls() == polls + 2)
        })?;
        ensure(memory.stats()? == baseline)?;
    }
    runtime.close()?;
    memory.shutdown()?;
    ensure(memory.stats()? == MemoryStats::default())?;
    println!(
        "loops passed rounds={rounds} counts=12 preserved=9 cancelled=2 coordinator=3 sticky=2 exits=3 callback=1 tls-error=2"
    );
    Ok(())
}

/// Per-iteration cost of polled loops. Each measurement runs a loop of `n`
/// iterations (`dec rdi; jnz`) `k` times inside one call, with `n * k` fixed,
/// so worker setup is negligible: the translated loops (polled back-edges,
/// flag clear) against the same nested loop in inline asm with no poll, and
/// a translated loop whose body is also a TLS load. Best of several runs.
#[cfg(all(windows, target_arch = "x86_64"))]
fn bench() -> Result<(), nw_exec::Error> {
    use nw_exec::{Error, Runtime, audit, fixture as f};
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
    let (program, declarations) = f::load(&[nested(false), nested(true)])?;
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
    for (n, k) in [(1_000u64, 100), (100_000, 1), (1_000_000, 1)] {
        let tls = translated(1, n, k)?;
        println!("n={n} k={k} polled+tls-load={tls:.3} ns/iter");
    }
    runtime.close()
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
