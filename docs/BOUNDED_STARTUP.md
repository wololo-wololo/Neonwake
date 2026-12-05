# Bounded diagnostic startup run (#145)

Implemented contract, 4 December 2026. The research and reconciliation that
preceded it are in [BOUNDED_STARTUP_PLAN.md](BOUNDED_STARTUP_PLAN.md).
Executing target instructions this way is a diagnostic. It is not startup,
it does not supply any missing provider, and a new stop is progress, not a
launch. Target-specific identities, coordinates and counts stay in ignored
private evidence; public wording is "the target title".

## Command

```text
neonwake startup-run --deferred-stops [--providers <manifest>]
    [--main-init entry|loader] [--companion-preinit reject|delegate]
    [--budget <1..=1000000000>] [--evidence <new-file>]
    <main> [companions...]
```

`--deferred-stops` must come first. Without it the command is a usage error
(exit 2) and reads nothing. Flags precede inputs; each flag appears at most
once; one main and at most 15 companions. Defaults: no provider manifest (an
empty catalog), main DT_INIT/DT_FINI owned by the entry, nonempty companion
preinit arrays owned by their module's `DT_INIT` (#195,
[PREINIT_OWNERSHIP.md](PREINIT_OWNERSHIP.md); `reject` restores the strict
refusal), a budget of 50,000,000 steps, no evidence file.

`startup-check`, its `NWSTART4` record and its exit status are unchanged. The
run uses its own record version, so it does not widen the open `NWSTART4`
conflict between #190, #192 and #194.

Every completed protocol exits 3 with one redacted JSON line whose
`"startup"` is always `"untested"`, including an entry that returns. Exit 2 is
a usage error on every host. The JSON never contains a path, name, symbol,
address or byte. An existing evidence file (`evidence-exists`), a missing evidence directory
(`evidence-directory-unavailable`), or any other refusal of the path
(`evidence-unavailable`) refuses with `"execution":"not-attempted"` before
anything runs; the parent creates the file new before launching the worker and
removes it again unless a record is written to it.

## Deferred-stop binding policy (loader)

Selected only by `services::Layout::with_deferred_stops(base, reserved, stops)`.
Strict linking is unchanged when no stop base is given.

- A dependency whose outcome is `MissingProvider` is counted as deferred
  (`Usage::deferred_dependencies`) instead of refusing the link. Every other
  dependency outcome still refuses.
- After strict and catalog binding, a requirement still blocked whose
  preflight outcome is `MissingProvider` (or an unresolved weak reference
  blocked by the weak policy), and whose symbol type is `NOTYPE`, `OBJECT` or
  `FUNC`, binds `Resolution::Deferred { entry }`. `binding::deferrable` is the
  single predicate. TLS symbols and every other outcome still refuse.
- Each deferred row gets its own `DEFERRED_STRIDE` (4 KiB) entry, in row order,
  in one never-mapped range at the stop base. At most `MAX_DEFERRED` (16,384)
  entries. The range must be page-aligned and must not overlap any module
  page, the service entries or a declared reservation; it must stay below
  2^47. Its row table is charged to the link workspace.
- Relocations against a deferred entry are admitted only for kinds 1
  (64-bit absolute), 6 (GLOB_DAT) and 7 (JUMP_SLOT) with addend 0; anything else
  is `patches::Error::DeferredUse`. Weak references bound this way are non-null.
- A resolver service always takes precedence over a deferred entry.
- `DiagnosticLinkedImage::deferred_row(address)` maps only an exact entry back
  to its row; `row_symbol(row)` gives the module and symbol-table index.

Deferred entries are not providers, not dependency coverage and not catalog
services. Their counts are reported separately.

## Execution (exec)

`StartupOwner::admit` appends one import per deferred `NOTYPE`/`FUNC` entry
after the catalog services and builds its Machine with
`Machine::with_traps_from(first_deferred_import)`. A call or jump to such an
entry stops in phase `import` with `missing-import` at that entry, carrying the
failed call's steps and budget; the dispatcher's matching slots are traps
(`Dispatcher::linked(.., traps, ..)`). Nothing is answered or skipped. Bound
services plus callable deferred entries above the Machine's import cap
(`MAX_CODE_RANGES`, 4,096) refuse admission as `admission-imports`, before the
owner allocates its import tables.

