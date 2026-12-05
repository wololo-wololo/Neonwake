use nw_exec::{
    Error,
    coordinator::{AddressMode, CheckedCanonicalPort, Coordinator, ImportId, Reply},
    machine::{Machine, Registers},
    tls::{Entry, RETURN_SENTINEL, TcbGuard},
};
use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
static NEXT: AtomicU64 = AtomicU64::new(0x0000_0060_0000_0000);

#[path = "machine/atomic_count.rs"]
mod atomic_count;
#[path = "machine/atomic_pair.rs"]
mod atomic_pair;
#[path = "machine/bit_count.rs"]
mod bit_count;
#[path = "machine/byte_broadcast.rs"]
mod byte_broadcast;
#[path = "machine/division.rs"]
mod division;
#[path = "machine/mulx.rs"]
mod mulx;
#[cfg(all(windows, target_arch = "x86_64"))]
#[path = "machine/native_launch.rs"]
mod native_launch;
#[path = "machine/popcnt.rs"]
mod popcnt;
#[path = "machine/report.rs"]
mod report;
#[path = "machine/variable_shift.rs"]
mod variable_shift;
#[path = "machine/vbroadcastf128.rs"]
mod vbroadcastf128;
#[path = "machine/vbroadcastsd.rs"]
mod vbroadcastsd;
#[path = "machine/vector.rs"]
mod vector;
#[path = "machine/vector_compare.rs"]
mod vector_compare;
#[path = "machine/vector_dword.rs"]
mod vector_dword;
#[path = "machine/vector_fill.rs"]
mod vector_fill;
#[path = "machine/vector_qword.rs"]
mod vector_qword;
#[path = "machine/vmovsd.rs"]
mod vmovsd;

