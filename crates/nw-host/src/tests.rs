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
        assert!(b.view(0, 16, Protection::Read).is_err());
        assert_eq!(LIVE.get(), (1, 0));
    }
    // A read-write view needs no protection change.
    FAIL.set("protect");
    b.view(0, 16, Protection::ReadWrite)
        .unwrap()
        .close()
        .unwrap();
    FAIL.set("");
    let mut v = b.view(0, 16, Protection::ReadWrite).unwrap();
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
    let v = b.view(0, 1, Protection::ReadWrite).unwrap();
    assert_eq!(b.close().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = v.owner.lock.write().unwrap();
        panic!("injected poison");
    }));
    assert!(v.read(0, &mut [0]).is_err());
    v.close().unwrap();
    assert_eq!(LIVE.get(), (0, 0));
}

#[test]
fn views_map_only_their_aligned_window() {
    let step = platform::granularity();
    let b = Backing::new(step * 64).unwrap();
    for offset in [0, 1, step - 1, step, step * 33 + 5, step * 64 - 4] {
        let view = b.view(offset, 4, Protection::ReadWrite).unwrap();
        // Less than one step before the range, plus the range itself. This
        // doesn't depend on the size of the backing.
        assert!(view.mapped_bytes() <= step + page_size(), "{offset}");
        // SAFETY: the callback only compares the pointer and doesn't access it.
        let (aligned, len) =
            unsafe { view.with_pointer(|p, len| (p.addr() % step == offset % step, len)) }.unwrap();
        assert!(aligned);
        assert_eq!(len, 4);
        assert!(view.write(1, &[0; 4]).is_err(), "past the view's range");
        view.close().unwrap();
    }
    for (offset, len) in [(0, 0), (step * 64, 1), (step * 64 - 1, 2), (usize::MAX, 2)] {
        assert!(b.view(offset, len, Protection::Read).is_err());
    }
    b.close().unwrap();
    assert_eq!(LIVE.get(), (0, 0));
}

#[test]
fn host_windows_alias_the_backing_and_outlive_other_views() {
    let step = platform::granularity();
    let b = Backing::new(step * 2).unwrap();
    let view = b.view(0, step * 2, Protection::ReadWrite).unwrap();
    view.write(step - 2, &[7, 8, 9, 10]).unwrap();
    // A window that starts mid-granule keeps the offset's remainder.
    let window = b.host_window(step - 4096, 8192).unwrap();
    assert_eq!(window.len(), 8192);
    assert_eq!(window.address().as_ptr().addr() % step, step - 4096);
    view.close().unwrap();
    let mut bytes = [0; 4];
    // SAFETY: the window is live, and these four bytes, 4094 bytes in, lie
    // inside its 8192. Nothing else accesses the backing now.
    unsafe {
        std::ptr::copy_nonoverlapping(window.address().as_ptr().add(4094), bytes.as_mut_ptr(), 4)
    };
    assert_eq!(bytes, [7, 8, 9, 10]);
    assert_eq!(LIVE.get().1, 1, "the window is its own mapping");
    window.close().unwrap();
    assert!(b.host_window(step, step + 1).is_err(), "past the backing");
    FAIL.set("host_window");
    assert!(b.host_window(0, 1).is_err());
    FAIL.set("");
    b.close().unwrap();
    assert_eq!(LIVE.get(), (0, 0));
}

#[test]
fn unaligned_windows_alias_the_same_bytes() {
    let step = platform::granularity();
    let b = Backing::new(step * 3).unwrap();
    let whole = b.view(0, step * 3, Protection::ReadWrite).unwrap();
    // This range crosses a granularity boundary.
    let part = b.view(step * 2 - 2, 4, Protection::Read).unwrap();
    whole.write(step * 2 - 3, &[1, 2, 3, 4, 5, 6]).unwrap();
    let mut bytes = [0; 4];
    part.read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [2, 3, 4, 5]);
    part.read(3, &mut bytes[..1]).unwrap();
    assert_eq!(bytes[0], 5);
}

