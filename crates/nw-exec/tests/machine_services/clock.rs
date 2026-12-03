use super::*;

const SERVICES: [Service; 2] = [Service::PosixClockGettime, Service::ErrnoLocation];
const SENTINEL: u64 = 0x1122_3344_89ab_cdef;
const CHILD_SENTINEL: u64 = 0x5566_7788_7654_3210;
const OUT: u64 = 0x100;
const RESULTS: u64 = 0x1000;
const GUARD: u64 = u64::from_le_bytes([0xa5; 8]);

fn set_errno(asm: &mut Code, address_slot: u64, value: u64) {
    asm.call(1);
    asm.save_rax(address_slot);
    asm.imm(2, value);
    asm.emit(&[0x48, 0x89, 0x10]); // mov [rax],rdx
}

fn read_errno(asm: &mut Code, address_slot: u64, value_slot: u64) {
    asm.load_rax(address_slot);
    asm.emit(&[0x48, 0x8b, 0x00]); // mov rax,[rax]
    asm.save_rax(value_slot);
}

fn gettime(asm: &mut Code, id: u64, output: u64) {
    asm.imm(7, id);
    asm.imm(6, output);
    asm.call(0);
}

#[test]
fn posix_clocks_publish_precise_timespecs_and_keep_errno_on_success() {
    use nw_exec::services::{Arg as AbiArg, Ret, Signature, Width};
    assert_eq!(
        Service::PosixClockGettime.signature(),
        Signature {
            args: &[
                AbiArg::Int {
                    width: Width::W32,
                    signed: true
                },
                AbiArg::Int {
                    width: Width::W64,
                    signed: false
                },
            ],
            ret: Ret::Int {
                width: Width::W32,
                signed: true
            },
        }
    );
    for native in [false, true] {
        for (calls, mono, wall) in [
            (1, 0, 7),
            (8, 1_000_000_000, 3_999_999_999),
            (64, u64::MAX - 1, u64::MAX),
        ] {
            let initial = vec![0xa5; PAGE as usize];
            let mut s = Setup::new(native, 1, SERVICES.len(), &initial, |_, data, alias| {
                let mut asm = Code::default();
                asm.begin();
                set_errno(&mut asm, data, SENTINEL);
                for i in 0..calls {
                    let id = if i % 2 == 0 { 4 } else { 0 };
                    // The high bits in the integer argument do not affect its i32 value.
                    gettime(&mut asm, 0xfedc_ba98_0000_0000 | id, data + OUT + i * 16);
                    asm.save_rax(data + RESULTS + i * 8);
                }
                read_errno(&mut asm, data, data + 8);
                asm.load_rax(alias + OUT + (calls - 1) * 16 + 8);
                asm.end();
                asm
            });
            s.kernel = Kernel::new(true);
            let host = s.kernel.services();
            host.advance(Duration::from_nanos(mono)).unwrap();
            let mut clock = GuestClock::new(host, NonZeroU64::new(1_000_000_000).unwrap());
            clock.set_wall(wall).unwrap();
            let last = if calls % 2 == 1 { mono } else { wall };
            assert_eq!(
                s.run(s.dispatcher_with_clock(&SERVICES, false, clock), RUN),
                Ok(last % 1_000_000_000),
            );
            s.done(None);
            assert_eq!(s.word(8), SENTINEL);
            assert_eq!(s.word(OUT - 8), GUARD);
            assert_eq!(s.word(OUT + calls * 16), GUARD);
            for i in 0..calls {
                let ns = if i % 2 == 0 { mono } else { wall };
                assert_eq!(s.word(RESULTS + i * 8), 0);
                assert_eq!(s.word(OUT + 16 * i), ns / 1_000_000_000);
                assert_eq!(s.word(OUT + 16 * i + 8), ns % 1_000_000_000);
            }
            let version = |address| {
                let mapping = s.memory.resolve(range(address, PAGE)).unwrap();
                s.memory
                    .try_lease_read(mapping)
                    .unwrap()
                    .backing_version()
                    .unwrap()
            };
            let output = version(s.base + PAGE);
            assert_eq!(output, version(s.base + 2 * PAGE));
            assert_eq!(output.0, s.initial_data.0);
            assert!(output.1 > s.initial_data.1);
        }
    }
}

