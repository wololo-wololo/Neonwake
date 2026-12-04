use super::*;

/// Resolve, the command library calls in order of use, then submit, submit
/// with a result and wait: import id `i` is `SERVICES[i]`.
const SERVICES: [Service; 10] = [
    Service::QueuedResolve,
    Service::CommandsCreate,
    Service::ReadCommandsCreate,
    Service::CommandsSetBuffer,
    Service::CommandsReset,
    Service::ReadCommandsFile,
    Service::CommandsWriteLabel,
    Service::QueuedSubmit,
    Service::QueuedSubmitResult,
    Service::QueuedWait,
];
const EXTRA_SENTINEL: u64 = 0x0bad_f00d_dead_beef;
const WORDS: [u64; 2] = [0x5151, 0x5252];
const LEN: usize = 4096;
/// Data page offsets.
const IDS: u64 = 40;
const SIZES: u64 = 48;
const EXTRA: u64 = 56;
const LABEL: u64 = 64;
const LABEL2: u64 = 68;
const RESULT: u64 = 72;
const SUBMISSION: u64 = 76;
const SLOTS: u64 = 128;
const COMMANDS: u64 = 256;
const OBJECT: u64 = 512;
const DST: u64 = 1024;
const DST2: u64 = 8192;

/// `mov r8|r9, imm64`.
fn imm_high(asm: &mut Code, reg: u8, value: u64) {
    asm.emit(&[0x49, 0xb8 + reg - 8]);
    asm.emit(&value.to_le_bytes());
}

/// One record of `len` bytes (the u64 at `data + SIZES`) of the read id at
/// `data + IDS` into `dst`; the file offset 0 is the stack argument.
fn read_file(asm: &mut Code, data: u64, dst: u64) {
    asm.load_rax(data + SIZES);
    asm.emit(&[0x49, 0x89, 0xc1]); // mov r9,rax
    asm.load_rax(data + IDS);
    asm.emit(&[0x48, 0x89, 0xc1]); // mov rcx,rax
    asm.imm(7, data + OBJECT);
    asm.imm(6, WORDS[0]);
    asm.imm(2, WORDS[1]);
    imm_high(asm, 8, dst);
    asm.imm(0, 0);
    asm.emit(&[0x48, 0x83, 0xec, 8, 0x50]); // sub rsp,8; push rax
    asm.call(5);
    asm.emit(&[0x48, 0x83, 0xc4, 16]); // add rsp,16
}

/// `mov dword [at],0`.
fn clear(asm: &mut Code, at: u64) {
    asm.imm(1, at);
    asm.emit(&[0xc7, 0x01, 0, 0, 0, 0]);
}

/// Real guest code drives both forms of the queued read path: one read
/// whose label it polls in guest memory with no further call, then a batch
/// it waits for on the coordinator.
#[test]
fn queued_reads_from_guest_code_land_before_their_labels_on_both_backends() {
    for native in [false, true] {
        let bytes: Vec<_> = (0..LEN).map(|i| (i * 11 + 5) as u8).collect();
        let (_file, handle) = HostFile::create(&bytes);
        let mut initial = vec![0xa5; PAGE as usize];
        initial[..6].copy_from_slice(b"/app/\0");
        initial[16..24].copy_from_slice(b"payload\0");
        let extra = EXTRA as usize;
        initial[extra..extra + 8].copy_from_slice(&EXTRA_SENTINEL.to_le_bytes());
        let s = Setup::new(native, 1, SERVICES.len(), &initial, |_, data, _| {
            let mut asm = Code::default();
            let mut slot = 0;
            let mut save = |asm: &mut Code| {
                asm.save_rax(data + SLOTS + 8 * slot);
                slot += 1;
            };
            asm.begin();
            // The pointer array of one path.
            asm.imm(0, data + 16);
            asm.save_rax(data + 32);
            asm.imm(7, data);
            asm.imm(6, data + 32);
            asm.imm(2, 1);
            asm.imm(1, data + IDS);
            imm_high(&mut asm, 8, data + SIZES);
            imm_high(&mut asm, 9, data + EXTRA);
            asm.call(0);
            save(&mut asm);
            asm.imm(7, data + OBJECT);
            asm.call(1);
            save(&mut asm);
            asm.imm(7, data + OBJECT);
            asm.imm(6, WORDS[0]);
            asm.imm(2, WORDS[1]);
            asm.call(2);
            save(&mut asm);
            asm.imm(7, data + OBJECT);
            asm.imm(6, data + COMMANDS);
            asm.imm(2, 0xc0);
            asm.call(3);
            save(&mut asm);
            asm.imm(7, data + OBJECT);
            asm.call(4);
            save(&mut asm);
            clear(&mut asm, data + LABEL);
            read_file(&mut asm, data, data + DST);
            save(&mut asm);
            asm.imm(7, data + OBJECT);
            asm.imm(6, data + LABEL);
            asm.imm(2, 4);
            asm.imm(1, 0);
            asm.call(6);
            save(&mut asm);
            asm.imm(7, data + OBJECT);
            asm.imm(6, 1);
            asm.call(7);
            save(&mut asm);
            // Spin on the label: no call, only safepoints.
            asm.imm(1, data + LABEL);
            asm.emit(&[0x83, 0x39, 4, 0x75, 0xfb]); // cmp dword [rcx],4; jne back
            // The batch: reset, read again elsewhere, label, submit, wait.
            asm.imm(7, data + OBJECT);
            asm.call(4);
            save(&mut asm);
            clear(&mut asm, data + LABEL2);
            read_file(&mut asm, data, data + DST2);
            save(&mut asm);
            asm.imm(7, data + OBJECT);
            asm.imm(6, data + LABEL2);
            asm.imm(2, 7);
            asm.imm(1, 0);
            asm.call(6);
            save(&mut asm);
            asm.imm(7, data + OBJECT);
            asm.imm(6, 1);
            asm.imm(2, data + RESULT);
            asm.imm(1, data + SUBMISSION);
            asm.call(8);
            save(&mut asm);
            asm.load_rax(data + SUBMISSION);
            asm.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
            asm.call(9);
            save(&mut asm);
            // The second label and the result word, read after the wait.
            asm.load_rax(data + LABEL2);
            asm.end();
            asm
        });
        s.kernel
            .services()
            .mount_files("app", vec![("payload".to_owned(), handle)])
            .unwrap();
        let limits = RunLimits {
            steps_per_thread: 100_000_000,
            ..RUN
        };
        assert_eq!(
            s.run(s.dispatcher(&SERVICES, false), limits),
            Ok(7),
            "native {native}"
        );
        s.done(None);
        let slots: Vec<_> = (0..13).map(|i| s.word(SLOTS + 8 * i)).collect();
        assert_eq!(slots, [0; 13], "native {native}");
        let word32 = |at| s.word(at) & 0xffff_ffff;
        assert_eq!(word32(IDS), 1);
        assert_eq!(s.word(SIZES), LEN as u64);
        assert_eq!(s.word(EXTRA), EXTRA_SENTINEL);
        assert_eq!(word32(LABEL), 4);
        // The result is 0 and the batch has the next unique id.
        assert_eq!((word32(RESULT), word32(SUBMISSION)), (0, 2));
        for dst in [DST, DST2] {
            let mut copied = vec![0; LEN];
            s.read(dst, &mut copied);
            assert_eq!(copied, bytes, "native {native}");
        }
        // The pinned file closes with the session.
        assert_eq!(s.kernel.services().open_files().unwrap(), 0);
    }
}