struct Setup {
    memory: Memory,
    machine: Machine,
    c: Coordinator<CheckedCanonicalPort>,
    entry: Entry,
    base: u64,
    stack: u64,
}
fn setup(bytes: &[u8], native: bool, imports: &[(GuestVa, ImportId)]) -> Setup {
    let base = NEXT.fetch_add(0x100000, Ordering::Relaxed);
    let memory = Memory::with_backend(
        0x30000,
        if native {
            Backend::Host
        } else {
            Backend::Model
        },
    );
    let code = memory.allocate(65536).unwrap();
    let map = memory
        .map(
            ByteRange::new(GuestVa(base), 65536).unwrap(),
            code,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    memory.write_exact(GuestVa(base), bytes).unwrap();
    memory.protect(map, Protection::Read).unwrap();
    let data = memory.allocate(65536).unwrap();
    memory
        .map(
            ByteRange::new(GuestVa(base + 0x10000), 65536).unwrap(),
            data,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    memory
        .map(
            ByteRange::new(GuestVa(base + 0x30000), 65536).unwrap(),
            data,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let backing = memory.allocate(65536).unwrap();
    let stack = base + 0x20000;
    memory
        .map(
            ByteRange::new(GuestVa(stack), 65536).unwrap(),
            backing,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let rsp = stack + 65536 - 8;
    memory
        .write_exact(GuestVa(rsp), &RETURN_SENTINEL.0.to_le_bytes())
        .unwrap();
    let machine = Machine::from_ranges(
        &memory,
        &[ByteRange::new(GuestVa(base), bytes.len() as u64).unwrap()],
        imports,
    )
    .unwrap();
    let c = Coordinator::start(
        if native {
            CheckedCanonicalPort::native(memory.clone())
        } else {
            CheckedCanonicalPort::new(memory.clone())
        },
        if native {
            AddressMode::ExactNative
        } else {
            AddressMode::CheckedTranslated
        },
    )
    .unwrap();
    Setup {
        memory,
        machine,
        c,
        entry: Entry {
            pc: GuestVa(base),
            rsp: GuestVa(rsp),
            args: [0; 6],
            tp: GuestVa(base + 0x10000),
            tcb: TcbGuard::NONE,
            return_to: Some(RETURN_SENTINEL),
        },
        base,
        stack,
    }
}
fn close(s: &Setup) {
    let sealed =
        s.c.seal(s.c.quiesce(Duration::from_secs(3)).unwrap())
            .map_err(|e| e.1)
            .unwrap();
    s.c.close(sealed).map_err(|e| e.1).unwrap();
}

#[test]
fn import_targets_must_use_the_admitted_guest_address_profile() {
    let s = setup(&[0xc3], false, &[]);
    let ranges = [ByteRange::new(GuestVa(s.base), 1).unwrap()];
    for address in [1 << 47, 1 << 48, u64::MAX] {
        assert!(matches!(
            Machine::from_ranges(&s.memory, &ranges, &[(GuestVa(address), ImportId(1))]),
            Err(Error::Range)
        ));
    }
    // The highest admitted address remains a valid logical import target; no
    // native code or host pointer is used to dispatch it.
    assert!(
        Machine::from_ranges(&s.memory, &ranges, &[(GuestVa((1 << 47) - 1), ImportId(1))]).is_ok()
    );
    close(&s);
}

#[test]
fn guest_frames_nested_calls_and_stack_pointers_are_canonical() {
    // main: arbitrary 256-byte frame, stack pointer passed to a second function;
    // function reads canonical bytes, returns through a logical guest PC.
    let mut code = vec![
        0x55, 0x48, 0x89, 0xe5, 0x48, 0x81, 0xec, 0, 1, 0, 0, 0x48, 0x8d, 0xbc, 0x24, 0x80, 0, 0,
        0, 0x48, 0xc7, 0x07, 41, 0, 0, 0, 0xe8, 2, 0, 0, 0, 0xc9, 0xc3,
    ];
    code.extend_from_slice(&[0x48, 0x8b, 0x07, 0x48, 0x83, 0xc0, 1, 0xc3]);
    for native in [false, true] {
        let s = setup(&code, native, &[]);
        let outcome = s.machine.run(s.c.enter().unwrap(), s.entry, 100).unwrap();
        assert_eq!(outcome.registers.gpr[0], 42);
        assert_eq!(outcome.registers.gpr[4], s.entry.rsp.0 + 8);
        close(&s);
        let mut bytes = [0; 8];
        s.memory
            .read_exact(GuestVa(s.entry.rsp.0 - 8 - 256 + 128), &mut bytes)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes), 41);
        s.memory
            .read_exact(GuestVa(s.entry.rsp.0 - 8 - 256 - 8), &mut bytes)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes), s.base + 31);
    }
}

#[test]
fn stack_instruction_address_timing_and_faults_are_precise() {
    for native in [false, true] {
        for (code, case) in [
            (&[0x54][..], 0),
            (&[0x5c][..], 1),
            (&[0x8f, 0x04, 0x24][..], 2),
            (&[0xff, 0x14, 0x24][..], 3),
            (&[0xc2, 0x10, 0][..], 4),
        ] {
            let s = setup(code, native, &[]);
            let mut p = s.c.enter().unwrap();
            let rsp = s.stack + 0x1000;
            let value = if case == 3 || case == 4 {
                s.base
            } else {
                0x1234
            };
            p.write(GuestVa(rsp), &value.to_le_bytes()).unwrap();
            let mut r = Registers {
                rip: s.base,
                ..Registers::default()
            };
            r.gpr[4] = rsp;
            s.machine.step(&mut p, &mut r).unwrap();
            let mut out = [0; 8];
            match case {
                0 => {
                    p.read(GuestVa(rsp - 8), &mut out).unwrap();
                    assert_eq!(u64::from_le_bytes(out), rsp);
                }
                1 => assert_eq!(r.gpr[4], value),
                2 => {
                    p.read(GuestVa(rsp + 8), &mut out).unwrap();
                    assert_eq!(u64::from_le_bytes(out), value);
                }
                3 => {
                    assert_eq!(r.rip, s.base);
                    p.read(GuestVa(rsp - 8), &mut out).unwrap();
                    assert_eq!(u64::from_le_bytes(out), s.base + 3);
                }
                _ => assert_eq!(r.gpr[4], rsp + 24),
            }
            p.exit();
            close(&s);
        }
        let s = setup(&[0x48, 0x89, 0x07], native, &[]);
        let mut p = s.c.enter().unwrap();
        let mut r = Registers {
            rip: s.base,
            ..Registers::default()
        };
        r.gpr[7] = s.stack - 4;
        r.gpr[0] = u64::MAX;
        let before = r;
        assert!(s.machine.step(&mut p, &mut r).is_err());
        assert_eq!(r, before);
        p.exit();
        close(&s);
    }
}