A deferred `OBJECT` entry is not an import. A load or store through it
touches unmapped memory and stops with a guest memory error at the accessing
instruction; a transfer to it is refused at the transferring instruction.

### Conservative choices

The policy may stop where a console would continue; it never continues where
a console would stop:

- A weak `NOTYPE` or `OBJECT` reference whose absence a supplied module proves
  is deferred as a non-null entry, although the gABI value is zero. A guarded
  use stops instead of being skipped. (Proven-absent weak `FUNC` references
  keep the existing zero binding.)
- A missing symbol whose dependency module is supplied but lacks the export
  has preflight outcome `MissingProvider` and is deferred like an unsupplied
  module's symbol. It is counted among deferred entries, not dependencies.
- An `R_X86_64_NONE` relocation naming a deferred row refuses with
  `DeferredUse`.

## Run composition (CLI worker)

1. Catalog from the manifest, or an empty catalog. Runtime data objects use
   host-generated stack-guard entropy and the same neutral `argv[0] = "main"`
   supplied to the guest entry for the process-name object.
2. Inputs read with the existing bounds; diagnostic 4 GiB placements; 6,336 MiB
   explicit runtime headroom: the 6,144 MiB direct budget, the 64 MiB flexible
   budget at its held factor of 2, and 64 MiB for the pool's stacks and TLS
   blocks ([startup ownership](STARTUP_OWNERSHIP.md)).
3. Dependency edges for the initializer graph: only `DT_NEEDED` and newer
   module-import declarations with exactly one supplied candidate module other
   than the declaring one. Deferred dependencies have no module and no edge.
4. Link with the static TLS adapter (FreeBSD amd64 layout, common subset), the
   catalog and a layout with service base `0x1000_0000`, one 256 MiB pool
   reservation at `0x4000_0000`, the stop base `0x2000_0000` and catalog object
   storage at `0x3000_0000`, outside the full 64 MiB deferred-stop range.
   Object initialization, relocation, bounds and overlap checks use the existing
   runtime-data loader; unknown objects remain deferred and unmapped.
5. Admission through `StartupOwner` with 4 pool slots, 1 MiB stacks and one
   16 KiB guard each.
6. Lifecycle from the retained plan. `--main-init` selects the main owner.
   By default (`--companion-preinit delegate`) `init::crt_owned_shared_preinit`
   passes every shared module with a nonempty preinit array to
   `Ownership::shared_preinit` ([PREINIT_OWNERSHIP.md](PREINIT_OWNERSHIP.md));
   the lifecycle still refuses a missing DT_INIT and the run fails an owner
   that does not read every slot (`init:preinit-unconsumed`).
   `--companion-preinit reject` keeps the strict refusal.
7. A dispatcher with an empty kernel namespace (no host files), a 1 GHz guest
   clock and default wait limits. The explicit `host-wall-monotonic-entropy`
   runtime profile anchors wall time to host Unix time once, then advances it
   with the kernel's monotonic clock. Later host wall-clock adjustments are not
   mirrored. A pre-epoch or overflowing anchor is refused as `clock-unavailable`.
   `RandomBytes` uses the existing host entropy provider through the checked
   dispatcher and its 64-byte request cap; an entropy failure never supplies
   fabricated bytes. The public JSON records the selected `runtime_profile`,
   which does not imply that either service was reached by this run.
8. One `run_initialized` call: all-zero constructor registers, the FreeBSD
   amd64 process entry with `argv = ["main"]`, no environment or auxiliary
   vector and a zero exit procedure. The step budget applies per thread; the
   run timeout is 30 s and quiescence 5 s.
9. The owner is always closed; pool and storage cleanup failures are flagged.

