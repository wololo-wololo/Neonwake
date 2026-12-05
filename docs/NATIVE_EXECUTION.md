# Native pointers and canonical guest-stack execution

Implements the [researched design](NATIVE_EXECUTION_PLAN.md).
`CheckedCanonicalPort::native` selects `ExactNative` and reports
`PortKind::NativeCanonical`: actual fixed OS aliases and checked pointer-backed
execution. This does not execute arbitrary unvalidated native bytes or establish
target-title startup/playability.

## Native ownership

`nw-host::native::NativeSpace` reserves bounded address envelopes. Windows splits
only owned placeholders and replaces exact pieces with shared section views;
Linux reserves with NOREPLACE and verifies the returned address before replacing
its own reservation. Foreign host mappings are never replaced. Windows views
need initial RW maximum access, followed immediately by NOACCESS before exposure;
mapping them initially NOACCESS prevents later RW activation. All accessible
extents and backing offsets are whole pages. Gaps remain reserved/inaccessible
and data is always NX.

`CpuEpoch::enable_native` attaches aliases to canonical ownership. Safe copies
validate ranges and use exact mapped pointers. `native_space` lends a restricted
borrow which cannot move or replace its owner. Its unsafe `with_pointers` callback
validates requested pointer extents and acquires backing-wide gates under short
backing locks, then drops those locks before the callback. Ordinary host aliases
return WouldBlock while gated. Callers must obey permissions/alignment/race rules,
join every raw-pointer user before return or unwind, and never use pointers later.
An arbitrary saved raw address cannot be distinguished after VA reuse: stale
capability rejection does not detect misuse of an escaped address.

The coordinator retains NOACCESS views/reservations across services and GPU work,
reactivating only after fresh CPU byte ownership. Reservation/map counts do not
increase at these handoffs. Writable backings seal once. Code pins exclude every
writer through every alias. Refreeze requires an empty roster, releases retained
native mappings and issues fresh identities. Placement failure after OS work is
terminal. Uncertain activation/revocation closes memory and retains views/backing
reservations. Unsealed native drop quarantines ownership; forgetting it retains
ownership. `Memory::take_native_failure` retains primary and cleanup diagnostics.
No exception is recovered and no instruction/atomic is retried.

## Canonical subset executor

`machine::Machine` fetches/decodes on demand from pinned executable ranges,
including ranges from a `LoadedProgram`; it needs no complete function list.
`Registers` holds logical guest RIP/RSP, all integer registers, flags and FS/GS
bases and sixteen logical YMM byte arrays. Calls push logical guest next-PCs. Variable frames, red-zone operands,
stack pivots and pointers into stacks use canonical memory. Host helper frames
and callback continuations never reside on guest stacks.

Admitted forms: scalar MOV, MOVZX/MOVSX/MOVSXD, LEA; integer add/subtract with
carry, logic, comparisons, INC/DEC/NEG/NOT, shifts, two/three-operand IMUL;
PUSH/POP/LEAVE, near direct/indirect CALL/JMP, Jcc, RET/RET imm16, SETcc/CMOVcc;
XCHG/XADD/CMPXCHG and LOCK ADD. Addressing includes GPR/SIB, RIP-relative and
FS/GS with decoded address-size behavior. Width-correct register effects include
false dword CMOV, zero-count dword shifts and failed register CMPXCHG.

The [startup vector subset](STARTUP_VECTOR.md) additionally admits VEX.128
VXORPS and VEX.128/256 VMOVUPS and VEX.128/256 VMOVDQU, with register, load and
store forms, plus VPADDQ and VMOVQ/VPEXTRQ to r64/m64. VEX.128 vector register
writes zero the upper YMM half; VEX.256 moves replace the full YMM. Each memory
operand is one checked canonical copy of its full width (4, 8, 16 or 32 bytes).

Each instruction stages registers until its memory operation succeeds. Imports
use actual canonical return/argument slots; service stack writes survive resume.
Callbacks use bounded host continuation records and lower guest frames while
preserving the suspended red zone. Exit/destructor callbacks use existing replies.
Every instruction and service/callback transition polls and consumes explicit
budget. Guest recursion uses canonical bytes and an iterative host loop.

