use super::*;

#[test]
fn affinity_defaults_and_live_snapshots_use_selected_topology_with_exact_output() {
    let services = [
        Service::KernelThreadAttrInit,
        Service::ThreadSelf,
        Service::KernelThreadAttrGet,
        Service::KernelThreadAttrGetAffinity,
        Service::KernelThreadAttrDestroy,
    ];
    for native in [false, true] {
        for cpus in [None, Some(1), Some(6), Some(64)] {
            for snapshot in [false, true] {
                for bad in [false, true] {
                    let s = Setup::with_cpus(native, cpus, services.len(), |_, data, alias| {
                        let mut a = Code::default();
                        a.begin();
                        a.imm(7, data);
                        a.call(0);
                        if snapshot {
                            a.call(1);
                            a.emit(&[0x48, 0x89, 0xc7]);
                            a.imm(6, alias);
                            a.call(2);
                        }
                        a.imm(7, alias);
                        a.imm(6, alias + PAGE - if bad { 7 } else { 8 });
                        a.call(3);
                        a.save_rax(data + 0x100);
                        a.imm(7, data);
                        a.call(4);
                        a.end();
                        a
                    });
                    let result = s.run(s.dispatcher(&services, false), RUN);
                    let failure = if cpus.is_none() && !bad {
                        Some(Error::UnsupportedProfile)
                    } else {
                        None
                    };
                    assert_eq!(result, failure.map_or(Ok(0), Err));
                    assert_eq!(s.word(PAGE - 16), 0xa5a5_a5a5_a5a5_a5a5);
                    if bad || cpus.is_none() {
                        assert_eq!(s.word(PAGE - 8), 0xa5a5_a5a5_a5a5_a5a5);
                        if bad {
                            assert_eq!(
                                s.word(0x100),
                                Errno::EFAULT.status().unwrap() as i64 as u64
                            );
                        }
                    } else if let Some(count) = cpus {
                        assert_eq!(s.word(PAGE - 8), u64::MAX >> (64 - count));
                        assert_eq!(s.word(0x100), 0);
                    }
                    s.done(failure);
                }
            }
        }
    }
}
const SERVICES: [Service; 5] = [
    Service::KernelThreadAttrInit,
    Service::ThreadSelf,
    Service::KernelThreadAttrGet,
    Service::KernelThreadAttrGetStack,
    Service::KernelThreadAttrDestroy,
];
#[test]
fn thread_attributes_snapshot_actual_stack_and_check_both_outputs_before_writing() {
    for native in [false, true] {
        for bad_output in [false, true] {
            let s = Setup::new(
                native,
                1,
                SERVICES.len(),
                &vec![0xa5; PAGE as usize],
                |_, data, alias| {
                    let mut a = Code::default();
                    a.begin();
                    a.imm(7, data);
                    a.call(0);
                    a.save_rax(data + 0x100);
                    a.call(1);
                    a.emit(&[0x48, 0x89, 0xc7]);
                    a.imm(6, alias);
                    a.call(2);
                    a.save_rax(data + 0x108);
                    a.imm(7, alias);
                    a.imm(6, data + 0x80);
                    a.imm(
                        2,
                        if bad_output {
                            data + 3 * PAGE
                        } else {
                            data + 0x88
                        },
                    );
                    a.call(3);
                    a.save_rax(data + 0x110);
                    a.imm(7, data);
                    a.call(4);
                    a.end();
                    a
                },
            );
            assert_eq!(s.run(s.dispatcher(&SERVICES, false), RUN), Ok(0));
            assert_eq!(s.word(0), 0);
            assert_eq!(s.word(0x100), 0);
            assert_eq!(s.word(0x108), 0);
            if bad_output {
                assert_eq!(s.word(0x110), Errno::EFAULT.status().unwrap() as i64 as u64);
                assert_eq!(s.word(0x80), 0xa5a5_a5a5_a5a5_a5a5);
                assert_eq!(s.word(0x88), 0xa5a5_a5a5_a5a5_a5a5);
            } else {
                assert_eq!(s.word(0x110), 0);
                assert_eq!(s.word(0x80), s.base + 0x100000 + PAGE);
                assert_eq!(s.word(0x88), PAGE);
            }
            s.done(None);
        }
    }
}
#[test]
fn thread_attributes_default_stack_is_not_invented() {
    for native in [false, true] {
        let s = Setup::new(native, 1, SERVICES.len(), &[], |_, data, _| {
            let mut a = Code::default();
            a.begin();
            a.imm(7, data);
            a.call(0);
            a.imm(7, data);
            a.imm(6, data + 0x80);
            a.imm(2, data + 0x88);
            a.call(3);
            a.end();
            a
        });
        assert_eq!(
            s.run(s.dispatcher(&SERVICES, false), RUN),
            Err(Error::UnsupportedProfile)
        );
        assert_eq!(s.word(0x80), 0);
        assert_eq!(s.word(0x88), 0);
        s.done(Some(Error::UnsupportedProfile));
    }
}
