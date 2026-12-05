#![cfg(all(windows, target_arch = "x86_64"))]
use nw_host::worker::native::{BlockProcess, Permission, Process, Registers, Stop};
use nw_host::{
    Backing, Protection,
    native::{Region, block::Block},
};
use std::{path::Path, time::Duration};

const CODE: u64 = 0x0000_0040_0000_0000;
const STACK: u64 = CODE + 0x10000;
const DATA: u64 = CODE + 0x20000;
const WAIT: Duration = Duration::from_secs(10);

fn process(code: &[u8]) -> Process {
    let mut p = Process::launch(
        Path::new(env!("CARGO_BIN_EXE_nw-exec-probe")),
        &["native-guest".as_ref()],
        512 << 20,
        WAIT,
    )
    .unwrap();
    p.map(CODE, 4096, code, Permission::ReadExecute).unwrap();
    p.map(STACK, 65536, &[], Permission::ReadWrite).unwrap();
    p
}
fn registers() -> Registers {
    let mut r = Registers {
        rip: CODE,
        flags: 0x202,
        ..Registers::default()
    };
    r.gpr[4] = STACK + 0xff08;
    r
}
fn breakpoint(stop: Stop) {
    assert!(
        matches!(
            stop,
            Stop::Exception {
                code: 0x80000003,
                first_chance: true,
                ..
            }
        ),
        "{stop:?}"
    );
}

#[test]
fn native_process_runs_bmi_and_sysv_guest_stack_without_interpretation() {
    if !std::is_x86_feature_detected!("bmi1") {
        return;
    }
    // Authored: BLSI extracts 16 from 48; add 26; use red zone; RET to broker trap.
    let mut code = vec![
        0xb8, 0x30, 0, 0, 0, 0xc4, 0xe2, 0xf8, 0xf3, 0xd8, 0x83, 0xc0, 0x1a, 0x48, 0x89, 0x44,
        0x24, 0xf8, 0xc3,
    ];
    code.resize(257, 0xcc);
    let mut p = process(&code);
    let r = registers();
    p.write(r.gpr[4], &(CODE + 256).to_le_bytes()).unwrap();
    p.set_registers(r).unwrap();
    breakpoint(p.run(WAIT).unwrap());
    let after = p.registers().unwrap();
    assert_eq!(after.gpr[0], 42);
    assert_eq!(after.gpr[4], r.gpr[4] + 8);
    let mut bytes = [0; 8];
    p.read(r.gpr[4] - 8, &mut bytes).unwrap();
    assert_eq!(u64::from_le_bytes(bytes), 42);
    assert!(p.write(CODE, &[0x90]).is_err());
    p.terminate().unwrap();
}

#[test]
fn native_process_preserves_ymm_across_broker_context_changes() {
    if !std::is_x86_feature_detected!("avx") {
        return;
    }
    let mut p = process(&[0xc5, 0xfc, 0x10, 0x07, 0xcc, 0xc5, 0xfc, 0x11, 0x06, 0xcc]);
    let values: Vec<_> = (0..32).map(|i| (i * 13 + 19) as u8).collect();
    p.map(DATA, 4096, &values, Permission::ReadWrite).unwrap();
    let mut r = registers();
    r.gpr[7] = DATA;
    r.gpr[6] = DATA + 64;
    p.set_registers(r).unwrap();
    assert_eq!(p.registers().unwrap().gpr, r.gpr);
    let stop = p.run(WAIT).unwrap();
    assert!(
        matches!(
            stop,
            Stop::Exception {
                code: 0x80000003,
                ..
            }
        ),
        "{stop:?} {:?}",
        p.registers().unwrap()
    );
    let mut stopped = p.registers().unwrap();
    assert_eq!(stopped.rip, CODE + 5);
    stopped.gpr[0] = 123;
    p.set_registers(stopped).unwrap();
    breakpoint(p.run(WAIT).unwrap());
    let mut output = [0; 32];
    p.read(DATA + 64, &mut output).unwrap();
    assert_eq!(output.as_slice(), values);
    assert_eq!(p.registers().unwrap().gpr[0], 123);
    p.terminate().unwrap();
}

#[test]
fn native_process_deadline_stops_a_guest_without_safepoints() {
    let mut p = process(&[0xeb, 0xfe]);
    p.set_registers(registers()).unwrap();
    assert_eq!(
        p.run(Duration::from_millis(50)).unwrap_err().kind(),
        std::io::ErrorKind::TimedOut
    );
    p.terminate().unwrap();
}

#[test]
fn native_process_fault_is_observed_without_entering_rust() {
    let mut p = process(&[0x0f, 0x0b]);
    p.set_registers(registers()).unwrap();
    assert!(matches!(
        p.run(WAIT).unwrap(),
        Stop::Exception {
            code: 0xc000001d,
            ..
        }
    ));
    p.terminate().unwrap();
}

fn blocks() -> BlockProcess {
    BlockProcess::launch(512 << 20, WAIT).unwrap()
}