The admitted user-address profile is lower canonical 48-bit x86-64. Accesses must
fit one mapping; ordinary cross-page accesses within it work. Mixed-mapping
operations, REP/string partial progress, far/system/segment-control forms,
non-temporal stores, other SIMD forms, floating-point arithmetic and unlisted
instructions stop explicitly.
Subword shifts with masked counts >= operand bits stop outside the defined flags
profile. Atomics require naturally aligned 1/2/4/8-byte operands in one mapping
and execute in one coordinator transaction. Indivisibility comes from the epoch
and transaction lock, including native storage; this is not a hardware LOCK/JIT
fast path. Unknown indirect targets and source modification reject. Self-modifying
code needs a separate protocol.

This supplies general canonical stack/data addressing for admitted scalar
instructions, not complete x86 coverage or the final production CPU architecture.
Pointer-backed interpretation has no claimed native-code throughput advantage.
The older fixture runtime remains separately supported under its original scope.

## Validation and costs

Authored checks cover alias bytes/versions, collisions, partial OS failures,
primary plus cleanup diagnostics, late raw writers/shutdown and fresh mapping
identities. Child processes observe actual readonly/NOACCESS/guard/cross-page
faults. Executor checks cover 4000 nested guest calls, stack operand timing,
services/callbacks, widths/SIB/TLS, atomic alias contention and 4096 independent
host arithmetic/flags comparisons. Hardware checks run guest pointer stores,
post-seal service updates, actual Vulkan publication and guest pointer loads for
1/64/1024 words, with exact bytes and retained reservation/map counts. Existing
scheduler device/publication/retirement fault checks remain separate evidence.
Final source, totals, stress, mutations and review are recorded on the PR.

### Acceptance evidence (3 December 2026)

Runtime/test source `7cdae035` passed clean Windows formatting, workspace
check/build/Clippy, replay/status, and debug/release: 914 tests each, zero failed,
60 SDK/GPU/benchmark tests excluded by default. Separate Vulkan/replay runs passed
121 each; canonical GPU handoff passed two each and exact-native GPU handoff one
each. Host/memory fault-enabled runs passed 88 each with one existing timing test
ignored. Rust remained 1.98.1. GPU: RTX 5090 / driver 617.42, implicit layers
disabled and Khronos synchronization validation retained.

`cb14af29` changes only the fault test's platform expectation: Linux reserves
exact page extents and does not perform Windows placeholder splits. The preceding
Ubuntu CI run failed on that assertion and cancelled Windows; it is retained as
failed evidence. Native runtime code is identical. The Windows native suite and
Windows/Linux fault-enabled Clippy pass after the correction. Exact published
Windows/Ubuntu CI status is recorded on PR #87 rather than inferred from these
local checks.

A clean `cb14af29` sweep passed 100 repetitions of five test executables: 500 fresh
processes, 3200 passes, zero failures/ignores, 71.501 seconds. It covers native
aliases/protection faults, epochs/late writers/shutdown, scalar stack execution,
atomic contention, provider refreeze and actual GPU handoff. Source and executable
hashes were unchanged. Nine compiled mutations were caught at `886ff8cd`; a tenth
import-guard mutation was independently caught at `7cdae035`. Restored tests pass
and every original archive file matches its source hash.

Independent review approved correctness, unsafe obligations and bounded costs at
`7cdae035`, then approved the platform-only test correction. Independent checks
include 1080 host arithmetic/flags cases, nested callback/import continuations on
both providers, and three additional native failure boundaries. Hardware results
above are author-run evidence. The initial Windows NOACCESS construction attempt
failed before the documented RW-then-mask correction; it is not acceptance evidence.

### Measured growth

An isolated release probe of the same runtime measured all nine combinations of
1/8/64 aliases and 4KiB/64KiB/1MiB canonical backing sizes. For A aliases, each case
used exactly A reservations, A maps and 3A protections through initial masking,
activation and revocation. Windows used A additional splits for 4KiB extents and
zero for the other sizes. Reserved VA was A times 64KiB, 64KiB or 1MiB respectively;
the canonical backing stayed one allocation of the selected size. Single-sample
placement times (including backing/metadata allocation) ranged from 10 to 404
microseconds. Activation, full write/read through the first/last alias and
revocation ranged from 10 to 838 microseconds; that timer also includes allocating
and initializing two probe buffers and checking their equality. With one alias,
the first and last alias are the same. These are diagnostic observations, not a
throughput guarantee.

The instrumented actual-GPU oracle measured:

| Guest words | Upload/output bytes | Peak Vulkan allocation bytes | Peak scheduler-accounted bytes | GPU phase microseconds | Pending polls |
| --- | --- | --- | --- | --- | --- |
| 1 | 4 | 48 | 20 | 2179 | 1093 |
| 64 | 256 | 768 | 1280 | 2103 | 916 |
| 1024 | 4096 | 12288 | 20480 | 2126 | 1014 |