#[test]
fn posix_clock_faults_publish_one_errno_word_without_partial_output() {
    #[derive(Clone, Copy, Debug)]
    enum Destination {
        Valid,
        Null,
        ReadOnly,
        Unmapped,
        CrossIntoHole,
        Wrap,
    }
    use Destination::*;

    for native in [false, true] {
        for (id, output, errno) in [
            (3, Valid, Errno::EINVAL),
            (6, Null, Errno::EINVAL),
            (4, Null, Errno::EFAULT),
            (4, ReadOnly, Errno::EFAULT),
            (4, Unmapped, Errno::EFAULT),
            (4, CrossIntoHole, Errno::EFAULT),
            (4, Wrap, Errno::EFAULT),
        ] {
            let initial = vec![0xa5; PAGE as usize];
            let s = Setup::new(native, 1, SERVICES.len(), &initial, |pc, data, _| {
                let address = match output {
                    Valid => data + OUT,
                    Null => 0,
                    ReadOnly => pc,
                    Unmapped => data + 3 * PAGE,
                    CrossIntoHole => data + 2 * PAGE - 8,
                    Wrap => u64::MAX - 7,
                };
                let mut asm = Code::default();
                asm.begin();
                set_errno(&mut asm, data, SENTINEL);
                gettime(&mut asm, id, address);
                asm.save_rax(data + RESULTS);
                read_errno(&mut asm, data, data + 8);
                asm.load_rax(data + RESULTS);
                asm.end();
                asm
            });
            assert_eq!(
                s.run(s.dispatcher(&SERVICES, false), RUN),
                Ok(u64::MAX),
                "id={id}, native={native}, output={output:?}"
            );
            s.done(None);
            assert_eq!(
                s.word(8),
                (SENTINEL & 0xffff_ffff_0000_0000) | errno.0 as u64
            );
            assert_eq!(s.word(OUT), GUARD);
            assert_eq!(s.word(OUT + 8), GUARD);
            assert_eq!(s.word(PAGE - 8), GUARD);
        }
    }
}

#[test]
fn unimplemented_clock_and_missing_wall_anchor_stop_without_a_guest_reply() {
    for id in [0, 14] {
        let s = Setup::new(false, 1, SERVICES.len(), &[0xa5; 0x120], |_, data, _| {
            let mut asm = Code::default();
            asm.begin();
            set_errno(&mut asm, data, SENTINEL);
            gettime(&mut asm, id, data + OUT);
            asm.save_rax(data + 8); // only reached if it spuriously returns
            asm.end();
            asm
        });
        assert_eq!(
            s.run(s.dispatcher(&SERVICES, false), RUN),
            Err(Error::UnsupportedProfile)
        );
        s.done(Some(Error::UnsupportedProfile));
        let errno = GuestVa(s.word(0));
        let mut bytes = [0; 8];
        s.memory.read_exact(errno, &mut bytes).unwrap();
        assert_eq!(u64::from_le_bytes(bytes), SENTINEL);
        assert_eq!(s.word(8), GUARD);
        assert_eq!(s.word(OUT), GUARD);
        assert_eq!(s.word(OUT + 8), GUARD);
    }
}

#[test]
fn posix_clock_errno_belongs_to_the_calling_guest_thread() {
    let services = [
        SERVICES[0],
        SERVICES[1],
        Service::ThreadCreate,
        Service::ThreadJoin,
    ];
    for native in [false, true] {
        let s = Setup::new(
            native,
            2,
            services.len(),
            &[0xa5; 0x120],
            |base, data, _| {
                let mut asm = Code::default();
                asm.begin();
                set_errno(&mut asm, data, SENTINEL);
                asm.imm(7, base + 512);
                asm.imm(6, 0);
                asm.imm(2, 0);
                asm.call(2);
                asm.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
                asm.imm(6, data + 32);
                asm.call(3);
                asm.save_rax(data + 40);
                gettime(&mut asm, 4, data + OUT);
                asm.save_rax(data + 48);
                read_errno(&mut asm, data, data + 8);
                asm.end();

                asm.at(512);
                asm.begin();
                set_errno(&mut asm, data + 16, CHILD_SENTINEL);
                gettime(&mut asm, 3, 0);
                asm.save_rax(data + 56);
                read_errno(&mut asm, data + 16, data + 24);
                asm.imm(0, 0x1234);
                asm.end();
                asm
            },
        );
        assert_eq!(s.run(s.dispatcher(&services, false), RUN), Ok(SENTINEL));
        s.done(None);
        assert_ne!(s.word(0), s.word(16));
        assert_eq!(s.word(8), SENTINEL);
        assert_eq!(
            s.word(24),
            (CHILD_SENTINEL & 0xffff_ffff_0000_0000) | Errno::EINVAL.0 as u64
        );
        assert_eq!(s.word(32), 0x1234);
        assert_eq!(s.word(40), 0);
        assert_eq!(s.word(48), 0);
        assert_eq!(s.word(56), u64::MAX);
    }
}

#[test]
fn posix_clock_copies_a_complete_span_across_adjacent_aliases() {
    const MONO: u64 = 12_345_678_901;
    let service = [SERVICES[0]];
    for native in [false, true] {
        let initial = vec![0xa5; PAGE as usize];
        let mut s = Setup::new(native, 1, service.len(), &initial, |_, data, alias| {
            let mut asm = Code::default();
            asm.begin();
            gettime(&mut asm, 4, data + PAGE - 8);
            asm.save_rax(data + RESULTS);
            asm.load_rax(alias);
            asm.end();
            asm
        });
        s.kernel = Kernel::new(true);
        s.kernel
            .services()
            .advance(Duration::from_nanos(MONO))
            .unwrap();
        assert_eq!(s.run(s.dispatcher(&service, false), RUN), Ok(345_678_901));
        s.done(None);
        assert_eq!(s.word(RESULTS), 0);
        assert_eq!(s.word(PAGE - 16), GUARD);
        assert_eq!(s.word(PAGE - 8), 12);
        assert_eq!(s.word(0), 345_678_901);
        assert_eq!(s.word(8), GUARD);
    }
}
