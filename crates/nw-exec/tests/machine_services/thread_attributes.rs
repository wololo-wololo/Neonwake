use super::*;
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
