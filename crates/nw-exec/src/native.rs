//! Windows-only unsafe execution/OS boundary. No guest-format parsing here.
use crate::Error;
use std::{
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
};
use windows_sys::Win32::System::{
    Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_POINTERS, FlushInstructionCache,
        RemoveVectoredExceptionHandler,
    },
    Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc,
        VirtualFree, VirtualProtect,
    },
    Threading::{GetCurrentProcess, TerminateProcess},
};

/// An owned read-execute copy of a byte string. Safe code can create, query
/// and free one, but only the unsafe [`invoke`] and [`sentinels`] enter it.
pub(crate) struct Code {
    // Safety invariant: unless `closed`, `pointer` is the base of a live
    // `VirtualAlloc` allocation that only this value owns.
    pointer: NonNull<u8>,
    closed: bool,
}
fn failure(point: &str) -> Result<(), Error> {
    #[cfg(test)]
    if tests::FAIL.with(|f| f.get() == point) {
        return Err(Error::Host);
    }
    let _ = point;
    Ok(())
}
fn count(delta: isize) {
    #[cfg(test)]
    tests::LIVE.with(|v| v.set(v.get() + delta));
    let _ = delta;
}
// SAFETY: `Send` needs every use of the moved value to be valid from another
// thread. `Code` owns a private allocation with no thread affinity: any
// thread of the process may release it, and no Rust reference into it exists.
unsafe impl Send for Code {}
// SAFETY: `Sync` needs `&Code` to be usable from several threads at once.
// Through `&Code`, safe code only reads the immutable `pointer` as an integer;
// the only writes (`close`, `Drop`) need ownership.
unsafe impl Sync for Code {}
impl Code {
    /// # Safety-usable invariant
    ///
    /// If this returns `Ok`, [`Self::address`] is the start of a live,
    /// read-execute-only copy of exactly `bytes`, with the instruction cache
    /// flushed. It stays live and unchanged until the value is closed or dropped.
    pub fn new(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.is_empty() || bytes.len() > crate::MAX_FUNCTION_BYTES * 8 {
            return Err(Error::Limit);
        }
        failure("allocate")?;
        // SAFETY: `VirtualAlloc` has no memory-safety preconditions with a null
        // address: the OS picks fresh pages and changes no existing memory.
        let base = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                bytes.len(),
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        let pointer = NonNull::new(base.cast::<u8>()).ok_or(Error::Host)?;
        // Established the field invariant: a fresh allocation owned only here.
        let code = Self {
            pointer,
            closed: false,
        };
        count(1);
        failure("after-allocate")?;
        // SAFETY: `copy_nonoverlapping` needs a source valid for reads and a
        // destination valid for writes of `bytes.len()` bytes, not overlapping.
        // `bytes` is a live slice. The destination is the start of the committed
        // read-write allocation of `bytes.len()` bytes made above, which no other
        // pointer or reference can reach, so it cannot overlap `bytes`. `u8`
        // needs no alignment.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.as_ptr(), bytes.len()) };
        let mut old = 0;
        failure("protect")?;
        // SAFETY: `VirtualProtect` needs committed pages of one allocation and a
        // writable `old`. The range is that whole allocation, and `old` is a
        // local. Nothing else can access the pages, so removing write access
        // cannot break another access. On failure `code` is dropped and freed.
        if unsafe {
            VirtualProtect(
                pointer.as_ptr().cast(),
                bytes.len(),
                PAGE_EXECUTE_READ,
                &mut old,
            )
        } == 0
        {
            return Err(Error::Host);
        }
        failure("flush")?;
        // SAFETY: `FlushInstructionCache` reads no memory; it needs a valid
        // process handle, and `GetCurrentProcess` returns a pseudo handle that
        // is always valid and is not closed.
        if unsafe {
            FlushInstructionCache(GetCurrentProcess(), pointer.as_ptr().cast(), bytes.len())
        } == 0
        {
            return Err(Error::Host);
        }
        Ok(code)
    }
    pub fn address(&self) -> usize {
        self.pointer.as_ptr() as usize
    }
    pub fn close(mut self) -> Result<(), Error> {
        self.closed = true;
        count(-1);
        // SAFETY: `VirtualFree` with `MEM_RELEASE` and size 0 needs the base of
        // a live allocation that nothing uses afterwards. `close` consumes the
        // only owner, so no `&Code` (and no call through `invoke`, whose contract
        // requires one to outlive the call) remains. Setting `closed` first stops
        // `Drop` from releasing it again, even if this fails.
        if unsafe { VirtualFree(self.pointer.as_ptr().cast(), 0, MEM_RELEASE) } == 0 {
            return Err(Error::Host);
        }
        failure("close")
    }
}
impl Drop for Code {
    fn drop(&mut self) {
        if !self.closed {
            count(-1);
            // SAFETY: as in `close`: `closed` is false, so by the field
            // invariant this owns the live allocation, and `self` is being
            // dropped, so nothing uses it afterwards.
            let _ = unsafe { VirtualFree(self.pointer.as_ptr().cast(), 0, MEM_RELEASE) };
        }
    }
}

