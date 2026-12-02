//! Fatal native fault policy for disposable worker processes. A fault is never
//! recovered or resumed: the process ends, and its exit code is the report.
use std::{
    ffi::c_void,
    io,
    sync::atomic::{AtomicBool, Ordering},
};
use windows_sys::Win32::System::{
    Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_POINTERS, RemoveVectoredExceptionHandler,
    },
    Threading::{GetCurrentProcess, TerminateProcess},
};

/// Exit code base: an access violation, illegal instruction, integer divide by
/// zero or stack overflow ends the process with this value plus 1, 2, 3 or 4.
pub const FATAL_EXIT_BASE: u32 = 0xe0170000;

static INSTALLED: AtomicBool = AtomicBool::new(false);

/// A process-wide, first-chance vectored exception handler for disposable
/// worker processes only. While installed, an access violation, illegal
/// instruction, integer divide by zero or stack overflow on any thread of the
/// process, including faults in unrelated host code, terminates the whole
/// process at once with exit code [`FATAL_EXIT_BASE`] plus 1 to 4. No
/// destructors run and nothing is flushed. Only one can be installed at a time.
pub struct FaultHandler(*mut c_void);

impl FaultHandler {
    pub fn install() -> io::Result<Self> {
        if INSTALLED.swap(true, Ordering::AcqRel) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        // SAFETY: AddVectoredExceptionHandler needs a handler with the
        // PVECTORED_EXCEPTION_HANDLER signature that stays callable while it
        // is registered. `handler` has that signature and, being a function
        // item, lives for the whole program.
        let handle = unsafe { AddVectoredExceptionHandler(1, Some(handler)) };
        if handle.is_null() {
            INSTALLED.store(false, Ordering::Release);
            return Err(io::Error::other("vectored handler registration failed"));
        }
        Ok(Self(handle))
    }
    /// Removes the handler and reports any failure.
    pub fn close(mut self) -> io::Result<()> {
        let handle = std::mem::replace(&mut self.0, std::ptr::null_mut());
        // SAFETY: RemoveVectoredExceptionHandler needs a handle that
        // AddVectoredExceptionHandler returned and that was not removed yet.
        // `self.0` was that handle; replacing it with null stops `Drop` from
        // removing it again.
        if unsafe { RemoveVectoredExceptionHandler(handle) } == 0 {
            return Err(io::Error::other("vectored handler removal failed"));
        }
        INSTALLED.store(false, Ordering::Release);
        Ok(())
    }
}

impl Drop for FaultHandler {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: as in `close`: a non-null `self.0` is a registration
            // that was not removed yet, and `self` is being dropped.
            if unsafe { RemoveVectoredExceptionHandler(self.0) } != 0 {
                INSTALLED.store(false, Ordering::Release);
            }
        }
    }
}

/// Never allocates, locks, formats, panics or unwinds.
unsafe extern "system" fn handler(info: *mut EXCEPTION_POINTERS) -> i32 {
    if info.is_null() {
        return 0;
    }
    // SAFETY: reading `(*info).ExceptionRecord` needs `info` to point to a
    // live, aligned `EXCEPTION_POINTERS`. Windows passes such a pointer, valid
    // for the duration of this callback, and it was checked non-null.
    let record = unsafe { (*info).ExceptionRecord };
    if record.is_null() {
        return 0;
    }
    // SAFETY: as above, Windows gives a live `EXCEPTION_RECORD` for the
    // callback, and it was checked non-null. Only a scalar field is copied.
    let category = match unsafe { (*record).ExceptionCode } as u32 {
        0xc0000005 => 1,
        0xc000001d => 2,
        0xc0000094 => 3,
        0xc00000fd => 4,
        _ => return 0,
    };
    // SAFETY: TerminateProcess needs a valid process handle, which the
    // GetCurrentProcess pseudo handle always is. It ends every thread without
    // running Rust code, so no thread can observe a broken invariant.
    unsafe { TerminateProcess(GetCurrentProcess(), FATAL_EXIT_BASE | category) };
    0
}
