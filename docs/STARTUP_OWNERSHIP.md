# Retained startup ownership (#143)

`nw_exec::startup::StartupOwner` keeps one linked process together from
diagnostic linking into a session. Research and the original design are in
[STARTUP_OWNERSHIP_PLAN.md](STARTUP_OWNERSHIP_PLAN.md). This is a bounded
admission contract over authored inputs. It runs no target instruction and is
not evidence of title startup or playability.

## Admission

`StartupOwner::admit(image, profile)` consumes a
`DiagnosticLinkedImage<StaticTls, Catalog>` (alias `startup::LinkedImage`). The
image, and with it the canonical `Memory`, the final LOAD/RELRO views, the TLS
adapter with its minted module identities, the catalog and its registry, stays
inside the owner until `close`. Admission runs these steps in order. Each refusal
is a typed `startup::Error`, checked before the work it guards.

1. **TLS plan.** The exact `StaticTlsPlan` the linker prepared is moved out of
   the adapter (`StaticTls::take_plan`). The adapter is retired, so it can never
   be prepared again under a second generation. No plan: `Tls`.
2. **Code.** Final views are walked in lockstep with the retained plan's LOADs
   (`Layout` if they disagree). A view is code only if its LOAD declares PF_X;
   its range is the view intersected with the LOAD's initialized bytes, so a
   zero-filled tail is never code. Each code view's live protection must be
   `Read` (`Permission`), read from the mapping table (`Memory::protection`),
   not from the declaration. Planning already refuses PF_W|PF_X. The linker
   splits every LOAD a RELRO interval touches; an executable LOAD split into
   several views is refused (`SplitCode`), because the Machine decodes within
   one range and an instruction crossing the split would fail. Counts and
   bytes are checked against `Profile::code` (`CodeLimits`, `Code(Limit)`):
   the defaults are `MAX_CODE_RANGES` and 512 MiB, the sparse plan's default
   logical storage limit, and a caller can only lower them. The Machine is
   built with that explicit limit (`Machine::with_limit`) and takes one read
   lease per range, which also pins those views read-only for the owner's
   life. `Machine::new` and `from_ranges` keep their 64 MiB authored cap.
3. **Services.** Every bound service entry of the image's own layout is read in
   slot order. Its catalog token is resolved by the retained catalog
   (`Services` if not issued by it). The Machine's import table and the
   dispatcher's service table come from that one list (dense `ImportId`s in
   slot order), so no registry or binding is reconstructed.
4. **Entry.** The main module's planned entry must be admitted code (`Entry`).
5. **Parameters.** See below.
6. **Pool.** `tls::footprint` computes the pool window, stack and TLS block
   bytes with the same geometry as `ThreadPool::new`, before any allocation.
   The window must lie inside one link-time reserved region of the service
   layout and outside every module's owned pages (`Placement`). Stack plus TLS
   bytes must fit the live remainder of the image's capacity (LOAD bytes plus
   the explicit later-allocation headroom, minus what is already allocated),
   so storage another owner took is not counted twice (`Capacity`).
   Templates are ordered by the adapter's own minted identities. After
   creation, allocated canonical bytes must have grown by exactly the
   accounted pool bytes (`Accounting`).