pub(crate) type Entry = unsafe extern "sysv64" fn(u64, u64, u64, u64, u64, u64) -> u64;
/// Calls the function at `address` with the six-u64 SysV signature.
///
/// # Safety
///
/// The caller must ensure that `address` is [`Code::address`] of a `Code`
/// whose bytes are a patched translation as described on
/// [`crate::audit::Translation`], and that this `Code` is neither closed nor
/// dropped before the call returns.
pub(crate) unsafe fn invoke(address: usize, args: [u64; 6]) -> u64 {
    // SAFETY: `transmute` needs equal sizes, which the compiler checks, and a
    // valid result: a function pointer must be non-null. By the precondition,
    // `address` came from `Code::address`, the integer of a `NonNull` pointer.
    let entry: Entry = unsafe { std::mem::transmute(address) };
    // SAFETY: calling a function pointer needs the callee to have this exact
    // ABI and signature and to be live, with no UB in its body. By the
    // precondition and `Code::new`'s invariant, `entry` is the first byte of
    // live read-execute memory holding a patched translation, which by the
    // `Translation` invariant has the `Entry` ABI, touches only its own stack
    // frame and calls only `nw_exec_service` and `nw_exec_tls_load`.
    unsafe { entry(args[0], args[1], args[2], args[3], args[4], args[5]) }
}

/// The host-ABI wrapper that the mode-0 sentinel harness calls.
///
/// # Safety
///
/// The caller must meet the [`invoke`] contract for `address`.
// SAFETY: `no_mangle` needs the symbol to be unique in the linked artifact.
// `nw_exec_invoke` is defined only here; the workspace builds one `nw-exec`
// (a path dependency, never published), and no linked library uses the
// `nw_exec_` prefix. The harness in this file calls it with this signature.
#[unsafe(no_mangle)]
unsafe extern "C" fn nw_exec_invoke(address: usize) -> u64 {
    // SAFETY: `invoke`'s precondition is this function's precondition.
    unsafe { invoke(address, [1, 2, 3, 4, 5, 6]) }
}

