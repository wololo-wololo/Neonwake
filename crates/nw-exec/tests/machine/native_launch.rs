use super::*;

fn native(s: &mut Setup) {
    s.machine
        .enable_native(nw_exec::machine::NativeConfig {
            process_memory: 512 << 20,
            block_timeout: Duration::from_secs(2),
        })
        .unwrap();
}

#[test]
fn native_entry_runs_bmi_and_brokered_stack_return() {
    if !std::is_x86_feature_detected!("bmi1") {
        return;
    }
    let mut s = setup(
        &[
            0xb8, 48, 0, 0, 0, 0xc4, 0xe2, 0xf8, 0xf3, 0xd8, 0x83, 0xc0, 26, 0xc3,
        ],
        true,
        &[],
    );
    native(&mut s);
    let result = s.machine.run(s.c.enter().unwrap(), s.entry, 100).unwrap();
    assert_eq!(result.registers.gpr[0], 42);
    assert_eq!(result.steps, 4);
    assert_eq!(s.machine.native_counts(), [1, 3]);
    assert_eq!(result.registers.gpr[4], s.entry.rsp.0 + 8);
    close(&s);
}

#[test]
fn native_budget_executes_the_valid_prefix() {
    let mut s = setup(&[0x90, 0x90, 0x90, 0xc3], true, &[]);
    native(&mut s);
    let failure = s
        .machine
        .run_reported(s.c.enter().unwrap(), s.entry, 2)
        .unwrap_err();
    assert_eq!(failure.error, Error::Limit);
    assert_eq!(failure.pc, GuestVa(s.base + 2));
    assert_eq!(failure.steps, 2);
    assert_eq!(failure.budget_used, 2);
    assert_eq!(s.machine.native_counts(), [1, 2]);
    close(&s);
}

#[test]
fn native_fault_reports_the_exact_logical_instruction_without_replay() {
    let mut s = setup(&[0xb8, 1, 0, 0, 0, 0x48, 0xf7, 0xf1], true, &[]);
    native(&mut s);
    let failure = s
        .machine
        .run_reported(s.c.enter().unwrap(), s.entry, 10)
        .unwrap_err();
    assert_eq!(failure.error, Error::NativeFault(0xc0000094));
    assert_eq!(failure.pc, GuestVa(s.base + 5));
    assert_eq!(failure.steps, 0);
    assert_eq!(s.machine.native_counts(), [0, 0]);
}

#[test]
fn native_entry_matches_checked_calls_branches_and_memory() {
    // Authored nested call/stack frame with a canonical memory operand.
    let code = [
        0x55, 0x48, 0x89, 0xe5, 0x48, 0x83, 0xec, 0x20, 0x48, 0xc7, 0x04, 0x24, 41, 0, 0, 0, 0xe8,
        2, 0, 0, 0, 0xc9, 0xc3, 0x48, 0x8b, 0x44, 0x24, 8, 0x48, 0x83, 0xc0, 1, 0xc3,
    ];
    for engine in [false, true] {
        let mut s = setup(&code, true, &[]);
        if engine {
            native(&mut s);
        }
        let result = s.machine.run(s.c.enter().unwrap(), s.entry, 100).unwrap();
        assert_eq!(result.registers.gpr[0], 42);
        assert_eq!(result.steps, 10);
        close(&s);
    }
}

#[test]
fn native_vectors_survive_a_brokered_tls_instruction() {
    if !std::is_x86_feature_detected!("avx") {
        return;
    }
    // Load YMM0; checked FS-relative scalar load; store YMM0; return.
    let mut s = setup(
        &[
            0xc5, 0xfc, 0x10, 0x07, 0x64, 0x48, 0x8b, 0x04, 0x25, 0, 0, 0, 0, 0xc5, 0xfc, 0x11,
            0x06, 0xc3,
        ],
        true,
        &[],
    );
    native(&mut s);
    let mut p = s.c.enter().unwrap();
    let value: Vec<_> = (0..32).map(|i| (i * 3 + 7) as u8).collect();
    p.write(GuestVa(s.base + 0x10000), &value).unwrap();
    let mut entry = s.entry;
    entry.args = [s.base + 0x10000, s.base + 0x10040, 0, 0, 0, 0];
    let result = s.machine.run(p, entry, 100).unwrap();
    assert_eq!(result.registers.ymm[0].as_slice(), value);
    close(&s);
    let mut out = [0; 32];
    s.memory
        .read_exact(GuestVa(s.base + 0x10040), &mut out)
        .unwrap();
    assert_eq!(out.as_slice(), value);
}