#[test]
fn packed_code_pages_preserve_prior_blocks_and_refuse_overlap() {
    let compile = |destination, value: u8| {
        Block::compile(CODE, &[0xb8, value, 0, 0, 0], destination)
            .unwrap()
            .unwrap()
    };
    let mut p = blocks();
    let first = compile(CODE, 11);
    // Multiple blocks in one page, its final valid slot, then the next page.
    for (offset, value) in [(0, 11), (16, 22), (65520, 33), (65536, 44)] {
        let block = compile(CODE + offset, value);
        let r = p.run(1, &[], &block, registers(), WAIT).unwrap();
        assert_eq!(r.gpr[0], u64::from(value));
        let r = p.run(1, &[], &first, registers(), WAIT).unwrap();
        assert_eq!(r.gpr[0], 11);
    }
    // Reject both preceding/following overlaps and replacement at an exact key.
    for offset in [1, 12, 16, 65530] {
        assert!(
            p.run(1, &[], &compile(CODE + offset, 99), registers(), WAIT)
                .is_err()
        );
    }
    assert_eq!(p.run(1, &[], &first, registers(), WAIT).unwrap().gpr[0], 11);
    p.terminate().unwrap();
}

#[test]
fn native_block_writes_the_same_canonical_bytes_through_aliases() {
    let data = Backing::new(65536).unwrap();
    let stack = Backing::new(65536).unwrap();
    let view = data.view(0, 4096, Protection::ReadWrite).unwrap();
    view.write(0, &41u64.to_le_bytes()).unwrap();
    let regions = [
        Region {
            address: STACK as usize,
            len: 65536,
            offset: 0,
            backing: stack,
            protection: Protection::ReadWrite,
        },
        Region {
            address: DATA as usize,
            len: 4096,
            offset: 0,
            backing: data.clone(),
            protection: Protection::ReadWrite,
        },
        Region {
            address: (DATA + 65536) as usize,
            len: 4096,
            offset: 0,
            backing: data,
            protection: Protection::Read,
        },
    ];
    let mut p = blocks();
    let mut r = registers();
    r.gpr[7] = DATA;
    // One authored native RMW, then a native load through another alias.
    let add = Block::compile(CODE, &[0x48, 0x83, 0x07, 1], CODE)
        .unwrap()
        .unwrap();
    r = p.run(1, &regions, &add, r, WAIT).unwrap();
    let mut bytes = [0; 8];
    view.read(0, &mut bytes).unwrap();
    assert_eq!(u64::from_le_bytes(bytes), 42);
    let load = Block::compile(CODE + 4, &[0x48, 0x8b, 0x07], CODE + 4 * 65536)
        .unwrap()
        .unwrap();
    r.gpr[7] = DATA + 65536;
    r = p.run(1, &regions, &load, r, WAIT).unwrap();
    assert_eq!(r.gpr[0], 42);
    // Preflight rejects writes to the read-only alias without running it.
    assert!(p.run(1, &regions, &add, r, WAIT).is_err());
    // Permission/topology changes under the same generation are refused.
    let mut changed = regions.clone();
    changed[2].protection = Protection::ReadWrite;
    assert!(p.run(1, &changed, &add, r, WAIT).is_err());
    // A new topology replaces exact aliases while preserving register state.
    p.run(2, &changed, &add, r, WAIT).unwrap();
    view.read(0, &mut bytes).unwrap();
    assert_eq!(u64::from_le_bytes(bytes), 43);
    p.terminate().unwrap();
}

#[test]
fn native_block_fault_releases_aliases_only_after_process_exit() {
    let backing = Backing::new(65536).unwrap();
    let view = backing.view(0, 65536, Protection::ReadWrite).unwrap();
    let regions = [Region {
        address: STACK as usize,
        len: 65536,
        offset: 0,
        backing,
        protection: Protection::ReadWrite,
    }];
    let divide = Block::compile(CODE, &[0x48, 0xf7, 0xf1], CODE)
        .unwrap()
        .unwrap();
    let mut p = blocks();
    assert!(p.run(1, &regions, &divide, registers(), WAIT).is_err());
    view.write(0, &[7]).unwrap();
    assert!(p.run(1, &regions, &divide, registers(), WAIT).is_err());
    p.terminate().unwrap();
}

#[test]
fn native_block_initializes_vector_state_and_preserves_it_between_blocks() {
    if !std::is_x86_feature_detected!("avx") {
        return;
    }
    let backing = Backing::new(65536).unwrap();
    let view = backing.view(0, 65536, Protection::ReadWrite).unwrap();
    view.write(0, &[0xff; 64]).unwrap();
    let regions = [Region {
        address: STACK as usize,
        len: 65536,
        offset: 0,
        backing,
        protection: Protection::ReadWrite,
    }];
    let store = Block::compile(CODE, &[0xc5, 0xfc, 0x11, 0x07], CODE)
        .unwrap()
        .unwrap();
    let mut p = blocks();
    let mut r = registers();
    r.gpr[7] = STACK;
    p.run(1, &regions, &store, r, WAIT).unwrap();
    let mut output = [0; 32];
    view.read(0, &mut output).unwrap();
    assert_eq!(output, [0; 32]);
    let load = Block::compile(CODE + 4, &[0xc5, 0xfc, 0x10, 0x07], CODE + 4 * 65536)
        .unwrap()
        .unwrap();
    r.gpr[7] = STACK + 32;
    r = p.run(1, &regions, &load, r, WAIT).unwrap();
    r.gpr[7] = STACK;
    r.gpr[0] = 123;
    r = p.run(1, &regions, &store, r, WAIT).unwrap();
    view.read(0, &mut output).unwrap();
    assert_eq!(output, [0xff; 32]);
    assert_eq!(r.gpr[0], 123);
    let vectors = p.vectors().unwrap();
    assert_eq!(vectors[0], [0xff; 32]);
    let replacement = [[0x52; 32]; 16];
    p.set_vectors(&replacement).unwrap();
    assert_eq!(p.vectors().unwrap(), replacement);
    p.terminate().unwrap();
}
