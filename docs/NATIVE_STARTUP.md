# Native Rust startup

On Windows x86-64, select `startup-run --deferred-stops --engine native`.
The default remains `--engine checked`. The selection is recorded in public
evidence; it is never inferred from environment variables or CPU capabilities.
Both modes retain deferred-import stops and report startup as untested.

The native engine executes admitted x86-64 arithmetic and vector instructions
on the host CPU. It does not need a Rust semantic implementation of each such
opcode. The Rust broker still owns calls, returns, branches, imports, callbacks,
logical CPU permits, TLS checks and canonical memory ownership. Instructions
outside the native profile use the existing checked path before any native
execution; an observed native fault is terminal and is never replayed.

## Kyty comparison and provenance

The investigation used these public revisions:

- [KytyPS5 runtime linker, d3e3251](https://github.com/KytyPS5/KytyPS5/blob/d3e325159e5ce6cdb580c6f6b360430489fd0cda/src/loader/runtimeLinker.cpp).
- [Kyty runtime linker, 4733b7e](https://github.com/InoriRus/Kyty/blob/4733b7e1c91b10554a52007903d74dc76c39a230/source/emulator/src/Loader/RuntimeLinker.cpp).

Their relevant sequence is image mapping, import relocation, static TLS,
initializers, a guest stack/argument frame, and native SysV x86-64 entry.
Executing ordinary guest instructions on the CPU is the important difference
from Neonwake's previous checked instruction loop. Neonwake already supplies the
linking, initialization and service lifecycle; the new Rust path reuses them.

The implementation here is authored Rust using the Windows debugging/mapping
APIs and iced-x86. It does not compile a C++ bridge or copy Kyty's entry assembly,
host TEB modifications, instruction NOP patches or title-specific workarounds.
Kyty and KytyPS5 remain credited in the README and existing licence notices.

## Process and executable ownership

Rust creates a minimal authored PE32+ bootstrap with one RX section, an INT3/UD2
entry, and no imports, TLS callbacks or external code. After writing it, the
broker opens a read handle that denies writers and deletion, verifies the bytes,
and keeps that handle through retirement. Before the first child continuation,
the actual image handle from `CREATE_PROCESS_DEBUG_EVENT` must have the same file
identity. The broker reopens that actual stream by handle with write sharing
denied, verifies its bytes too, and retains it. Cleanup marks the owned file for
deletion by handle, never by resolving its path again.

Windows loader events occur before the exact authored entry trap. The broker
then suspends any loader helper threads, initializes x87, MXCSR and XMM/YMM state
with an authored private prologue, and requires its exact completion trap.
Canonical sections are attached only afterwards. No guest instruction executes
on a Rust stack or can return into a Rust frame.

The outer job permits the broker and at most four guest processes, matching the
thread-pool capacity. Each guest has its own one-process, memory-limited,
kill-on-close job. The original checked worker's one-process requirement is
unchanged. Process containment is not an operating-system security sandbox.

## Block admission and native state

The compiler emits at most 128 source instructions, a publication MFENCE and an
authored INT3. It uses a positive instruction policy and host feature checks,
including BMI1/LZCNT checks: unsupported TZCNT/LZCNT encodings must not silently
execute their older BSF/BSR meanings. RIP-relative operands retain their original
absolute addresses or relocation is refused.

All control transfers, FS/GS-relative accesses, system instructions, HLE/RTM,
and unqualified memory effects return to the checked broker. Register-only
operations can share a block. An admitted memory block contains exactly one
explicit fixed-width operand, at most 32 bytes, with a 64-bit address. Implicit
stack/string effects, VSIB gathers, masked or conditional memory operations,
bit-indexed memory and non-temporal stores are not in this native memory profile.
This policy is separate from semantic instruction emulation.

Native cache entries are derived from retained immutable code leases. The cache
is bounded to 65,536 entries and 32 MiB per diagnostic 4 GiB module slot. Small
blocks share 64 KiB cache pages. Appending a disjoint block happens only while the
child is stopped: RX becomes RW, new bytes are copied, RX is restored and the
instruction cache is flushed. Previously published block bytes never change;
no page is writable and executable simultaneously.

Integer context updates preserve OS-owned FP state. Windows InitializeContext,
GetThreadContext and LocateXStateFeature provide full XMM/YMM handoff to the
checked Machine state; the code does not guess extended-state offsets. This
preserves vector values across checked TLS operations and callbacks. x87 and
MXCSR remain in the native thread across these integer/vector transfers.

## Canonical bytes and retirement

Before a memory instruction, Rust checks the complete logical operand against
the active CPU epoch and TCB guard. Only then does it map the operand's one or
two OS pages from that same canonical Host backing into the child, NX, with the
required permission. Backing offsets must be congruent with guest page offsets.
OS page padding does not expand the logical access permission. There is no
shadow data copy or copy-back phase.

A backing-wide native gate excludes safe host aliases while raw execution is
active. Code-lease reads are serialized with that gate by the coordinator. The
native block also holds the logical CPU permit. Completion requires the primary
PID and TID, a first-chance breakpoint at the exact authored trap, and the expected
post-INT3 RIP. Every remote canonical view is removed before the block returns
and its backing gate is released. Consequently no parked participant retains
storage that a service has freed or removed from its memory budget.

Unknown events, native faults and deadlines terminate the guest. The process
must be positively reaped before a terminal path releases its backing gates.
If confirmation fails, the backing owners and exclusion gates are retained;
ordinary CPU or GPU reuse is not authorized by an attempted kill.

Initializers still execute checked, including the delegated preinit load watch.
Native entry starts only after those checks succeed. Import return slots are
re-read from canonical memory after the service, preserving the existing
callback/return protocol rather than restoring an old stack snapshot.

## Evidence and complexity

`engine`, `backend`, `native_blocks` and `native_instructions` distinguish the
selected architecture from work actually completed. Native counts cover all
participants of the retained Machine and exclude authored fences/traps and
checked fallback. Only an exact completion trap retires a block. A native fault
records its exact logical source PC when the OS exception names an emitted
instruction boundary. Counts then exclude the incomplete block and are a lower
bound; no prefix is fabricated or replayed. Private PCs, bytes, arguments and
identities remain in ignored evidence.

For K cached entries and M frozen mappings, cache lookup is O(log K), a cold
compile is O(N) time/space for N <= 128, and operand resolution is O(log M).
The production epoch wrapper supplies at most one backing and two pages, so
mapping/gating work is constant per memory block. XSTATE buffers are capped at
64 KiB. Each native block still requires a debugger round trip and two vector
context transfers; this is not a claim that memory-heavy code is faster than
the interpreter. Limits bound code-cache bytes, entry metadata, events, threads,
process memory, instruction budget and wall time.

Validation uses authored instructions and canonical aliases: BMI and vector
families, stack/branch/return equivalence, TLS/vector handoff, precise budget
prefixes, fault PCs, read-only and logical-tail refusal, offset-preserving page
crossings, bootstrap identity, and retention after unconfirmed retirement.
These CPU checks do not prove GPU rendering or target startup.

## Validation checkpoint (2026-12-05)

Windows x86-64 validation passed formatting, workspace Clippy with and without
GPU features, and the optimized GPU-feature launcher build. Both debug and
release workspace suites passed 1,999 tests each (153 ignored each). The
GPU-feature launcher unit suite passed 77 tests (3 ignored); synthetic compute
replay and the status command also passed. These are separate from hardware GPU
validation, which was not performed for this CPU change.

Eight native-process tests, six native Machine tests, the service/callback test,
and three host ownership/control-state tests each passed 100 repetitions: 1,800
individual test runs. Five isolated mutations were rejected by their targeted
regressions: incorrect budget prefixes, lost vector handoff, early gate release,
accepted cache overlap, and bypassed bootstrap identity. Every mutated source
file was restored byte-for-byte. Independent review covered correctness,
ownership, unsafe boundaries and the complexity bounds above.

Debug and optimized private target runs agreed: both initializers completed,
entry reached 252,071 confirmed instructions, and 109,260 native blocks retired
183,053 source instructions. The next stop was a deferred kernel TSC-frequency
query, not an instruction-admission failure. Cleanup succeeded and input hashes
were unchanged. GPU mode was off, no frame was produced, and target startup
remains unproven. Private coordinates and import identities are not included here.

## API references

- [Windows debugging events](https://learn.microsoft.com/en-us/windows/win32/debug/debugging-events)
- [CREATE_PROCESS_DEBUG_INFO image handle](https://learn.microsoft.com/en-us/windows/win32/api/minwinbase/ns-minwinbase-create_process_debug_info)
- [PE format](https://learn.microsoft.com/en-us/windows/win32/debug/pe-format)
- [MapViewOfFile3](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-mapviewoffile3)
- [InitializeContext](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-initializecontext)
- [LocateXStateFeature](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-locatexstatefeature)
- [Working with XState Context](https://learn.microsoft.com/en-us/windows/win32/debug/working-with-xstate-context)
- [iced-x86 UsedMemory](https://docs.rs/iced-x86/1.21.0/iced_x86/struct.UsedMemory.html)
