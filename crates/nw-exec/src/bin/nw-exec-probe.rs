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
        Some("suite") => {}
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
    let mut runtime = Runtime::new(audit(&program, &declarations)?)?;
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
    let mut second = Runtime::new(audit(&program, &declarations)?)?;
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
    // A failed service is reported even though the guest still returns 42.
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
