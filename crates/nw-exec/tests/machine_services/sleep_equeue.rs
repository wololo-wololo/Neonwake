//! The kernel sleep and event queue services from real guest instructions
//! on both memory backends: a poll loop's short sleeps, a longer sleep, and
//! a queue wait that times out on the guest clock (#132).
use super::*;

const SERVICES: [Service; 6] = [
    Service::SleepMicros,
    Service::EventQueueCreate,
    Service::EventQueueWait,
    Service::EventQueueDelete,
    Service::ErrnoLocation,
    Service::PosixClockGettime,
];
const SENTINEL: u64 = 0x1122_3344_89ab_cdef;
const FILL: u64 = u64::from_le_bytes([0xa5; 8]);
/// Data offsets: the queue handle, the count, the timeout word, the event
/// array, the two clock readings and the answers.
const HANDLE: u64 = 0x40;
const COUNT: u64 = 0x48;
const TIMEOUT: u64 = 0x50;
const EVENTS: u64 = 0x80;
const BEFORE: u64 = 0x100;
const AFTER: u64 = 0x110;
const RESULTS: u64 = 0x200;
/// The poll loop's sleeps, then one long sleep, and the wait's timeout, in
/// microseconds.
const POLLS: u64 = 8;
const POLL: u64 = 10;
const LONG_SLEEP: u64 = 50_000;
const WAIT: u32 = 1000;

/// `mov r8, value`: the fifth integer argument.
fn imm_r8(asm: &mut Code, value: u64) {
    asm.emit(&[0x49, 0xb8]);
    asm.emit(&value.to_le_bytes());
}

fn monotonic(asm: &mut Code, output: u64) {
    asm.imm(7, 4);
    asm.imm(6, output);
    asm.call(5);
}

fn sleep(asm: &mut Code, micros: u64, result: u64) {
    asm.imm(7, micros);
    asm.call(0);
    asm.save_rax(result);
}

#[test]
fn guest_sleeps_and_a_queue_wait_advance_the_guest_clock_on_both_backends() {
    for native in [false, true] {
        let mut initial = vec![0xa5; PAGE as usize];
        let at = TIMEOUT as usize;
        initial[at..at + 4].copy_from_slice(&WAIT.to_le_bytes());
        let s = Setup::new(native, 1, SERVICES.len(), &initial, |_, data, _| {
            let mut asm = Code::default();
            asm.begin();
            // errno = SENTINEL; its address is kept at data + 0.
            asm.call(4);
            asm.save_rax(data);
            asm.imm(2, SENTINEL);
            asm.emit(&[0x48, 0x89, 0x10]); // mov [rax],rdx
            monotonic(&mut asm, data + BEFORE);
            for i in 0..POLLS {
                sleep(&mut asm, POLL, data + RESULTS + 8 * i);
            }
            // The upper half of the register is not part of the u32 argument.
            sleep(
                &mut asm,
                0xffff_ffff_0000_0000 | LONG_SLEEP,
                data + RESULTS + 8 * POLLS,
            );
            asm.imm(7, data + HANDLE);
            asm.imm(6, data + 0x300); // the name: not read
            asm.call(1);
            asm.save_rax(data + RESULTS + 0x50);
            asm.load_rax(data + HANDLE);
            asm.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
            asm.imm(6, data + EVENTS);
            asm.imm(2, 1);
            imm_r8(&mut asm, data + TIMEOUT);
            asm.imm(1, data + COUNT);
            asm.call(2);
            asm.save_rax(data + RESULTS + 0x58);
            asm.load_rax(data);
            asm.emit(&[0x48, 0x8b, 0x00]); // mov rax,[rax]
            asm.save_rax(data + 8);
            asm.load_rax(data + HANDLE);
            asm.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
            asm.call(3);
            asm.save_rax(data + RESULTS + 0x60);
            monotonic(&mut asm, data + AFTER);
            asm.imm(0, 0x5eed);
            asm.end();
            asm
        });
        let ok = s.run(s.dispatcher(&SERVICES, false), RUN);
        assert_eq!(ok, Ok(0x5eed), "native={native}");
        s.done(None);
        for i in 0..=POLLS {
            assert_eq!(s.word(RESULTS + 8 * i), 0, "sleep {i}");
        }
        assert_eq!(s.word(RESULTS + 0x50), 0, "create");
        assert!(s.word(HANDLE) != 0 && s.word(HANDLE) != FILL);
        // -1 and ETIMEDOUT in the C `int` errno; a count of 0 in 4 bytes;
        // no event record.
        assert_eq!(s.word(RESULTS + 0x58), u64::MAX, "wait");
        assert_eq!(
            s.word(8),
            (SENTINEL & !0xffff_ffff) | Errno::ETIMEDOUT.0 as u64
        );
        assert_eq!(s.word(COUNT), FILL & !0xffff_ffff);
        assert_eq!(s.word(EVENTS), FILL);
        assert_eq!(s.word(RESULTS + 0x60), 0, "delete");
        // Guest time moved by at least every sleep and the timeout.
        let ns = |at| s.word(at) * 1_000_000_000 + s.word(at + 8);
        let elapsed = ns(AFTER) - ns(BEFORE);
        let slept = (POLLS * POLL + LONG_SLEEP + u64::from(WAIT)) * 1000;
        assert!(elapsed >= slept, "{elapsed} ns < {slept} ns");
    }
}
