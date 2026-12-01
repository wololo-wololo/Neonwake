use super::*;
use std::cell::Cell;
thread_local! {
    pub static FAIL: Cell<&'static str> = const { Cell::new("") };
    pub static LIVE: Cell<(isize, isize)> = const { Cell::new((0, 0)) };
}

#[test]
fn allocation_mapping_and_protection_failures_release_owners() {
    for point in ["create", "after_create"] {
        FAIL.set(point);
        assert!(Backing::new(16).is_err());
        assert_eq!(LIVE.get(), (0, 0));
    }
    #[cfg(target_os = "linux")]
    {
        FAIL.set("resize");
        assert!(Backing::new(16).is_err());
        assert_eq!(LIVE.get(), (0, 0));
    }
    FAIL.set("");
    let b = Backing::new(16).unwrap();
    assert_eq!(b.rounded_bytes(), page_size());
    for point in ["map", "protect"] {
        FAIL.set(point);
        assert!(b.view(Protection::ReadWrite).is_err());
        assert_eq!(LIVE.get(), (1, 0));
    }
    FAIL.set("");
    let mut v = b.view(Protection::ReadWrite).unwrap();
    FAIL.set("protect");
    assert!(v.protect(Protection::None).is_err());
    v.write(0, &[4]).unwrap();
    let mut out = [0];
    v.read(0, &mut out).unwrap();
    assert_eq!(out, [4]);
    FAIL.set("");
    v.close().unwrap();
    b.close().unwrap();
    assert_eq!(LIVE.get(), (0, 0));
}

#[test]
fn explicit_close_rejects_live_aliases_and_poison_is_observable() {
    let b = Backing::new(1).unwrap();
    let v = b.view(Protection::ReadWrite).unwrap();
    assert_eq!(b.close().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = v.owner.lock.lock().unwrap();
        panic!("injected poison");
    }));
    assert!(v.read(0, &mut [0]).is_err());
    v.close().unwrap();
    assert_eq!(LIVE.get(), (0, 0));
}