Every case observed one actual completion and one publication, with no live GPU
batches/bytes after retirement. Four native maps/reservations stayed constant;
the count reached 16 protections at CPU readmission and reserved VA was 256KiB.
All three canonical allocations totalled 192KiB. Conservative CPU sealing advanced
two writable 64KiB backings (128KiB invalidation scope), although these programs
wrote only the data bytes in the table and did not modify their stack. It does not
copy 128KiB or claim fine-grained dirty tracking. A finer tracker could reduce that
invalidation scope but has not been implemented or benchmarked. Output bytes were
checked exactly; no fault recovery occurred. Child fault diagnostics are separate.
Pending polls are observations of unfinished work, not a measured stall duration.
Process peak host memory and title-scale throughput remain unmeasured; the Vulkan
allocation and scheduler accounting columns do not represent physical residency.

For M<=4096 native runs/B backings, validation/order is O(M log M), placement and
phase masking O(M) OS calls, gate ordering O(B log B), seal O(B), metadata O(M+B).
Copies are O(log M + width) plus a short backing lock. The 1/8/64-alias by
4KiB/64KiB/1MiB matrix counts actual reservation/map/protection calls. First entry
maps each alias once, masks once at construction, then once per activation and
revocation. Requested VA bytes include gaps/aliases; canonical allocated bytes
are separate. Neither is physical residency.

Machine construction is O(R log R + R log M), O(R) metadata, R<=4096 and 64MiB
aggregate code extent, without a whole-code copy. Each step is
O(log R + log M + width), decoding <=15 bytes into a fixed three-operand record
without per-step heap allocation. Callback storage is <=8 register records.
16/256/4096 NOPs plus RET execute exactly 17/257/4097 instructions.

Use Rust 1.98.1 and CPU_PROVIDER.md workspace checks. Additional commands:

```text
cargo test -p nw-host -p nw-memory --features nw-memory/fault-injection --locked
cargo test -p nw-exec --test machine --locked
cargo test -p nw-exec --features gpu --test native_gpu --locked -- --ignored --test-threads=1
```

Repeat with `--release`. GPU acceptance requires Khronos synchronization
validation and explicitly disables implicit layers. Miri cannot run the real OS
mappings, inline instruction or Vulkan oracles; native Windows/Linux checks and
independent unsafe review remain required. No donor code or new third-party
dependency was added. The explicit test-only memory fault feature forwards the
existing host harness; runtime dependencies do not enable it.