#[test]
fn services_modify_the_real_stack_and_callbacks_keep_host_frames_private() {
    let service = GuestVa(0x70000000);
    // Load vector state before the import; the callback clobbers it. The saved
    // continuation must restore it alongside the logical integer/stack state.
    // vmovups xmm2,[rdi]; sub rsp,24; mov [rsp],41; mov eax,service; call rax;
    // mov rax,[rsp]; add rsp,24; ret; callback: vxorps xmm2,xmm2,xmm2; mov eax,7; ret
    let code = [
        0xc5, 0xf8, 0x10, 0x17, 0x48, 0x83, 0xec, 24, 0x48, 0xc7, 0x04, 0x24, 41, 0, 0, 0, 0xb8, 0,
        0, 0, 0x70, 0xff, 0xd0, 0x48, 0x8b, 0x04, 0x24, 0x48, 0x83, 0xc4, 24, 0xc3, 0xc5, 0xe8,
        0x57, 0xd2, 0xb8, 7, 0, 0, 0, 0xc3,
    ];
    let cases = [false, true].map(|native| setup(&code, native, &[(service, ImportId(1))]));
    #[cfg(all(windows, target_arch = "x86_64"))]
    let cases = {
        let mut cases = Vec::from(cases);
        let mut s = setup(&code, true, &[(service, ImportId(1))]);
        s.machine
            .enable_native(nw_exec::machine::NativeConfig {
                process_memory: 512 << 20,
                block_timeout: Duration::from_secs(2),
            })
            .unwrap();
        cases.push(s);
        cases
    };
    for s in cases {
        std::thread::scope(|scope| {
            let mut p = s.c.enter().unwrap();
            p.write(GuestVa(s.base + 0x10001), &[0x96; 16]).unwrap();
            let mut entry = s.entry;
            entry.args[0] = s.base + 0x10001;
            let machine = &s.machine;
            let worker = scope.spawn(move || machine.run(p, entry, 100));
            let mut sealed =
                s.c.seal(s.c.quiesce(Duration::from_secs(3)).unwrap())
                    .map_err(|e| e.1)
                    .unwrap();
            // A driver stop may precede the import. Keep allowing progress.
            while sealed.requests().next().is_none() {
                s.c.resume(sealed).map_err(|e| e.1).unwrap();
                std::thread::yield_now();
                sealed =
                    s.c.seal(s.c.quiesce(Duration::from_secs(3)).unwrap())
                        .map_err(|e| e.1)
                        .unwrap();
            }
            let (id, request) = sealed.requests().next().unwrap();
            assert_eq!(request.rsp.0, s.entry.rsp.0 - 32);
            s.c.service(&mut sealed, |a| {
                a.write(GuestVa(request.rsp.0 + 8), &42u64.to_le_bytes())
            })
            .unwrap();
            s.c.respond(
                &mut sealed,
                id,
                Reply::Callback {
                    entry: GuestVa(s.base + 32),
                    args: [0; 6],
                },
            )
            .unwrap();
            s.c.resume(sealed).map_err(|e| e.1).unwrap();
            loop {
                let mut sealed =
                    s.c.seal(s.c.quiesce(Duration::from_secs(3)).unwrap())
                        .map_err(|e| e.1)
                        .unwrap();
                let call = sealed.calls().next();
                if let Some((id, nw_exec::coordinator::Call::Returned { rax })) = call {
                    assert_eq!(rax, 7);
                    s.c.respond(&mut sealed, id, Reply::Return { rax: 0, rdx: 0 })
                        .unwrap();
                    s.c.resume(sealed).map_err(|e| e.1).unwrap();
                    break;
                }
                s.c.resume(sealed).map_err(|e| e.1).unwrap();
            }
            let result = worker.join().unwrap().unwrap();
            assert_eq!(result.registers.gpr[0], 42);
            assert_eq!(result.registers.ymm[2][..16], [0x96; 16]);
            assert_eq!(result.registers.ymm[2][16..], [0; 16]);
        });
        close(&s);
    }
}

