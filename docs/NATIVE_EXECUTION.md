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

## Canonical scalar executor

`machine::Machine` fetches/decodes on demand from pinned executable ranges,
including ranges from a `LoadedProgram`; it needs no complete function list.
`Registers` holds logical guest RIP/RSP, all integer registers, flags and FS/GS
bases. Calls push logical guest next-PCs. Variable frames, red-zone operands,
stack pivots and pointers into stacks use canonical memory. Host helper frames
and callback continuations never reside on guest stacks.

Admitted forms: scalar MOV, MOVZX/MOVSX/MOVSXD, LEA; integer add/subtract with
carry, logic, comparisons, INC/DEC/NEG/NOT, shifts, two/three-operand IMUL;
PUSH/POP/LEAVE, near direct/indirect CALL/JMP, Jcc, RET/RET imm16, SETcc/CMOVcc;
XCHG/XADD/CMPXCHG and LOCK ADD. Addressing includes GPR/SIB, RIP-relative and
FS/GS with decoded address-size behavior. Width-correct register effects include
false dword CMOV, zero-count dword shifts and failed register CMPXCHG.

Each instruction stages registers until its memory operation succeeds. Imports
use actual canonical return/argument slots; service stack writes survive resume.
Callbacks use bounded host continuation records and lower guest frames while
preserving the suspended red zone. Exit/destructor callbacks use existing replies.
Every instruction and service/callback transition polls and consumes explicit
budget. Guest recursion uses canonical bytes and an iterative host loop.

The admitted user-address profile is lower canonical 48-bit x86-64. Accesses must
fit one mapping; ordinary cross-page accesses within it work. Mixed-mapping
operations, REP/string partial progress, far/system/segment-control forms,
non-temporal stores, SIMD/floating point and unlisted instructions stop explicitly.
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