#[test]
fn a_failed_protection_call_blocks_access_until_one_succeeds() {
    let b = Backing::new(16).unwrap();
    let mut view = b.view(0, 16, Protection::ReadWrite).unwrap();
    let alias = b.view(0, 16, Protection::ReadWrite).unwrap();
    view.write(0, &[4]).unwrap();
    FAIL.set("protect_call");
    assert!(view.protect(Protection::Read).is_err());
    FAIL.set("");
    // The OS may have changed some pages, so no access is safe.
    assert_eq!(view.protection(), Protection::None);
    assert!(view.read(0, &mut [0]).is_err());
    assert!(view.write(0, &[5]).is_err());
    alias.write(0, &[6]).unwrap();

    view.protect(Protection::Read).unwrap();
    let mut out = [0];
    view.read(0, &mut out).unwrap();
    assert_eq!(out, [6]);
    assert!(view.write(0, &[7]).is_err());
}

#[test]
fn reads_share_a_backing_but_other_access_is_exclusive() {
    use std::{sync::mpsc, time::Duration};
    let b = Backing::new(16).unwrap();
    // Create every view first: creating one can take the lock.
    let views = || b.view(0, 16, Protection::ReadWrite).unwrap();
    let (held, reader) = (views(), views());
    let mut others = [(); 3].map(|()| Some(views()));
    let guard = held.owner.lock.read().unwrap();

    let (done, result) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        done.send(reader.read(0, &mut [0; 16]).is_ok()).unwrap();
    });
    assert_eq!(result.recv_timeout(Duration::from_secs(10)), Ok(true));
    thread.join().unwrap();

    type Access = fn(&mut View) -> io::Result<()>;
    let exclusive: [Access; 3] = [
        |view| view.write(0, &[1]),
        |view| view.protect(Protection::Read),
        // SAFETY: the callback doesn't use the pointer.
        |view| unsafe { view.with_pointer(|_, _| ()) },
    ];
    let (done, result) = mpsc::channel();
    let mut index = 0;
    let threads = exclusive.map(|access| {
        let (mut view, done) = (others[index].take().unwrap(), done.clone());
        index += 1;
        std::thread::spawn(move || done.send(access(&mut view).is_ok()).unwrap())
    });
    // Correct code can't fail here, whatever the timing.
    assert!(result.recv_timeout(Duration::from_millis(100)).is_err());
    drop(guard);
    for _ in 0..threads.len() {
        assert_eq!(result.recv_timeout(Duration::from_secs(10)), Ok(true));
    }
    for thread in threads {
        thread.join().unwrap();
    }
}

#[cfg(windows)]
#[test]
fn executable_code_is_read_execute_and_construction_failures_release_it() {
    use crate::exec::Code;
    use windows_sys::Win32::System::Memory::{
        MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, VirtualQuery,
    };
    assert!(Code::new(&[]).is_err());
    for point in ["code_allocate", "code_after_allocate", "code_protect"] {
        FAIL.set(point);
        assert!(Code::new(&[0xc3]).is_err());
        assert_eq!(LIVE.get(), (0, 0));
    }
    FAIL.set("");
    let code = Code::new(&[0xc3]).unwrap();
    assert_eq!(LIVE.get(), (1, 0));
    let mut info = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: VirtualQuery only reads OS state about the address and writes
    // `info`, which is a live, correctly sized output buffer.
    let queried = unsafe {
        VirtualQuery(
            code.address() as *const _,
            &mut info,
            std::mem::size_of_val(&info),
        )
    };
    assert_ne!(queried, 0);
    assert_eq!(info.Protect, PAGE_EXECUTE_READ);
    // A reported close failure still releases the owner exactly once.
    FAIL.set("code_close");
    assert!(code.close().is_err());
    assert_eq!(LIVE.get(), (0, 0));
    FAIL.set("");
}
