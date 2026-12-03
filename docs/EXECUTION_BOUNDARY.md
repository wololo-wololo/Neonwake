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
  `nw-host::exec::Code` owns this memory; `nw-exec` only decides what runs in it.
- [Rust FFI](https://doc.rust-lang.org/nomicon/ffi.html): catch Rust panics inside
  each import boundary; never unwind through generated guest frames. Native faults
  terminate a disposable worker process and become stable parent-side diagnostics.
- [Vectored handlers](https://learn.microsoft.com/en-us/windows/win32/api/errhandlingapi/nf-errhandlingapi-addvectoredexceptionhandler):
  install/uninstall explicitly; the handler must not allocate, lock, log or invoke
  Vulkan. Fatal exception categories travel via the process exit status, without
  resuming a potentially corrupted native stack. The handler is
  `nw-host::fault::FaultHandler`; only the `nw-exec-probe` worker installs it.

## Bounded execution profile

Audit all declared function extents before allocating executable storage. Whitelist
individual instruction encodings, operand forms, direct import targets and balanced
stack adjustments. Reject unknown instructions, raw guest pointers, unsupported FS/GS access,
syscalls, arbitrary indirect branches, unwind and recursive callbacks. Direct `Jcc`
and `JMP` branches are admitted to an instruction start of the same function at the
same stack depth; every back-edge among them (including a branch to itself) gets an
inserted safepoint poll, and forward branches, which cannot close a cycle, get none
(#63, see [native safepoint polls](EXECUTION_COORDINATOR.md#native-safepoint-polls)).
`LOOP`/`JRCXZ`, indirect transfers, direct calls and `REP` string instructions are
rejected with a typed `Error::Unpolled` reason.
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
zero-filled; workers share the program memory. Each worker slot gets one page in a
64-page window of guest range [0x60000000, 0x70000000). A run maps it in the first
window that no other mapping overlaps, starting from the runtime's last window, so
runtimes sharing one Memory do not collide. That costs O(log H) when the last window
is free and at most 1,024 map attempts otherwise. Cancellation is cooperative at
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

## Retryable TLS retirement

The audit module privately owns translated bytes, patch offsets and source leases.
It exposes immutable code patched to fixed service/TLS bridges. Worker TLS stores
the original Mapping identity; initialization and service reads/writes acquire
checked leases, so a replacement at the same VA cannot become that worker's TLS.

A snapshot or alias can block cleanup after a worker exits. The runtime retains
that mapping/backing owner and reserves its worker slot until both unmap and free
succeed. `collect_tls()` retries completed workers, and new work first drains this
queue. Active plus pending slots stay capped at 64. `close(&mut self)` leaves the
runtime intact on Busy/BackingInUse so callers can release external pins/aliases
and retry. Successful close drops source leases and callback addresses; later
execution returns Closed. Native release failure remains an error on later closes.
Dropping a blocked runtime instead can retain TLS until shared Memory shutdown.

Cleanup records distinguish a completed unmap from a blocked backing release.
StaleMapping/UnknownBacking mean the original identity is already gone; cleanup
never removes a replacement. The 1/8/64-worker pin tests, alias-blocked free test and
replacement-generation test are part of the integrated suite. See
[combined evidence](INTEGRATION_COHERENCE.md) for current counts and review scope.

## Why the runtime does not use nw-kernel workers

`nw-kernel` already has worker spawn, a panic catch, a TLS-key registry and
shutdown interruption. Each was checked for reuse here, and none fits yet:

- **Spawn.** `Kernel::spawn` takes a `'static` task, and only a `!Send`, `!Sync`
  `Kernel` or a worker's own context can call it. `Runtime::run` lends its code
  cache to a scoped worker and is called from many threads at once (64 held
  workers in the probe). Owning a `Kernel` would make `Runtime` `!Sync`, and
  `'static` tasks would need the code cache behind an `Arc`. The kernel also
  cannot set the 1 MiB worker stack that this boundary documents.
- **Panic catch.** The kernel catches panics at the top of a worker. A panic must
  not unwind through generated guest frames, so `nw-exec` must catch it at each
  import boundary (`nw_exec_import`, and `nw_exec_service` for TLS loads),
  below those frames.
- **Cancellation.** A kernel `CancelHandle` lives in the kernel's state, behind
  one mutex, and is checked in kernel waits. The runtime's caller-owned atomic
  flag is read without a lock at every import call. Moving it into the kernel
  would add that mutex to every import of every worker.
- **Admission and shutdown.** The kernel does not limit how many workers run. The
  runtime's 64-slot bitmap is that limit and also picks each worker's TLS page.
  `run` joins its worker before it returns, so the runtime never has outstanding
  workers for a shutdown to interrupt.
- **TLS.** A kernel `TlsKey` names one `u64` per guest thread, set and read by
  kernel services. The static TLS block here is the 64 bytes of guest memory
  that translated `fs:` loads read, filled from a per-run template. They are different
  things.

If guest code later runs on kernel-managed guest threads, revisit these points.

## Supported profile and costs

The public `nw-exec-probe` worker accepts named authored diagnostics, not executable
paths. `audit` consumes explicit nonoverlapping function extents in initialized RX
loads. The executor supports selected volatile-register integer moves/additions,
ADC, NOP/RET, the alignment query, balanced eight-byte stack adjustments, bounded
red-zone RAX loads/stores, self-XOR XMM instructions, calls through the registered
GOT service token, the static TLS load described above, DEC of a volatile register
and direct `Jcc`/`JMP` branches with polled back-edges (#63). All other encodings fail before RX
allocation. The fixed entry/callback signature is six u64 arguments returning
u64, plus a seventh stack argument that only the runtime passes: the address of the
run's poll cell, which holds the address of the stop flag that inserted polls read.
Guest code cannot address that slot. An import call takes the six argument
registers and the guest's one stack argument slot (`[rsp]` at the call, which the
guest can fill through the red zone before `sub rsp, 8`; imports are admitted only at
that depth, 8, which a compile-time assertion ties to the stub's slot offset), and
returns RAX and RDX:
a fixture import sets RDX to 0, a participant import returns the driver's reply
(see [native participant imports](EXECUTION_COORDINATOR.md#native-participant-imports)).
Each translated import call loads its call-site number into R10D and calls the
`nw_exec_import_entry` stub, which passes the stack slot and site number to Rust and
returns its RAX:RDX pair. R10 and R11 are never guest visible: no admitted encoding
uses them, a SysV call clobbers both, and the translation uses them as scratch. This is
not a general varargs/aggregate/vector ABI.

Caps are 64 functions, 4 KiB input/function, 64 KiB aggregate input, 32 KiB
translated bytes/function and 512 KiB aggregate translation. Runtime limits are
64 live workers, a requested 1 MiB OS stack per worker, 64 canonical TLS bytes per
worker, and callback depth one. The native TLS and poll helpers save the complete
FXSAVE state in an aligned 512-byte frame; the caller saves/restores flags. Each
`Jcc` back-edge expands to 65 translated bytes at stack depth 0 (75 at depth 8), a `JMP`
back-edge to 64 (74), a forward branch to its rel32 form,
and an import call to 65 (its site number, the call and the poll after it), under the same per-function cap. AVX/AVX-512,
arbitrary indirect control flow, general native data pointers and guest unwinding
are not supported. An explicit diagnostic wait import requires cancellation; the
[worker supervisor](WORKER_CONTAINMENT.md) enforces a 120-second test deadline.
It bounds both capture and termination observation, and reports elapsed time,
exit status, and incomplete output separately.

For H loaded segments, F declared functions, B audited input bytes and I import
calls, planning costs O(H log H + F log F + B + (F + I) log H + I log I) time and
O(H + F + B + I) metadata (the I log I term assigns import ids, see
[native participant imports](EXECUTION_COORDINATOR.md#native-participant-imports)). Translation has a fixed expansion bound and no graph
walk or input-controlled recursion; branch targets are found in O(1)
through an instruction-start index of two bytes per input byte. A poll's fast path
is O(1) and flag-free (see the benchmark in the coordinator note). RX construction copies/protects the bounded
output once, and Runtime construction builds the callback table once in O(F log F).
Per-worker context construction shares that table in O(1), TLS allocates 64
logical bytes, and each checked eight-byte service access costs O(log H). Callback
depth and worker count are enforced before expansion/spawn. The diagnostic wait's
duration is governed by cancellation and the parent deadline, not an instruction
throughput guarantee. Independent cost/code review remains required before merge.

## #17 completion evidence

Code/test revision: `75f8cbf6` (later documentation edits do not change executable
code). Rust 1.98.1, x86_64-pc-windows-msvc; Windows build 26200; AMD Ryzen 7 9800X3D.
Baseline target is x86-64/SSE2/FXSAVE; no AVX assumption. GPU/driver: not applicable
to these CPU execution checks. No target-title files were opened or executed.

| #17 requirement | Evidence / result |
| --- | --- |
| Checked authored image, entry, relocations and imports through nw-memory | 40 loader tests; real GLOB_DAT function-token binding used by the executed fixture |
| Malformed inputs reject before execution | Header/range/table/relocation tests; function/stack/opcode/TLS checks; truncations and 10,000 deterministic instruction mutations |
| Exact native result and import/callback round trip | Return 42; six arguments sum to 21; guest import calls host service, which invokes audited guest callback, returning 42 |
| Host/guest register and vector preservation | Assembly sentinels verify Windows nonvolatiles/XMM6-XMM15 and direct SysV nonvolatiles across the import/callback path |
| Alignment and red zone | Entry RSP mod 16 is 8; translated bottom-of-red-zone store/load returns 42; both supported stack states execute TLS correctly |
| TLS and concurrent entry | Template/zero tail in canonical memory; translated FS load observes import writes; flags, argument registers and all XMM0-XMM15 survive TLS translation |
| Fault reporting and unwind policy | Actual access, illegal-instruction, divide and stack-overflow faults each repeated 100 times on dedicated worker stacks; stable fatal exit categories 0xE0170001 through 0xE0170004; Rust import panic returns ImportPanic without crossing guest frames |
| Controlled shutdown | 1/8/64 simultaneously active workers cancelled and joined, 65th rejected, exact TLS counts checked, full cleanup to baseline; each repeated 100 times. A stuck process is killed/reaped after readiness/deadline 100 times |
| Executable ownership | OS VirtualQuery confirms RX; construction-stage failure injection releases owners; explicit close failure invalidates success |
| Unified CPU memory | Data import writes visible through aliases; source/GOT aliases cannot mutate pinned code; TLS uses the same process Memory |

Validation commands and results:

| Command | Result |
| --- | --- |
| `cargo fmt --all -- --check` | Pass |
| `cargo check --workspace --locked --offline` | Pass |
| `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` | Pass |
| `cargo build --workspace --locked --offline` | Pass |
| `cargo test --workspace --locked --offline` | 384 passed, 0 failed, 3 ignored GPU tests |
| `cargo test --workspace --release --locked --offline` | 384 passed, 0 failed, 3 ignored GPU tests |
| `cargo run --locked --offline -p neonwake -- replay fixtures/synthetic/compute-alias.nwfix` | Pass, exact expected outputs |
| `cargo run --locked --offline -p neonwake -- --status` | Authored Windows fixture capability reported; target compatibility remains unverified |
| `cargo clippy -p nw-exec -p nw-loader --all-targets --target x86_64-unknown-linux-gnu --locked --offline -- -D warnings` | Pass; compilation/Clippy only, no Linux runtime claim |

The 12 execution tests are included in each workspace count. Native Windows tests
are mandatory on Windows x64, with no ignored execution tests. Linux builds retain
the safe loader/audit paths and report native execution unsupported. SPIR-V, GPU
completion/publication, game boot, rendering and performance were not tested here.

Ten compiled execution mutants were caught on the final implementation: wrong
red-zone addressing, dropped source pins, ignored import token, missing TLS
initialization, wrong callback result, wrong native fault category, non-executable
code, wrong TLS offset, broken flag restoration and clobbered XMM0 after TLS restore.
Mutation edits were restored; no deliberately broken source is committed.

Growth evidence is deterministic rather than timing-based:

| Input | Observed bounded result |
| --- | --- |
| 16 / 256 / 4,096 simple source bytes | 32 / 272 / 4,112 translated bytes |
| 1 / 8 / 64 six-byte functions | 22 / 176 / 1,408 translated bytes |
| 1 / 16 / 128 static TLS loads | 51 / 561 / 4,369 translated bytes |
| 1 / 16 / 128 polled loops (#63), depth 0 / depth 8 | 84 / 1,089 / 8,593 and 102 / 1,257 / 9,881 translated bytes |
| 1 / 16 / 128 polled `JMP` loops (#63), depth 0 / depth 8 | 83 / 1,073 / 8,465 and 101 / 1,241 / 9,753 translated bytes |
| 1 / 16 / 128 import calls in one function (#63) | 90 / 1,065 / 8,345 translated bytes |
| 1 / 8 / 64 held native workers | +64 / +512 / +4,096 logical TLS bytes; +1 / +8 / +64 backings and mappings, then exact baseline after joining |

These are execution-boundary acceptance results, not measured title performance.
Construction injection does not exhaust every possible kernel failure, and Linux
runtime execution/CI are not claimed. A failed OS release is reported and may leak
that allocation until worker exit; it cannot produce successful cleanup evidence.

## Remaining work before title boot

The general CPU path (#63) starts with the [execution coordinator](EXECUTION_COORDINATOR.md):
participant roster, safepoints, import phase transfers and the #64 memory-port contract.

Console-specific containers/modules, complete required import services, broader
instruction and data-pointer translation, ELF/console TLS metadata/relocations and
module lifecycle still need their own validated profiles. The
[static TLS plan, thread pool and guest threads](TLS_LIFECYCLE.md) are the first #66 slices, and the
[initializer lifecycle planner](INIT_LIFECYCLE.md) is slice 4.
A bounded iced-x86 decoder adapter exists as an experiment that admits nothing;
see [CPU_DECODER.md](CPU_DECODER.md). Native unwinding, dynamic
code mutation and unconstrained guest callbacks are rejected. Integration with CPU
services and guest GPU submission must preserve canonical ownership and ordered
writeback; these tests do not establish GPU unified-memory coherence. Real title
boot and every playability gate remain unverified. #17's authored-fixture proof does
not close those separate requirements.

The implementation is ready for independent review. This report does not claim an
independent review, successful CI run, merge or issue closure.
