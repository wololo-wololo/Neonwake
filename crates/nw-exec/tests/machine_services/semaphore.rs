//! Real guest calls on both canonical backends, with exact ABI guard checks.
use super::*;
const SERVICES: [Service; 5] = [
    Service::KernelSemaphoreCreate,
    Service::KernelSemaphoreWait,
    Service::KernelSemaphorePoll,
    Service::KernelSemaphoreSignal,
    Service::KernelSemaphoreDelete,
];
const fn status(code: u64) -> u64 {
    0xffff_ffff_8002_0000 | code
}
fn args(a: &mut Code, values: [u64; 6]) {
    for (reg, value) in [7u8, 6, 2, 1, 8, 9].into_iter().zip(values) {
        a.emit(&[if reg >= 8 { 0x49 } else { 0x48 }, 0xb8 + (reg & 7)]);
        a.emit(&value.to_le_bytes());
    }
}
fn handle(a: &mut Code, data: u64) {
    a.load_rax(data);
    a.emit(&[0x48, 0x89, 0xc7]);
}
fn initial() -> Vec<u8> {
    let mut b = vec![0xa5; 256];
    b[16..24].copy_from_slice(b"fixture\0");
    b
}

#[test]
fn semaphore_guest_counts_statuses_faults_and_exact_handle_width() {
    for native in [false, true] {
        let s = Setup::new(native, 1, SERVICES.len(), &initial(), |base, data, _| {
            let mut a = Code::default();
            a.begin();
            // A whole 8-byte output must fit: only the final 4 bytes are mapped.
            args(&mut a, [base + 3 * PAGE - 4, data + 16, 1, 0, 2, 0]);
            a.call(0);
            a.save_rax(data + 32);
            args(&mut a, [data, data + 16, 1, u64::MAX, 2, 0]);
            a.call(0);
            a.save_rax(data + 40);
            args(&mut a, [data, data + 16, 1, 1, 2, 0]);
            a.call(0);
            a.save_rax(data + 48);
            for (i, (service, count)) in [
                (2, 1),
                (2, 1),
                (3, 3),
                (2, 1),
                (3, 2),
                (1, 1),
                (2, 1),
                (2, 1),
                (4, 0),
                (2, 1),
            ]
            .into_iter()
            .enumerate()
            {
                handle(&mut a, data);
                a.imm(6, count);
                a.imm(2, 0);
                a.call(service);
                a.save_rax(data + 56 + i as u64 * 8);
            }
            a.imm(0, 0x77);
            a.end();
            a
        });
        assert_eq!(s.run(s.dispatcher(&SERVICES, false), RUN), Ok(0x77));
        // One main-thread object precedes the first successful creation.
        assert_eq!(s.word(0), 2);
        assert_eq!(s.word(8), u64::from_le_bytes([0xa5; 8]));
        for (i, expected) in [
            status(14),
            status(22),
            0,
            0,
            status(16),
            status(22),
            status(16),
            0,
            0,
            0,
            status(16),
            0,
            status(3),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(s.word(32 + i as u64 * 8), expected, "result {i}");
        }
        s.done(None);
    }
}

#[test]
fn semaphore_guest_refuses_unqualified_profiles_before_creating_an_object() {
    for native in [false, true] {
        for (attr, options) in [(0, 0), (2, 0), (3, 0), (1, 1)] {
            let s = Setup::new(native, 1, SERVICES.len(), &initial(), |_, data, _| {
                let mut a = Code::default();
                a.begin();
                args(&mut a, [data, data + 16, attr, 0, 1, options]);
                a.call(0);
                a.end();
                a
            });
            assert_eq!(
                s.run(s.dispatcher(&SERVICES, false), RUN),
                Err(Error::UnsupportedProfile)
            );
            assert_eq!(s.word(0), u64::from_le_bytes([0xa5; 8]));
            s.done(Some(Error::UnsupportedProfile));
        }
    }
}

#[test]
fn semaphore_guest_rejects_nonpositive_counts_and_unknown_handles_with_kernel_status() {
    for native in [false, true] {
        let s = Setup::new(native, 1, SERVICES.len(), &initial(), |_, data, _| {
            let mut a = Code::default();
            a.begin();
            args(&mut a, [data, data + 16, 1, 1, 1, 0]);
            a.call(0);
            for (i, (service, units)) in [(1, 0), (2, u64::MAX), (3, 0), (3, u64::MAX)]
                .into_iter()
                .enumerate()
            {
                handle(&mut a, data);
                a.imm(6, units);
                a.imm(2, 0);
                a.call(service);
                a.save_rax(data + 32 + i as u64 * 8);
            }
            for (i, service) in [1, 2, 3, 4].into_iter().enumerate() {
                args(&mut a, [1, 1, 0, 0, 0, 0]);
                a.call(service);
                a.save_rax(data + 64 + i as u64 * 8);
            }
            handle(&mut a, data);
            a.imm(6, 1);
            a.call(2);
            a.save_rax(data + 96);
            a.imm(0, 0);
            a.end();
            a
        });
        assert_eq!(s.run(s.dispatcher(&SERVICES, false), RUN), Ok(0));
        for at in [32, 40, 48, 56] {
            assert_eq!(s.word(at), status(22));
        }
        for at in [64, 72, 80, 88] {
            assert_eq!(s.word(at), status(3));
        }
        assert_eq!(s.word(96), 0); // Every refused operation preserved the count.
        s.done(None);
    }
}

#[test]
fn semaphore_guest_refuses_timeouts_and_multi_unit_requests_even_when_ready() {
    for native in [false, true] {
        for (service, units, timeout) in [(1, 1, 1), (1, 2, 0), (2, 2, 0)] {
            let s = Setup::new(native, 1, SERVICES.len(), &initial(), |_, data, _| {
                let mut a = Code::default();
                a.begin();
                args(&mut a, [data, data + 16, 1, 2, 2, 0]);
                a.call(0);
                handle(&mut a, data);
                a.imm(6, units);
                a.imm(2, timeout);
                a.call(service);
                a.end();
                a
            });
            assert_eq!(
                s.run(s.dispatcher(&SERVICES, false), RUN),
                Err(Error::UnsupportedProfile)
            );
            s.done(Some(Error::UnsupportedProfile));
        }
    }
}