#[test]
fn native_operand_pages_preserve_offsets_canaries_and_logical_bounds() {
    if !std::is_x86_feature_detected!("avx") {
        return;
    }
    for case in 0..4 {
        let base = NEXT.fetch_add(0x100000, Ordering::Relaxed);
        let memory = Memory::with_backend(1 << 20, Backend::Host);
        let data = memory.allocate(0x12000).unwrap();
        let start = base + 0x11000;
        memory
            .map(
                ByteRange::new(GuestVa(start), 65536).unwrap(),
                data,
                4096,
                Protection::ReadWrite,
            )
            .unwrap();
        let code = memory.allocate(65536).unwrap();
        let pc = base + 0x30000;
        let map = memory
            .map(
                ByteRange::new(GuestVa(pc), 65536).unwrap(),
                code,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
        let bytes = [0xc5, 0xfc, 0x10, 0x07, 0xc5, 0xfc, 0x11, 0x06, 0xc3];
        memory.write_exact(GuestVa(pc), &bytes).unwrap();
        memory.protect(map, Protection::Read).unwrap();
        let stack = memory.allocate(65536).unwrap();
        memory
            .map(
                ByteRange::new(GuestVa(base + 0x50000), 65536).unwrap(),
                stack,
                0,
                Protection::ReadWrite,
            )
            .unwrap();
        let rsp = base + 0x5fff8;
        memory
            .write_exact(GuestVa(rsp), &RETURN_SENTINEL.0.to_le_bytes())
            .unwrap();
        let source = match case {
            0 => start + 4096 - 16,
            1 => base + 0x20000 - 16,
            2 => start + 65536 - 16,
            _ => start + 64,
        };
        let destination = if case == 3 { pc } else { start + 128 };
        let values = [0x51; 32];
        if case != 2 {
            memory.write_exact(GuestVa(source), &values).unwrap();
        }
        memory
            .write_exact(GuestVa(start + 127), &[0xa6; 34])
            .unwrap();
        let mut machine = Machine::from_ranges(
            &memory,
            &[ByteRange::new(GuestVa(pc), bytes.len() as u64).unwrap()],
            &[],
        )
        .unwrap();
        machine
            .enable_native(nw_exec::machine::NativeConfig {
                process_memory: 512 << 20,
                block_timeout: Duration::from_secs(2),
            })
            .unwrap();
        let coordinator = Coordinator::start(
            CheckedCanonicalPort::new(memory.clone()),
            AddressMode::CheckedTranslated,
        )
        .unwrap();
        let entry = Entry {
            pc: GuestVa(pc),
            rsp: GuestVa(rsp),
            args: [source, destination, 0, 0, 0, 0],
            tp: GuestVa(0),
            tcb: TcbGuard::NONE,
            return_to: Some(RETURN_SENTINEL),
        };
        let outcome = machine.run(coordinator.enter().unwrap(), entry, 20);
        match case {
            0 | 1 => {
                assert!(outcome.is_ok(), "{outcome:?}");
                assert_eq!(machine.native_counts(), [2, 2]);
            }
            2 => assert!(matches!(
                outcome,
                Err(Error::Memory(nw_memory::Error::OutOfBounds))
            )),
            _ => assert!(matches!(
                outcome,
                Err(Error::Memory(nw_memory::Error::Permission))
            )),
        }
        let sealed = coordinator
            .seal(coordinator.quiesce(Duration::from_secs(3)).unwrap())
            .map_err(|e| e.1)
            .unwrap();
        coordinator.close(sealed).map_err(|e| e.1).unwrap();
        let mut checked = [0; 34];
        memory
            .read_exact(GuestVa(start + 127), &mut checked)
            .unwrap();
        assert_eq!((checked[0], checked[33]), (0xa6, 0xa6));
        assert_eq!(
            &checked[1..33],
            if case < 2 { &values } else { &[0xa6; 32] }
        );
    }
}
