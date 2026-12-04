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
A process-parameter getter would return `range().start()`; qualifying that
getter belongs to the CRT provider work, not to this contract.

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
