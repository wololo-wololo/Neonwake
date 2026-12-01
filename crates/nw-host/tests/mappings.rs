use nw_host::{
    Backing, Protection,
    fault::{Fault, Mailbox},
};

#[test]
fn aliases_survive_backing_owner_and_independent_protection() {
    let size = nw_host::page_size() + 3;
    let b = Backing::new(size).unwrap();
    let a = b.view(0, size, Protection::ReadWrite).unwrap();
    let mut alias = b.view(0, size, Protection::ReadWrite).unwrap();
    drop(b);
    a.write(3, &[1, 2, 3, 4]).unwrap();
    let mut bytes = [0; 4];
    alias.read(3, &mut bytes).unwrap();
    assert_eq!(bytes, [1, 2, 3, 4]);
    alias.protect(Protection::Read).unwrap();
    assert!(alias.write(3, &[9]).is_err());
    a.write(3, &[8]).unwrap();
    alias.read(3, &mut bytes).unwrap();
    assert_eq!(bytes, [8, 2, 3, 4]);
    alias.protect(Protection::None).unwrap();
    assert!(alias.read(3, &mut bytes).is_err());
    alias.protect(Protection::ReadWrite).unwrap();
    alias.write(3, &[7]).unwrap();
    a.read(3, &mut bytes).unwrap();
    assert_eq!(bytes, [7, 2, 3, 4]);
    assert!(a.read(usize::MAX, &mut bytes).is_err());
    assert!(Backing::new(0).is_err());
    assert!(Backing::new(usize::MAX).is_err());
}

#[test]
fn native_protection_is_enforced_in_subprocess() {
    if std::env::var_os("NW_PROTECTION_CHILD").is_some() {
        let b = Backing::new(nw_host::page_size()).unwrap();
        let view = b.view(0, nw_host::page_size(), Protection::Read).unwrap();
        // SAFETY: deliberately violates OS write protection in an isolated child;
        // memory is live/in bounds and no Rust references alias the byte. Expected
        // OS access violation terminates this process, never the parent test runner.
        unsafe {
            view.with_pointer(|p, _| std::ptr::write_volatile(p, 1))
                .unwrap();
        }
        panic!("OS allowed a write to read-only memory");
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_protection_is_enforced_in_subprocess",
            "--nocapture",
        ])
        .env("NW_PROTECTION_CHILD", "1")
        .output()
        .unwrap();
    #[cfg(windows)]
    assert_eq!(output.status.code(), Some(0xC0000005_u32 as i32));
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(output.status.signal(), Some(libc::SIGSEGV));
    }
}

#[test]
fn bounded_fault_handoff_preserves_record_and_reports_overflow() {
    let mailbox = Mailbox::default();
    let fault = Fault {
        address: 1,
        thread: 2,
        generation: 3,
        access: 4,
    };
    assert!(mailbox.take().is_none());
    assert!(mailbox.record(fault));
    assert!(!mailbox.record(Fault {
        address: 99,
        ..fault
    }));
    assert!(mailbox.overflowed());
    assert_eq!(mailbox.take(), Some(fault));
    assert!(mailbox.take().is_none());
    assert!(mailbox.record(fault));
    assert_eq!(mailbox.take(), Some(fault));
}