#[test]
fn indirect_control_flow_and_instruction_budget_use_logical_addresses() {
    for native in [false, true] {
        let s = setup(&[0xff, 0xd7, 0xc3, 0xb8, 42, 0, 0, 0, 0xc3], native, &[]);
        let mut entry = s.entry;
        entry.args[0] = s.base + 3;
        assert_eq!(
            s.machine
                .run(s.c.enter().unwrap(), entry, 20)
                .unwrap()
                .registers
                .gpr[0],
            42
        );
        close(&s);
        let s = setup(&[0xeb, 0xfe], native, &[]);
        assert!(matches!(
            s.machine.run(s.c.enter().unwrap(), s.entry, 100),
            Err(Error::Limit)
        ));
        close(&s);
    }
}

#[test]
fn register_widths_sib_tls_and_lea_follow_guest_address_semantics() {
    for native in [false, true] {
        // mov ah,0x12; mov eax,0x87654321; lea eax,fs:[edi+esi*4+8];
        // mov rax,fs:[rdi+8]
        let s = setup(
            &[
                0xb4, 0x12, 0xb8, 0x21, 0x43, 0x65, 0x87, 0x64, 0x67, 0x8d, 0x44, 0xb7, 8, 0x64,
                0x48, 0x8b, 0x47, 8,
            ],
            native,
            &[],
        );
        let mut p = s.c.enter().unwrap();
        let mut r = Registers {
            rip: s.base,
            fs: s.base + 0x10000,
            ..Registers::default()
        };
        r.gpr[0] = u64::MAX;
        r.gpr[7] = 0xffff_ffff;
        r.gpr[6] = 2;
        s.machine.step(&mut p, &mut r).unwrap();
        assert_eq!(r.gpr[0], 0xffff_ffff_ffff_12ff);
        s.machine.step(&mut p, &mut r).unwrap();
        assert_eq!(r.gpr[0], 0x87654321);
        s.machine.step(&mut p, &mut r).unwrap();
        assert_eq!(r.gpr[0], 15);
        r.gpr[7] = 24;
        p.write(GuestVa(r.fs + 32), &123u64.to_le_bytes()).unwrap();
        s.machine.step(&mut p, &mut r).unwrap();
        assert_eq!(r.gpr[0], 123);
        p.exit();
        close(&s);
    }
}

#[test]
fn atomic_alias_transactions_return_each_prior_value_once() {
    for native in [false, true] {
        let s = setup(&[0xf0, 0x48, 0x0f, 0xc1, 0x07], native, &[]); // lock xadd [rdi],rax
        let values = std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for worker in 0..4 {
                let mut p = s.c.enter().unwrap();
                let machine = &s.machine;
                let base = s.base;
                workers.push(scope.spawn(move || {
                    let mut values = Vec::new();
                    for _ in 0..64 {
                        let mut r = Registers {
                            rip: base,
                            ..Registers::default()
                        };
                        r.gpr[0] = 1;
                        r.gpr[7] = base + if worker % 2 == 0 { 0x10000 } else { 0x30000 };
                        machine.step(&mut p, &mut r).unwrap();
                        values.push(r.gpr[0]);
                    }
                    p.exit();
                    values
                }));
            }
            workers
                .into_iter()
                .flat_map(|w| w.join().unwrap())
                .collect::<Vec<_>>()
        });
        let mut values = values;
        values.sort_unstable();
        assert_eq!(values, (0..256).collect::<Vec<_>>());
        close(&s);
        let mut bytes = [0; 8];
        s.memory
            .read_exact(GuestVa(s.base + 0x10000), &mut bytes)
            .unwrap();
        assert_eq!(u64::from_le_bytes(bytes), 256);
    }
    let s = setup(&[0x0f, 0xc1, 0xc0], false, &[]); // xadd eax,eax: destination wins
    let mut p = s.c.enter().unwrap();
    let mut r = Registers {
        rip: s.base,
        ..Registers::default()
    };
    r.gpr[0] = 7;
    s.machine.step(&mut p, &mut r).unwrap();
    assert_eq!(r.gpr[0], 14);
    p.exit();
    close(&s);
}