std::arch::global_asm!(
    r#"
.global nw_exec_sentinels
nw_exec_sentinels:
    push rbx
    push rbp
    push rdi
    push rsi
    push r12
    push r13
    push r14
    push r15
    sub rsp, 200
    mov [rsp+192], r8
    movdqu [rsp+32], xmm6
    movdqu [rsp+48], xmm7
    movdqu [rsp+64], xmm8
    movdqu [rsp+80], xmm9
    movdqu [rsp+96], xmm10
    movdqu [rsp+112], xmm11
    movdqu [rsp+128], xmm12
    movdqu [rsp+144], xmm13
    movdqu [rsp+160], xmm14
    movdqu [rsp+176], xmm15
    mov rbx, 17
    mov rbp, 34
    mov rdi, 51
    mov rsi, 68
    mov r12, 85
    mov r13, 102
    mov r14, 119
    mov r15, 136
    .irp reg,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    pcmpeqd xmm\reg, xmm\reg
    .endr
    test r8, r8
    jz 4f
    mov r11, rcx
    cmp r8, 2
    je 7f
    mov edi, 2
    mov esi, 25
    xor ecx, ecx
    xor r8d, r8d
    xor r9d, r9d
7:
    call r11
    jmp 5f
4:  call nw_exec_invoke
5:
    cmp rax, 42
    jne 2f
    cmp rbx, 17
    jne 2f
    cmp rbp, 34
    jne 2f
    cmp r12, 85
    jne 2f
    cmp r13, 102
    jne 2f
    cmp r14, 119
    jne 2f
    cmp r15, 136
    jne 2f
    cmp qword ptr [rsp+192], 1
    je 6f
    cmp rdi, 51
    jne 2f
    cmp rsi, 68
    jne 2f
    cmp qword ptr [rsp+192], 2
    je 8f
    pcmpeqd xmm1, xmm1
    .irp reg,6,7,8,9,10,11,12,13,14,15
    movdqa xmm0, xmm\reg
    pcmpeqb xmm0, xmm1
    pmovmskb eax, xmm0
    cmp eax, 65535
    jne 2f
    .endr
    jmp 6f
8:
    .irp reg,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    pcmpeqb xmm\reg, [rip+nw_exec_ones]
    pmovmskb eax, xmm\reg
    cmp eax, 65535
    jne 2f
    .endr
6:  xor eax, eax
    jmp 3f
2:  mov eax, 1
3:  movdqu xmm6, [rsp+32]
    movdqu xmm7, [rsp+48]
    movdqu xmm8, [rsp+64]
    movdqu xmm9, [rsp+80]
    movdqu xmm10, [rsp+96]
    movdqu xmm11, [rsp+112]
    movdqu xmm12, [rsp+128]
    movdqu xmm13, [rsp+144]
    movdqu xmm14, [rsp+160]
    movdqu xmm15, [rsp+176]
    add rsp, 200
    pop r15
    pop r14
    pop r13
    pop r12
    pop rsi
    pop rdi
    pop rbp
    pop rbx
    ret

.global nw_exec_tls_load
nw_exec_tls_load:
    push rcx
    push rdx
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    sub rsp, 520
    fxsave64 [rsp]
    mov edi, 8
    movsxd rsi, r11d
    xor edx, edx
    xor ecx, ecx
    xor r8d, r8d
    xor r9d, r9d
    call nw_exec_service
    fxrstor64 [rsp]
    add rsp, 520
    pop r11
    pop r10
    pop r9
    pop r8
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    ret
    .p2align 4
nw_exec_ones:
    .quad -1,-1
"#
);
unsafe extern "C" {
    fn nw_exec_sentinels(address: usize, callback: u64, guest_mode: u64) -> u64;
    fn nw_exec_tls_load();
}
pub(crate) fn tls_address() -> usize {
    nw_exec_tls_load as *const () as usize
}
/// Returns 0 if `address` returned 42 and the checked registers survived, and
/// 1 otherwise. RBX, RBP and R12-R15 are always checked. Mode 0 calls it
/// through `nw_exec_invoke` and also checks RDI, RSI and XMM6-XMM15 (Windows).
/// Mode 1 calls it directly with SysV arguments (2, 25, `callback`). Mode 2
/// calls it directly and also checks RDI, RSI and all 16 XMM registers.
///
/// # Safety
///
/// The caller must meet the [`invoke`] contract for `address`. `callback` and
/// `mode` may be any value: `callback` only reaches guest code as an integer.
pub(crate) unsafe fn sentinels(address: usize, callback: u64, mode: u64) -> u64 {
    // SAFETY: `nw_exec_sentinels` is the assembly above. It follows the Windows
    // x64 ABI: it saves and restores every Windows nonvolatile it changes,
    // keeps RSP 16-byte aligned with 32 bytes of shadow space at each call and
    // touches only its own frame. It then either calls `nw_exec_invoke(address)`
    // (mode 0), whose precondition is `invoke`'s, or calls `address` as an
    // `Entry` with integer arguments, which is what `invoke` does. Both are
    // covered by this function's precondition.
    unsafe { nw_exec_sentinels(address, callback, mode) }
}

