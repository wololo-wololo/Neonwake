use super::*;

const SERVICES: [Service; 5] = [
    Service::PosixOpen,
    Service::PosixRead,
    Service::PosixClose,
    Service::PosixLseek,
    Service::ErrnoLocation,
];
const SENTINEL: u64 = 0x1122_3344_5566_7788;

/// Real guest code: `errno = SENTINEL`, then each call's RAX and the errno
/// word it left, through the asynchronous read path.
#[test]
fn posix_file_calls_from_guest_code_answer_minus_one_and_set_the_errno_int() {
    for native in [false, true] {
        let bytes: Vec<_> = (0..4096).map(|i| (i * 7 + 3) as u8).collect();
        let (_file, handle) = HostFile::create(&bytes);
        let mut initial = vec![0xa5; PAGE as usize];
        initial[..13].copy_from_slice(b"/app/payload\0");
        initial[16..29].copy_from_slice(b"/app/missing\0");
        let s = Setup::new(native, 1, SERVICES.len(), &initial, |code, data, _| {
            let mut asm = Code::default();
            asm.begin();
            asm.call(4);
            asm.save_rax(data + 64); // errno address
            let reset_errno = |asm: &mut Code| {
                asm.load_rax(data + 64);
                asm.imm(2, SENTINEL);
                asm.emit(&[0x48, 0x89, 0x10]); // mov [rax],rdx
            };
            let record = |asm: &mut Code, slot: u64| {
                asm.save_rax(data + 128 + slot * 16);
                asm.load_rax(data + 64);
                asm.emit(&[0x48, 0x8b, 0x00]); // mov rax,[rax]
                asm.save_rax(data + 136 + slot * 16);
            };
            let fd_to_rdi = |asm: &mut Code| {
                asm.load_rax(data + 128 + 16); // slot 1: the opened fd
                asm.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
            };
            // 0: open of a missing path.
            reset_errno(&mut asm);
            asm.imm(7, data + 16);
            asm.imm(6, 0);
            asm.call(0);
            record(&mut asm, 0);
            // 1: open of the payload.
            reset_errno(&mut asm);
            asm.imm(7, data);
            asm.imm(6, 0);
            asm.call(0);
            record(&mut asm, 1);
            // 2: a read into read-only code.
            reset_errno(&mut asm);
            fd_to_rdi(&mut asm);
            asm.imm(6, code);
            asm.imm(2, 8);
            asm.call(1);
            record(&mut asm, 2);
            // 3: a whole read.
            reset_errno(&mut asm);
            fd_to_rdi(&mut asm);
            asm.imm(6, data + 1024);
            asm.imm(2, 4096);
            asm.call(1);
            record(&mut asm, 3);
            // 4: an invalid whence.
            reset_errno(&mut asm);
            fd_to_rdi(&mut asm);
            asm.imm(6, 0);
            asm.imm(2, 99);
            asm.call(3);
            record(&mut asm, 4);
            // 5, 6: close, then close again.
            for slot in [5, 6] {
                reset_errno(&mut asm);
                fd_to_rdi(&mut asm);
                asm.call(2);
                record(&mut asm, slot);
            }
            asm.imm(0, 0);
            asm.end();
            asm
        });
        s.kernel
            .services()
            .mount_files("app", vec![("payload".to_owned(), handle)])
            .unwrap();
        assert_eq!(s.run(s.dispatcher(&SERVICES, false), RUN), Ok(0));
        s.done(None);
        let errno = |code: Errno| SENTINEL & !0xffff_ffff | u64::from(code.0 as u32);
        let results: Vec<_> = (0..7)
            .map(|slot| (s.word(128 + slot * 16), s.word(136 + slot * 16)))
            .collect();
        let fd = results[1].0;
        assert!(fd < 1 << 31);
        assert_eq!(
            results,
            [
                (u64::MAX, errno(Errno::ENOENT)),
                (fd, SENTINEL),
                (u64::MAX, errno(Errno::EFAULT)),
                (bytes.len() as u64, SENTINEL),
                (u64::MAX, errno(Errno::EINVAL)),
                (0, SENTINEL),
                (u64::MAX, errno(Errno::EBADF)),
            ],
            "native {native}"
        );
        let mut copied = vec![0; bytes.len()];
        s.read(1024, &mut copied);
        assert_eq!(copied, bytes);
        assert_eq!(s.kernel.services().open_files().unwrap(), 0);
    }
}