#[test]
fn guards_readonly_aliases_and_unsupported_forms_leave_state_unchanged() {
    for native in [false, true] {
        for bytes in [
            &[0x48, 0x89, 0x07][..],
            &[0xf0, 0x48, 0x0f, 0xc1, 0x07][..],
            &[0xf3, 0x48, 0xa5][..],
        ] {
            let s = setup(bytes, native, &[]);
            let mut p = s.c.enter().unwrap();
            let mut r = Registers {
                rip: s.base,
                ..Registers::default()
            };
            r.gpr[0] = 99;
            for address in [s.base, s.stack - 4, s.stack + 1] {
                r.gpr[7] = address;
                let before = r;
                // Plain store at stack+1 is legal; the atomic at that address is not.
                if bytes == [0x48, 0x89, 0x07] && address == s.stack + 1 {
                    continue;
                }
                assert!(s.machine.step(&mut p, &mut r).is_err());
                assert_eq!(r, before);
            }
            p.exit();
            close(&s);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn integer_results_and_defined_flags_match_host_instruction_oracle() {
    // Independent machine-instruction oracle on host registers only. No guest
    // pointer, code or bytes reach the assembly block. Check CF/PF/AF/ZF/SF/OF.
    for (opcode, subtract) in [(0x01, false), (0x29, true)] {
        let s = setup(&[0x48, opcode, 0xc8], false, &[]);
        let mut p = s.c.enter().unwrap();
        let mut seed = 0x9e3779b97f4a7c15u64;
        for n in 0..2048 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let a = match n % 8 {
                0 => 0,
                1 => u64::MAX,
                2 => 1 << 63,
                3 => (1 << 63) - 1,
                _ => seed,
            };
            seed = seed.rotate_left(17);
            let b = seed;
            let (mut value, flags) = (a, 0u64);
            let observed: u64;
            // SAFETY: only initialized integer registers and the caller's own
            // balanced pushfq/pop stack word are touched; no external memory,
            // calls or unsupported CPU feature is used. All outputs are declared.
            unsafe {
                if subtract {
                    std::arch::asm!("sub {value}, {rhs}","pushfq","pop {flags}",value=inout(reg)value,rhs=in(reg)b,flags=lateout(reg)observed);
                } else {
                    std::arch::asm!("add {value}, {rhs}","pushfq","pop {flags}",value=inout(reg)value,rhs=in(reg)b,flags=lateout(reg)observed);
                }
            }
            let mut r = Registers {
                rip: s.base,
                flags: flags | 2,
                ..Registers::default()
            };
            r.gpr[0] = a;
            r.gpr[1] = b;
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r.gpr[0], value);
            assert_eq!(r.flags & 0x8d5, observed & 0x8d5);
        }
        p.exit();
        close(&s);
    }
}

#[test]
fn false_cmov_and_zero_count_shift_still_zero_extend_32_bit_registers() {
    for code in [
        &[0x0f, 0x44, 0xc1][..],
        &[0xc1, 0xe0, 0][..],
        &[0xd3, 0xe8][..],
        &[0xd3, 0xf8][..],
    ] {
        let s = setup(code, false, &[]);
        let mut p = s.c.enter().unwrap();
        let mut r = Registers {
            rip: s.base,
            flags: 2,
            ..Registers::default()
        };
        r.gpr[0] = 0x1234_5678_aabb_ccdd;
        s.machine.step(&mut p, &mut r).unwrap();
        assert_eq!(r.gpr[0], 0xaabb_ccdd);
        assert_eq!(r.flags, 2);
        p.exit();
        close(&s);
    }
}

#[test]
fn failed_cmpxchg_preserves_full_destination_and_sets_eax() {
    let s = setup(&[0x0f, 0xb1, 0xca], false, &[]); // cmpxchg edx,ecx
    let mut p = s.c.enter().unwrap();
    let mut r = Registers {
        rip: s.base,
        ..Registers::default()
    };
    r.gpr[0] = 0xffff_ffff_0000_0005;
    r.gpr[1] = 99;
    r.gpr[2] = 0x1122_3344_0000_0007;
    s.machine.step(&mut p, &mut r).unwrap();
    assert_eq!(r.gpr[0], 7);
    assert_eq!(r.gpr[2], 0x1122_3344_0000_0007);
    assert_eq!(r.flags & (1 << 6), 0);
    r.rip = s.base;
    s.machine.step(&mut p, &mut r).unwrap();
    assert_eq!(r.gpr[2], 99);
    assert_ne!(r.flags & (1 << 6), 0);
    p.exit();
    close(&s);
}

#[test]
fn increasing_instruction_counts_and_deep_guest_recursion_do_not_use_host_frames() {
    for instructions in [16, 256, 4096] {
        let mut code = vec![0x90; instructions];
        code.push(0xc3);
        let s = setup(&code, false, &[]);
        let result = s
            .machine
            .run(s.c.enter().unwrap(), s.entry, instructions as u64 + 2)
            .unwrap();
        assert_eq!(result.steps, instructions as u64 + 1);
        close(&s);
    }
    // dec edi; jz ret; call entry; ret. 4000 nested guest calls live only in
    // canonical stack bytes; host control remains one bounded iterative loop.
    let s = setup(
        &[0xff, 0xcf, 0x74, 5, 0xe8, 0xf7, 0xff, 0xff, 0xff, 0xc3],
        true,
        &[],
    );
    let mut entry = s.entry;
    entry.args[0] = 4000;
    let result = s.machine.run(s.c.enter().unwrap(), entry, 20000).unwrap();
    assert_eq!(result.steps, 15999);
    assert_eq!(result.registers.gpr[4], entry.rsp.0 + 8);
    close(&s);
}

#[test]
fn the_largest_authored_import_id_reaches_the_provider() {
    let service = GuestVa(0x7000_0000);
    // mov eax,service; jmp rax. The import returns to the root call sentinel.
    let code = [0xb8, 0, 0, 0, 0x70, 0xff, 0xe0];
    let id = ImportId(u32::MAX);
    let s = setup(&code, false, &[(service, id)]);
    let result = std::thread::scope(|scope| {
        let p = s.c.enter().unwrap();
        let machine = &s.machine;
        let entry = s.entry;
        let worker = scope.spawn(move || machine.run(p, entry, 16));
        if s.c
            .wait_for_request(Duration::from_secs(3))
            .unwrap()
            .is_request()
        {
            let quiesced = s.c.quiesce(Duration::from_secs(3)).unwrap();
            let mut sealed = s.c.seal(quiesced).map_err(|e| e.1).unwrap();
            let (who, request) = sealed.requests().next().unwrap();
            s.c.respond(&mut sealed, who, Reply::Return { rax: 73, rdx: 0 })
                .unwrap();
            s.c.resume(sealed).map_err(|e| e.1).unwrap();
            assert_eq!(request.import, id);
        }
        worker.join().unwrap()
    });
    close(&s);
    assert_eq!(result.unwrap().registers.gpr[0], 73);
}