The checked machine also admits 16/32/64-bit `LZCNT` register and memory
sources. It computes a width-limited count, CF for zero input, and ZF for a
zero result, following the [Intel instruction reference](https://cdrdv2-public.intel.com/868140/253666-089-sdm-vol-2a.pdf).
Undefined arithmetic flags are preserved deterministically. Reads complete
before state changes, and ordinary 16/32/64-bit destination write rules apply.
This operation has constant time and storage cost.

The checked machine admits `POPCNT r16/r32/r64, r/m16/r/m32/r/m64`, following
the [Intel POPCNT instruction reference](https://cdrdv2-public.intel.com/671110/325383-sdm-vol-2abcd.pdf#page=1139).
Only source-width bits contribute; 16-bit destinations preserve upper bits and
32-bit destinations zero-extend. ZF reports a zero source; CF/PF/AF/SF/OF clear,
and other flags retain their values. The source read completes before any
register, flag or RIP change, including when destination and address base alias.
Locked and malformed encodings refuse. This adds no host feature requirement,
CPUID emulation or native-fixture admission. Counting uses fixed-width Rust
`count_ones`, O(1) time/storage, no allocation; memory operands add the existing
canonical lookup and a 2/4/8-byte read. Authored tests cover those three sizes,
all counts/bit positions, aliases, exact boundaries, readonly reads and faults
on both canonical backends.

The checked machine admits the 32/64-bit VEX `MULX` forms described in the
[Intel instruction reference](https://cdrdv2-public.intel.com/858447/253667-088-sdm-vol-2b.pdf#page=161).
The width-limited EDX/RDX and explicit source produce an unsigned double-width
product. Operand one receives the high half, operand two the low half; identical
destinations retain the high half. Both sources are read before either write,
32-bit results zero-extend, and all flags retain their values. Invalid locked,
legacy operand-size-prefixed, nonzero-VEX.L and truncated encodings refuse.
No CPUID policy, host BMI2 requirement or native-fixture admission is added.
One fixed-width `u128` multiplication and two register writes use O(1) time and
storage without allocation. Memory sources add the existing canonical lookup
and exactly 4/8-byte reads. Authored shift/add-oracle tests cover both widths,
register/address aliases, boundary and readonly reads, unchanged state on faults,
and both canonical backends; a contained launcher fixture exercises the results
and preserved flags through guest branches.

The checked vector path admits VEX.128/256 `VPBROADCASTB xmm/ymm, xmm/m8`
following the [Intel instruction reference](https://cdrdv2-public.intel.com/858448/326018-088-sdm-vol-2c.pdf#page=448).
It repeats the original low source byte into all 16/32 destination bytes,
clears the upper YMM half for VEX.128, and preserves flags and other registers.
Memory sources read exactly one byte through canonical ownership checks; faults
leave the entire register state and RIP unchanged. Reserved W/vvvv bits, LOCK,
legacy operand-size prefixes, truncation and EVEX forms remain refused.
There is no host AVX2 requirement, CPUID change or native-fixture admission.
Execution uses a fixed 32-byte temporary and at most 32 byte writes, without
allocation, plus the existing lookup for a memory source. Authored tests cover
all register pairs and byte values, aliased sources, exact-end and readonly
memory reads, faults, malformed encodings and contained launcher execution.

VEX `VMOVSD` uses the four forms in the
[Intel instruction reference](https://cdrdv2-public.intel.com/858447/253667-088-sdm-vol-2b.pdf#page=117).
Both register opcodes merge bits 63:0 from source two and bits 127:64 from
source one, reading the old state even when registers alias. Register results
clear YMM bits 255:128; memory loads clear every destination bit above 63.
Memory loads/stores transfer exactly eight bytes and preserve all other state.
The W/L bits are ignored as specified by WIG/LIG. Reserved memory-form vvvv,
LOCK/66 prefixes, truncation, legacy SSE and EVEX forms stay refused.
These are bit copies, including NaNs and signed zeros: no floating-point
arithmetic, host SIMD requirement, CPUID change or native-fixture admission.
The shared vector path uses fixed 32-byte staging, constant-size copies and
existing canonical lookup for memory. All source reads and destination checks
precede architectural commitment; fault tests verify unchanged state and bytes.

VEX.256 `VBROADCASTSD` repeats the original low 64 bits of an XMM or memory
source into all four YMM lanes, following the
[Intel instruction reference](https://cdrdv2-public.intel.com/858448/326018-088-sdm-vol-2c.pdf#page=18).
It reuses the quadword broadcast operation, copying exact bits without floating-point
arithmetic or flag changes. Memory reads cover exactly eight bytes through canonical
ownership checks; failed reads preserve all architectural state. L=0, W=1,
reserved vvvv, LOCK/66 prefixes, truncation and EVEX forms remain refused.
Fixed 32-byte staging and four lane copies take O(1) time and space, plus existing
memory lookup costs. No allocation, host AVX requirement, CPUID change or
native-fixture admission is added. Authored tests cover all register pairs,
aliases, bit patterns, memory boundaries, readonly reads, faults and launcher use.

VEX.256 `VBROADCASTF128` reads exactly 16 bytes from memory and copies them into
both YMM halves, as specified by the same Intel VBROADCAST reference. No arithmetic
or flag changes occur. A single canonical read completes before the destination
is committed; failed reads leave registers and memory unchanged. Register sources,
L=0, W=1, reserved vvvv, LOCK/66 prefixes, truncation and EVEX remain refused.
Fixed 32-byte staging and one 16-byte copy use O(1) time and space, plus existing
memory lookup costs. Authored tests cover every destination, extended addressing,
unaligned and exact-end reads, aliases, readonly sources, faults and launcher use.
No allocation, host AVX requirement, CPUID change or native-fixture admission is added.

`CMPXCHG16B` uses a full 16-byte compare/exchange under the coordinator mutex,
including accesses through canonical aliases. Both locked and unlocked forms
receive conservative indivisibility. The address must be 16-byte aligned and
writable even on comparison failure; the failed case writes the old bytes back.
Only ZF changes, and failure loads the old value into RDX:RAX. The reference is
the Intel SDM CMPXCHG8B/CMPXCHG16B entry. Ports without this capability refuse
by default. It uses fixed-size O(1) computation/storage plus existing canonical
lookup costs, with no escaping pointer or host atomic instruction.