Owner metadata (code ranges, import and service tables, parameter records and
fields, the pool's block image and template list) is charged to
`Profile::workspace` before it is reserved (`Workspace`). The Machine's and the
pool's own internal host tables are bounded by their constructors, not charged
here. `Accounting` reports code ranges and bytes, stack bytes, TLS bytes,
workspace bytes and the live remaining capacity separately. Bytes are logical
canonical storage, not RSS or residency.

`Layout`, `NoCode`, `Entry`, `Services` and `Accounting` are defensive:
planning and linking already guarantee them for every input that reaches
admission, so authored fixtures cannot reach them. The parameter view's
same-module check is reachable (a main process descriptor whose address lies
in a companion's initialized view) and is covered by a regression test.

A refused admission releases what it built in reverse order and closes the
image. `AdmissionError` carries the primary `cause` and, separately, any
`CleanupError` (pool and storage failures stay distinct). A pool built before a
later refusal is closed like on `close`; a failed pool construction retries
its own cleanup at least once and reports a remaining failure as the pool
cleanup.

## Typed parameter ranges

For each process (`0x61000001`) or module (`0x61000002`) descriptor, admission
builds a `ParameterRange` after relocation and RELRO sealing:

- The size is the first word read from canonical memory. It must be at least
  24, at most 64 KiB and at most the descriptor's memory size (`Extent`); an
  unreadable word or prefix is `Unreadable`.
- The whole envelope lies in one final view of the same module and inside its
  LOAD's initialized bytes (`Extent`). The view's mapping, backing identity and
  backing offset, and its live protection at admission, are retained.
- Relocations of that module whose 64-bit word overlaps the envelope are
  recorded as `RelocatedField { offset, kind }`. One overlapping the 24-byte
  prefix (`RelocatedPrefix`) or crossing the end (`Straddle`) refuses, so the
  size, magic, revision and SDK words are static.
- A process envelope outside the main module is `CompanionProcess`; two of one
  kind in one module are `Duplicate`.

Only the raw prefix (`raw_magic`, `raw_revision`, `raw_sdk_version`) and the
relocated-field list are typed. Every other byte stays opaque.
`StartupOwner::read_parameter` reads live canonical bytes, bounds-checked to
the envelope, and refuses a range issued by another owner (`StaleCapability`).
The `ProcessParameters` service returns `range().start()` from that same
admitted main envelope. Each call checks canonical-memory identity, mapping
generation and readability in the sealed service epoch. An absent envelope
refuses with `UnsupportedProfile`; it does not fabricate a block. This is a
constant-space view of loader-owned storage, with no copied parameter bytes.
The no-argument pointer result follows the public
[process getter implementation](https://github.com/shadps4-emu/shadPS4/blob/main/src/core/libraries/kernel/process.cpp).
The authored launcher regression loads the SDK word through the returned guest
pointer and separately verifies that an absent envelope refuses.

## Session

The owner has no CPU epoch until `StartupOwner::dispatcher` builds the
session's dispatcher (`Dispatcher::linked`, from the owner's service list).
That first call starts a checked-translated `Coordinator` over the retained
storage, which freezes the mapping table for the session. Until then the
caller can plan the lifecycle with `StartupOwner::lifecycle`, which admits only
call targets in admitted code. Afterwards plain storage copies are `Busy`, and
`StartupOwner::read` goes through one checked participant.

`run` and `run_initialized` borrow the owned Machine, coordinator, pool and
dispatcher and run once. A second run is `OutOfOrder`, a request for any target
other than the admitted entry is `UnsupportedProfile`, and a dispatcher that this
owner did not build (so its import table may not be this owner's service list),
or that is bound to another coordinator, is `StaleCapability`. A refused run
consumes nothing. The owner outlives every
guest worker, callback and the dispatcher's shutdown.

`close` drops the Machine's leases and the coordinator, closes the pool if it
is no longer shared, then closes private storage. A still-shared pool is
reported as `Busy`, and an outstanding storage clone as an indeterminate
storage cleanup failure.

## Startup-check preview

The real inputs cannot link yet, so `startup-check` reports the same code and
parameter rules projected onto the plan and the raw (pre-relocation)
envelopes (`startup::preview`): executable LOADs and initialized bytes, the
main process envelope's size and relocated fields, and a gate. It applies the
linker's merged RELRO intervals to report a split executable LOAD
(`split-code`). The preview cannot see final views, live permissions, relocated values,
catalog tokens, pool placement or capacity. See
[STARTUP_ATTEMPT.md](STARTUP_ATTEMPT.md) for the record.

## Costs

For V final views, M modules, R relocation records, S service slots, I bound
imports, P parameter envelopes and K code ranges: views and protection lookups
cost O(V log M), each envelope's view lookup O(V) and duplicate check O(P)
(O(P·V + P²) in all, with P at most two per module), relocation scans O(P·R)
over the modules that declare envelopes, the service table O(S), Machine
construction O(K log K + I log I),
and the pool its existing O(T + block image) for T slots. Retained memory is
O(K + I + P·fields) plus the pool's block image. No step reads, copies or
indexes code bytes, so admission does not grow with code size.

## Not covered

- No target instruction runs here. Actual bounded target startup is #145.
- The real three-input run stops at `missing-dependency`, so final-view
  admission is evidenced only by authored fixtures; the real run reports the
  preview only.
- Execute-only LOADs are materialized read-only. The interpreter does not
  separate instruction fetch from data reads, so guest data reads of such code
  are not refused. This is a recorded fidelity limit.
- Mapping edits through `memory()` after admission are the caller's
  responsibility, except code views, which the Machine's leases keep pinned.
- Parameter semantics (magic, revision, SDK compatibility, pointed-to data) are
  not validated. Data-object import storage (#130) and caller TCB/ABI evidence
  (#140) are separate owners.


## Application heap registration

`ApplicationHeapSet(table)` retains the guest address of the live ten-pointer
allocator table, replacing the prior registration; null clears it. The entire
80-byte table must be readable before registration changes. No host pointer is
created, no table copy is made, and registration itself invokes no callback.
The signature is void, following the public
[registration implementation](https://github.com/shadps4-emu/shadPS4/blob/v.0.10.0/src/core/libraries/kernel/memory.cpp)
and [table declaration](https://github.com/shadps4-emu/shadPS4/blob/v.0.10.0/src/core/linker.h).
The retained address is exposed for inspection. Current fixed-pool startup and
static TLS need no application-heap allocation; dynamic TLS and module loading
remain unsupported. A future consumer must read the live slots through checked
access and invoke them through guest callback execution, never call a host
function pointer or silently substitute another allocator. Registration costs
O(log M) validation for M mappings and O(1) retained storage.


## Disabled sanitizer profile

`SanitizerNewReplacements` and `SanitizerMallocReplacements` take no arguments
and return a null guest pointer. This startup profile has no sanitizer runtime
or replacement allocator installed; the guest retains its own allocator.
No success status or replacement object is fabricated. These are separate
single-service families, enabled only by exact private manifest bindings.
The current [AnyPS5 implementation](https://github.com/boykopovar/AnyPS5/blob/main/core/libs/prx/libkernel/System/src/Sanitizer.cpp)
and its [measurement notes](https://github.com/boykopovar/AnyPS5/blob/main/docs/dev/debt/libkernel.md)
report null for a sanitizer-disabled payload process. That is a diagnostic
profile reference, not proof for every title process or active sanitizer.
The launcher regression branches on the actual returned guest pointer and
traps on a non-null result. Each query is O(1), with no allocation or guest copy.


## Heap-trace state

`HeapTraceInfo(record)` writes the 32-byte record's `getSegmentInfo` word at
byte 12 as zero and returns mask/table pointers at bytes 16 and 24, preserving
its size and flags. The [public record and provider](https://github.com/shadps4-emu/shadPS4/blob/main/src/core/libraries/libc_internal/libc_internal_memory.cpp)
define a writable zero-initialized 64-bit mask and 64 64-bit state slots.
This is shared process state, not per-call scratch storage; guest writes persist.
No host tracing callback is advertised.

Before coordinator creation, the launcher prepares one 16 KiB page in an exact
link-time reservation outside the pool and module slots. StartupOwner charges
this against remaining headroom; the private image closes its backing and
mapping along with all other process storage. A failed map releases its newly
allocated backing. Repeated preparation and preparation after coordinator
creation refuse. The handler checks canonical identity, mapping generation and
all 520 bytes' writability, then checks the complete output before copying it.
Without prepared storage the service refuses. Preparation is bounded by mapping
validation; each call costs O(log M) validation and a fixed 20-byte output copy.
The authored CLI test writes through both returned pointers, verifies the last
state-table entry across a second call, and requires clean process cleanup.


`HardwareEnhancedAvailable() -> int` reports zero for this base diagnostic
hardware profile: enhanced hardware is not offered. This follows the no-argument
query in the public [process implementation](https://github.com/boykopovar/AnyPS5/blob/main/core/libs/prx/libkernel/System/src/Process.cpp).
It describes guest capability, not the host GPU model. The same guest-branch
regression checks its zero result. No enhanced-mode activation service is bound.

## Launcher memory services

The diagnostic launcher installs the existing canonical `Vm` before running
initializers. Its explicit arena is the 64�128 GiB guest window; link-time
reservation and `Vm::new` both reject overlapping images. A module whose
4 GiB placement slot overlaps this window is refused, never moved silently.
The diagnostic direct budget is 6,144 MiB and flexible budget is 64 MiB. Plan
headroom includes both the direct budget and the flexible backing-retention
factor, plus 64 MiB for stacks, TLS and runtime data. Virtual reservation itself
commits no backing. These are bounded launcher choices, not retail capacity
claims. The image owner closes all canonical storage after dispatcher shutdown.
An authored CLI fixture reserves a page, replaces it with flexible storage,
reads/writes it through guest instructions and unmaps it before returning.

Runtime headroom uses the explicit `with_runtime_headroom` profile (maximum
7 GiB), while the original 512 MiB input-image logical limit and any lowered
caller limit still apply to LOADs and resolver objects. The old
`with_memory_headroom` API retains its combined image/headroom ceiling.
The launcher requests 6,336 MiB runtime capacity and keeps its 8 GiB worker
commit limit. Capacity selection creates no backing; allocation remains checked
by canonical Memory and VM's separate direct/flexible budgets.
