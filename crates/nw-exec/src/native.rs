//! Windows-only unsafe execution/OS boundary. No guest-format parsing here.
//! Executable memory itself is owned by `nw_host::exec`.
pub(crate) use nw_host::exec::Code;

/// Six SysV register arguments, then the poll cell's address on the stack.
pub(crate) type Entry = unsafe extern "sysv64" fn(u64, u64, u64, u64, u64, u64, u64) -> u64;
/// Calls the function at `address` with the six-u64 SysV signature, passing
/// `poll`, the address of a poll cell, as the seventh (stack) argument that
/// inserted polls read.
///
/// # Safety
///
/// The caller must ensure that `address` is [`Code::address`] of a `Code`
/// whose bytes are a patched translation as described on
/// [`crate::audit::Translation`], that this `Code` is neither closed nor
/// dropped before the call returns, and that `poll` is the address of an
/// `AtomicPtr<AtomicBool>` (the poll cell) that, until the call returns,
/// stays live, always points to a live `AtomicBool`, and is stored to only by
/// the calling thread.
pub(crate) unsafe fn invoke(address: usize, args: [u64; 6], poll: u64) -> u64 {
    // SAFETY: `transmute` needs equal sizes, which the compiler checks, and a
    // valid result: a function pointer must be non-null. By the precondition,
    // `address` came from `Code::address`, the integer of a `NonNull` pointer.
    let entry: Entry = unsafe { std::mem::transmute(address) };
    // SAFETY: calling a function pointer needs the callee to have this exact
    // ABI and signature and to be live, with no UB in its body. By the
    // precondition and `Code::new`'s invariant, `entry` is the first byte of
    // live read-execute memory holding a patched translation, which by the
    // `Translation` invariant has the `Entry` ABI, touches only its own stack
    // frame and argument slot, only reads the poll cell and the flag byte it
    // points to, and calls only `nw_exec_import_entry`, `nw_exec_tls_load`
    // and `nw_exec_poll`. `nw_exec_import_entry` reads only its own frame and
    // the guest's stack argument slot, which is in the translation's frame
    // (`Translation` places it at [rsp + 128] at the call; the stub reads it
    // at `audit::IMPORT_SLOT`, and imports are admitted only at
    // `audit::IMPORT_DEPTH`, where it is guest data), and calls
    // `nw_exec_import` with a 16-byte aligned stack, passing that slot's value
    // and the site number as integers; the result pair is returned in RAX:RDX,
    // the SysV return registers of `nw_exec_import`'s `Pair`. By the
    // precondition the code and the cell are live for the call. The
    // cell is stored to only by this thread (in Rust code the translation
    // calls), so its plain load cannot race; the flag may be stored to by
    // other threads, but an aligned byte load is single-copy atomic on x86-64
    // and acts as a relaxed atomic load, so it races with no store either.
    unsafe { entry(args[0], args[1], args[2], args[3], args[4], args[5], poll) }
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
unsafe extern "C" fn nw_exec_invoke(address: usize, poll: u64) -> u64 {
    // SAFETY: `invoke`'s precondition is this function's precondition.
    unsafe { invoke(address, [1, 2, 3, 4, 5, 6], poll) }
}

std::arch::global_asm!(
    r#"
// Saves every SysV volatile integer register except RAX, and the FXSAVE
// state (all XMM, x87 and MXCSR), on a 16-byte aligned frame. The caller's
// RSP is 8 mod 16 (a call just pushed the return address). [rsp+512] is free.
.macro nw_exec_save_volatile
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
.endm
.macro nw_exec_restore_volatile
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
.endm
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
    sub rsp, 216
    mov [rsp+192], r8
    mov [rsp+200], r9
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
    sub rsp, 8
    push qword ptr [rsp+208]
    call r11
    add rsp, 16
    jmp 5f
4:  mov rdx, [rsp+200]
    call nw_exec_invoke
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
    add rsp, 216
    pop r15
    pop r14
    pop r13
    pop r12
    pop rsi
    pop rdi
    pop rbp
    pop rbx
    ret

// Target of every translated import call. On entry R10D is the call site's
// number, [rsp] returns into the translation, RSP is 8 mod 16 and the guest's
// stack argument slot is at [rsp+IMPORT_SLOT]: imports are admitted only at
// guest stack depth IMPORT_DEPTH (8), where that slot is guest data (see
// `audit::IMPORT_DEPTH`). Calls nw_exec_import(six argument registers, that
// slot, the site) with a 16-byte aligned stack and returns its RAX:RDX pair.
// Every other register is as SysV leaves it after a call: R10 and R11 are
// never guest visible.
.global nw_exec_import_entry
nw_exec_import_entry:
    mov r11, [rsp+{import_slot}]
    sub rsp, 8
    push r10
    push r11
    call nw_exec_import
    add rsp, 24
    ret

.global nw_exec_tls_load
nw_exec_tls_load:
    nw_exec_save_volatile
    mov edi, 8
    movsxd rsi, r11d
    xor edx, edx
    xor ecx, ecx
    xor r8d, r8d
    xor r9d, r9d
    call nw_exec_service
    nw_exec_restore_volatile
    ret

// Slow path of an inserted poll. Preserves every register except R11, which
// returns nw_exec_safepoint's result (nonzero: leave the guest frame), and
// the flags. R11 is never guest-visible; back-edge polls save the flags.
.global nw_exec_poll
nw_exec_poll:
    nw_exec_save_volatile
    mov [rsp+512], rax
    // Clobber what the callee may clobber, so a missing restore always fails
    // the preservation tests instead of depending on compiler register use.
    .irp reg,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    pxor xmm\reg, xmm\reg
    .endr
    .irp reg,rax,rcx,rdx,rsi,rdi,r8,r9,r10,r11
    or \reg, -1
    .endr
    call nw_exec_safepoint
    mov [rsp+520], rax
    mov rax, [rsp+512]
    nw_exec_restore_volatile
    ret
    .p2align 4
nw_exec_ones:
    .quad -1,-1
"#,
    import_slot = const crate::audit::IMPORT_SLOT,
);
unsafe extern "C" {
    fn nw_exec_sentinels(address: usize, callback: u64, guest_mode: u64, poll: u64) -> u64;
    fn nw_exec_tls_load();
    fn nw_exec_poll();
    fn nw_exec_import_entry();
}
pub(crate) fn import_address() -> usize {
    nw_exec_import_entry as *const () as usize
}
pub(crate) fn tls_address() -> usize {
    nw_exec_tls_load as *const () as usize
}
pub(crate) fn poll_address() -> usize {
    nw_exec_poll as *const () as usize
}
/// Returns 0 if `address` returned 42 and the checked registers survived, and
/// 1 otherwise. RBX, RBP and R12-R15 are always checked. Mode 0 calls it
/// through `nw_exec_invoke` and also checks RDI, RSI and XMM6-XMM15 (Windows).
/// Mode 1 calls it directly with SysV arguments (2, 25, `callback`). Mode 2
/// calls it directly and also checks RDI, RSI and all 16 XMM registers. Every
/// mode passes `poll` as the seventh entry argument.
///
/// # Safety
///
/// The caller must meet the [`invoke`] contract for `address` and `poll`.
/// `callback` and `mode` may be any value: `callback` only reaches guest code
/// as an integer.
pub(crate) unsafe fn sentinels(address: usize, callback: u64, mode: u64, poll: u64) -> u64 {
    // SAFETY: `nw_exec_sentinels` is the assembly above. It follows the Windows
    // x64 ABI: it saves and restores every Windows nonvolatile it changes,
    // keeps RSP 16-byte aligned with 32 bytes of shadow space at each call and
    // touches only its own frame. It then either calls
    // `nw_exec_invoke(address, poll)` (mode 0), whose precondition is
    // `invoke`'s, or calls `address` as an `Entry` with integer arguments and
    // `poll` in the seventh argument's stack slot, which is what `invoke` does.
    // Both are covered by this function's precondition.
    unsafe { nw_exec_sentinels(address, callback, mode, poll) }
}
