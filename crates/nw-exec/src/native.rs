//! Windows-only unsafe execution/OS boundary. No guest-format parsing here.
//! Executable memory itself is owned by `nw_host::exec`.
pub(crate) use nw_host::exec::Code;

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