These are explicit diagnostic choices, not a proven console profile (#140).

## Containment

The worker runs under `nw_host::worker::run_worker_with_memory`: a Job with
one active process, kill-on-close, a 60 s deadline, 4 KiB bounded capture and
an 8 GiB per-process committed-memory limit (`JOB_OBJECT_LIMIT_PROCESS_MEMORY`).
A zero memory limit is an input error. The parent reports only a complete
protocol: exit 0, closed pipes, nothing discarded, empty stderr and a record
whose module count, provider flag, main owner, preinit option and budget match
the request. Anything else is `worker-deadline`, `worker-exit-failed` or
`worker-protocol-incomplete`, without forwarding worker output. Those lines,
and a failed evidence write (`evidence-write-failed`), say
`"execution":"unreported"`: the worker launched and may have executed guest
instructions, so neither execution nor its absence is claimed. Only a refusal
before the worker launches says `"not-attempted"`.

## Record

`NWRUN005`, 512 bytes: stage (input, providers, plan, link, admission,
lifecycle, dispatcher, run), class (refused-before-execution, entry-returned,
deferred-import, unsupported-instruction, guest-memory-fault,
budget-exhausted, run-limit, initializer-refused, execution-stop), flags
(provider manifest, entry-owned main, first instruction reached, first
instruction retired, initialization complete, entry started, pool and storage
cleanup failures), options and delegated module count, a lowercase code, a
phase, sixteen counts, private identity fields, an optional failed-import call, fourteen GPU profile/result words and one selected logical CPU count (see [GPU launch](GPU_LAUNCH.md)). The parent rejects unknown values,
nonzero reserved bytes and inconsistent combinations: execution flags,
steps or a phase before the run stage; an entry without initialization; a
deferred-import class without a trap import, a row and the import phase;
delegation without the option or before the lifecycle; more completed than
planned initializer calls; deferred entries above the loader cap; steps above
budget used; a budget out of range; an import-call payload outside an import-phase
failure; an invalid presence marker, overflowing import index or nonzero absent
payload.

Initializer stops carry `init:` before the execution code. An owning
`DT_INIT` refused as `init:preinit-unconsumed` (#195) has class
`initializer-refused` and phase `entry-return`: it returned, so its steps and
budget are those of the returned call. A successful entry has class
`entry-returned` with the same phase. Progress flags come
from measured evidence only: an instruction was reached when the stopping call
has guest evidence or a loader-owned initializer call returned, and retired
when the stopping call retired a step or such a call returned. Completed
initializer *calls* are counted, because a module without calls completes
without running anything. `entry_started` needs completed initialization, an
entry execution failure and guest evidence for it; a host failure after
initialization carries none. A failed import keeps the exact calling worker's
measured import-phase evidence and the original service error, including its
initializer identity when applicable. Other workers' cancellation records do not
supply that evidence. Admission and scheduling failures still carry no invented
PC. A stop inside an initializer has `initialization_complete: false`.

The public JSON prints the stage, class, code, phase, flags, options and these
counts: modules, input bytes, deferred dependency records, deferred entries,
deferred trap imports, catalog services, initializer calls planned and
completed, the stopping call's steps and budget, admitted code ranges
and bytes, pool stack and TLS bytes, and the step budget.

Private fields (module ordinal and module-relative offset of the first
initializer target and of the stop PC, the stopping deferred row's module and
symbol index, and its `nid:library:module` identity) are written only to the
`--evidence` file. The parent creates that file new and refuses an existing
one before running anything (`evidence-exists`). The private `import_call` object
contains the failed call's import index, guest stack pointer and six integer
arguments captured before dispatch (including deferred traps). It is `null` for
other failures and successful returns, even after earlier successful imports.
It contains no pointed-to memory, stack contents or full register dump. Capture
uses constant time and fixed space per import, with one bounded allocation only
when constructing an import failure; successful imports allocate nothing for it.
The worker and parent must use the same record version.

## Evidence

- Loader fixtures (`sparse/linked/deferred.rs`): strict refusal unchanged; one
  never-mapped entry per row in row order; object, function and weak rows;
  TLS, addend and kind refusals; other dependency and symbol outcomes;
  resolver precedence; region alignment and overlap.
- Execution fixtures (`nw-exec/tests/bounded_startup.rs`): a call through a
  deferred function slot stops at its entry after four retired instructions;
  a read through a deferred object stops at the reading instruction; a jump to
  an object entry is refused at the jump.
- Admission: callable deferred entries one above the Machine import cap refuse
  as `Imports` with clean cleanup.
- Containment (`nw-host` worker tests): a 128 MiB Job limit refuses a 256 MiB
  commit that succeeds without the limit; zero is an input error.
- Command (`neonwake/tests/startup_run.rs` and unit tests): usage refusals,
  a deferred-import stop with private evidence and overwrite refusal, a budget
  stop, a refused link that never executes, record round trips and
  inconsistency refusals. Authored containers carry no initializer records;
  initializer ordering and failure are covered by the existing lifecycle and
  `run_initialized` suites.

## Real input result (summary)

With the private provider manifest, the supplied target-title inputs link
under deferred stops, admit, plan their initializers and execute target
instructions inside the first planned initializer before the first recorded
stop, a deferred import. No initializer completes and the entry does not
start. Since #195 this needs no option: the default delegates the supplied
companion's preinit array to its own `DT_INIT`. The run-time consumption check
is not yet exercised on real input. With `--companion-preinit reject` the run
refuses at the lifecycle gate. Repeated cold runs give the same stop. The
stop's identity, its mapping to existing issues, the counts and the
coordinates are private evidence.

After the launcher connects catalog object storage, the private manifest can
bind the existing C++ exit services and stack-guard object together. The target
then passes the former stack-guard memory fault and stops at another deferred
kernel import in the first initializer. No initializer completes and the main
entry still does not start. Import identities and detailed progress remain in
ignored evidence; this is a measured diagnostic step, not a target boot.

## Not claimed

No startup, title screen, gameplay or performance claim. Deferred stops
supply nothing; modules that are not supplied never run their initializers.
The layout, caller registers, argument block and main owner are explicit
diagnostic choices; companion preinit delegation is the researched default of
[PREINIT_OWNERSHIP_PLAN.md](PREINIT_OWNERSHIP_PLAN.md). The Job memory limit is
Windows-only; other hosts report `unsupported-host`. After a deferred-import
stop the worker rebuilds the linkage report once, while the owner is still
open, to name the stopping row privately; that peak stays under the Job limit
for the measured input but is an extra O(report) cost.

### Host services and failed-import evidence

Authored CLI fixtures call `RandomBytes` and `PosixClockGettime` through actual
import slots, check the exact output range and wall-time bounds, and require
clean pool/storage teardown. A rejected oversized entropy request must preserve
entry progress. Session fixtures exercise failed imports from the root, an
initializer and a child while the root is waiting, on both memory backends;
standalone host timeouts must still carry no cleanup PC. The wall-anchor unit
fixture checks monotonic independence and unrepresentable timestamps.

Clock setup and entropy requests are O(1) time and space under the existing
64-byte cap. Failed-import attribution stores one bounded identity/error pair,
checks each existing worker exit once during cleanup (at most
`MAX_PARTICIPANTS`), and retains at most one fixed-size execution report. It adds
O(1) work per import and per worker exit, with O(1) extra retained space.

The optional [GPU capture profile](GPU_LAUNCH.md) composes the existing provider
inside the contained worker; it is disabled by default and claims no visible presentation.

The launcher reports `direct_memory_bytes` and `worker_memory_bytes` with each
completed run. The explicit 6 GiB direct budget allows initialization allocations
that exceed the previous 1.5 GiB diagnostic profile; it is not a retail hardware
capacity claim. Canonical-memory admission still charges every backing, and the
8 GiB worker job remains the independent hard bound. Allocation failure is never
converted into success.

The launcher's sparse VM arena spans `[64 GiB, 128 TiB)`, ending at the
low canonical user-address ceiling. The previous `[64 GiB, 128 GiB)` window
refused otherwise supported fixed reservations at higher addresses.
Link-time reservations exclude images, and the lower bound keeps loader,
runtime and thread-pool storage outside the VM owner's reach. Requests below
the arena, crossing its end or wrapping still stop with `unsupported-profile`.
This changes address capacity only: reservations create no backing, and the
direct/flexible budgets, area-count limits and worker memory cap still apply.
Reservation cost depends on recorded areas and mappings, not address span;
there is no scan or allocation per page in a reserved hole. Synthetic launcher
tests reserve 16 KiB, 1 GiB and 1 TiB, map and access one page, then unmap the
whole range. They also cover the last canonical page and boundary refusals.

## Logical CPU selection

`startup-run --deferred-stops --guest-cpus <1..64>` explicitly selects the
canonical instruction scheduler's available logical CPUs. Zero is not accepted
as an option; omitting the option leaves topology unconfigured and affinity
queries refuse. The immutable count is installed before dispatcher creation,
recorded as `guest_cpu_count` (zero when unconfigured), and checked by the parent
against its requested count. Each instruction holds one available CPU permit;
imports and parked threads hold none. This is diagnostic virtual capacity, not
host pinning or a console timing claim. See [the affinity contract](PTHREAD_ADAPTER.md#explicit-logical-cpu-affinity-224).