static INSTALLED: AtomicBool = AtomicBool::new(false);
pub struct FaultHandler(*mut std::ffi::c_void);
impl FaultHandler {
    /// Only for a disposable execution worker process. Fatal supported faults
    /// terminate the process with a stable category; there is no fault recovery.
    pub fn install() -> Result<Self, Error> {
        if INSTALLED.swap(true, Ordering::AcqRel) {
            return Err(Error::Reentry);
        }
        // SAFETY: handler has static lifetime and the required Windows ABI.
        let handle = unsafe { AddVectoredExceptionHandler(1, Some(handler)) };
        if handle.is_null() {
            INSTALLED.store(false, Ordering::Release);
            return Err(Error::Host);
        }
        Ok(Self(handle))
    }
    pub fn close(mut self) -> Result<(), Error> {
        let handle = std::mem::replace(&mut self.0, std::ptr::null_mut());
        // SAFETY: unique live registration, removed exactly once.
        if unsafe { RemoveVectoredExceptionHandler(handle) } == 0 {
            return Err(Error::Host);
        }
        INSTALLED.store(false, Ordering::Release);
        Ok(())
    }
}
impl Drop for FaultHandler {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: unique remaining registration with static handler code.
            if unsafe { RemoveVectoredExceptionHandler(self.0) } != 0 {
                INSTALLED.store(false, Ordering::Release);
            }
        }
    }
}
unsafe extern "system" fn handler(info: *mut EXCEPTION_POINTERS) -> i32 {
    if info.is_null() {
        return 0;
    }
    // SAFETY: Windows supplies live exception pointers during this callback.
    let record = unsafe { (*info).ExceptionRecord };
    if record.is_null() {
        return 0;
    }
    // SAFETY: same OS callback guarantee; only read a fixed-size scalar.
    let category = match unsafe { (*record).ExceptionCode } as u32 {
        0xc0000005 => 1,
        0xc000001d => 2,
        0xc0000094 => 3,
        0xc00000fd => 4,
        _ => return 0,
    };
    // SAFETY: fatal child-process policy. No allocation, locks, formatting,
    // panic, unwind, Vulkan or guest resumption occurs inside this handler.
    unsafe { TerminateProcess(GetCurrentProcess(), 0xe0170000 | category) };
    0
}

/// Deliberately fatal, authored diagnostics for disposable worker processes.
/// No file input is accepted; unsupported modes return without faulting.
pub fn fault_probe(mode: &str) {
    // SAFETY: these intentionally fault in a disposable process; no Rust data
    // is accessed and control does not unwind or return past a native fault.
    unsafe {
        match mode {
            "illegal" => std::arch::asm!("ud2", options(noreturn)),
            "access" => {
                std::arch::asm!("xor rax,rax", "mov rax,[rax]", out("rax") _, options(nostack))
            }
            "divide" => {
                std::arch::asm!("xor ecx,ecx", "xor edx,edx", "mov eax,1", "div ecx", out("rax") _,out("rcx") _,out("rdx") _, options(nostack))
            }
            "stack" => std::arch::asm!(
                "2:",
                "sub rsp,4096",
                "mov byte ptr [rsp],0",
                "jmp 2b",
                options(noreturn)
            ),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    thread_local! {pub static FAIL:Cell<&'static str>=const {Cell::new("")};pub static LIVE:Cell<isize>=const {Cell::new(0)};}
    #[test]
    fn executable_ownership_is_rx_and_construction_failures_release_owners() {
        for point in ["allocate", "after-allocate", "protect", "flush"] {
            FAIL.with(|f| f.set(point));
            assert!(Code::new(&[0xc3]).is_err());
            LIVE.with(|v| assert_eq!(v.get(), 0));
        }
        FAIL.with(|f| f.set(""));
        let code = Code::new(&[0xc3]).unwrap();
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: read-only OS query for our live allocation and correctly sized
        // initialized output buffer; no native guest code is executed here.
        let queried = unsafe {
            VirtualQuery(
                code.pointer.as_ptr().cast(),
                &mut info,
                std::mem::size_of_val(&info),
            )
        };
        assert_ne!(queried, 0);
        assert_eq!(info.Protect, PAGE_EXECUTE_READ);
        FAIL.with(|f| f.set("close"));
        assert_eq!(code.close(), Err(Error::Host));
        LIVE.with(|v| assert_eq!(v.get(), 0));
        FAIL.with(|f| f.set(""));
    }
}
