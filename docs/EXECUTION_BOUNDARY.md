# Windows x64 fixture execution (#17)

Research and implementation contract, 2 December 2026. The issue's public
acceptance gate is an authored unencrypted fixture with exact execution results,
imports/callbacks, ABI preservation, TLS, threads, faults and shutdown. Broader
console formats and target boot are explicitly separate. No game input is needed.

## Source-backed decisions

- [AMD64 ABI](https://gitlab.com/x86-psABIs/x86-64-ABI/-/raw/master/x86-64-ABI/low-level-sys-info.tex):
  SysV argument registers, nonvolatile registers, stack alignment and 128-byte red
  zone differ from the host ABI. Treat guest code as SysV, not a Windows function.
- [Microsoft calling convention](https://learn.microsoft.com/en-us/cpp/build/x64-calling-convention):
  Windows uses RCX/RDX/R8/R9 and shadow space; XMM6-XMM15 and RDI/RSI are nonvolatile.
  Use Rust's explicit sysv64 boundary with independent assembly sentinel checks.
- [Windows stack usage](https://learn.microsoft.com/en-us/cpp/build/stack-usage):
  bytes below physical RSP are volatile. Translate supported guest red-zone accesses
  into reserved stack space above physical RSP. Reject other stack/memory patterns.
- [Thread stacks](https://learn.microsoft.com/en-us/windows/win32/procthread/thread-stack-size):
  OS threads own reserved/committed stacks with guard pages. Enter on dedicated,
  bounded-stack worker threads instead of switching RSP behind the Windows TEB.
- [VirtualProtect](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualprotect):
  code starts RW, transitions to RX and flushes the instruction cache. Never RWX.
- [Rust FFI](https://doc.rust-lang.org/nomicon/ffi.html): catch Rust panics inside
  each import boundary; never unwind through generated guest frames. Native faults
  terminate a disposable worker process and become stable parent-side diagnostics.
- [Vectored handlers](https://learn.microsoft.com/en-us/windows/win32/api/errhandlingapi/nf-errhandlingapi-addvectoredexceptionhandler):
  install/uninstall explicitly; the handler must not allocate, lock, log or invoke
  Vulkan. Fatal exception categories travel via the process exit status, without
  resuming a potentially corrupted native stack.

## Bounded execution profile

Audit all declared function extents before allocating executable storage. Whitelist
individual instruction encodings, operand forms, direct import targets and balanced
stack adjustments. Reject unknown instructions, raw guest pointers, unsupported FS/GS access,
syscalls, arbitrary indirect branches, loops, unwind and recursive callbacks.
Native translation is a derived immutable code cache, not another guest-memory
source of truth. Hold canonical read leases for code and import slots while it is
used. Guest data and per-thread TLS use checked nw-memory operations through real
imports. A supported `mov rax, fs:[disp32]` with an absolute negative offset in
[-64,-8] is translated to the current thread's canonical 64-byte TLS block. The
virtual thread pointer follows that block. No instruction reads or changes the host
FS/GS registers. Other segment forms and native console TLS models reject.

All entry and callback calls use the same validated code. Imports have explicit
guest address tokens resolved by the loader, with no host pointers in guest data.
TLS has independent canonical backing per worker, initialized from a template and
zero-filled; workers share the program memory. Cancellation is cooperative at
imports and enforced by a parent process deadline as a final bound. Kill is followed
by wait; no forced thread termination inside a live runtime.

This is not a security sandbox for arbitrary native code. Public execution probes
accept only self-authored fixtures, never paths to arbitrary executable files.
Before a future broader execution profile, expand the decoder, pointer translation,
ABI signatures, TLS relocations, unwind/fault policy and service implementations.

## TLS instruction refinement

The AMD64 ABI identifies FS as the thread pointer. The fixture supplies an explicit
static TLS template to each worker; it does not pretend that a Rust thread-local
variable is the guest's data allocation. Template bytes and the zero tail live in
the program's canonical Memory. The host thread-local context only selects that
backing. Supported negative-offset loads call a private translation helper that
preserves flags, volatile integer registers and FXSAVE/FXRSTOR state, including all
16 XMM registers, while returning the loaded value in RAX. A checked import changes
the same bytes, and subsequent translated TLS instructions observe the change.

The helper uses a real aligned stack frame. Native tests exercise both supported
guest stack alignments, argument registers, carry flags, all XMM sentinels, the zero
tail and concurrent template isolation. No PT_TLS/TCB/DTV or console TLS relocation
layout is claimed; those need a separate format/service profile before title boot.

Audit uses nonblocking read leases. A competing writer returns Busy, and a later
failure releases earlier pins. A code cache cannot silently outlive its canonical
source ownership. The process budget, rather than only the original image size,
limits subsequent TLS allocations.
