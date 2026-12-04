# Initializer and finalizer lifecycle (#66, slice 4)

Implementation contract, 2 December 2026. This is slice 4 of
[#66](https://github.com/wololo-wololo/Neonwake/issues/66): a pure planner for
DT_PREINIT_ARRAY/DT_INIT/DT_INIT_ARRAY/DT_FINI_ARRAY/DT_FINI order and a state
machine that drives a caller one call at a time. It runs no guest code itself.
A canonical scalar caller is now provided by `GuestThread::run_initialized` as
described below. Linked-image and target-profile readiness remain separate; see
[the TLS plan](TLS_LIFECYCLE.md) for slices 1 and 2.

## Input: `nw_exec::init::Lifecycle::new`

`Lifecycle::new(&[InitModule], &Memory, InitCaps, admit)` reuses the loader's
types rather than defining new ones:

- `InitModule::placement` is the sparse plan's `ModulePlacement`. The planner uses
  its role and bias. Exactly one module has `Role::Main`. A module's identity is
  its position in the input slice, the same as a `LinkageReport` module index, so
  ordinals are not checked again here.
- `InitModule::records` is the module's `dynamic::Metadata::initialization()`. The
  loader already checks each array's size (multiple of 8, at most
  `MAX_ARRAY_ENTRIES`) and that DT_INIT/DT_FINI are executable. The planner uses a
  record's address and `values.len()` (the DT_*ARRAYSZ element count). It never
  follows `values`, which were recorded before relocation.
- `InitModule::needed` lists dependency positions in the input slice, in
  declaration order. These must be **module-dependency edges only**: DT_NEEDED
  (and console module-import) declarations resolved to a module. Symbol
  import-provider edges must not be included. The integration slice derives them
  from `LinkageReport::dependencies()` and must block on any outcome other than
  `ExactCandidate`. That adapter is not in this slice.
- `admit: impl Fn(GuestVa) -> bool` decides whether a target is an admitted call
  target (#63). It is separate from `InitCaller`, which only makes calls.

The module set is the whole static set, loaded and relocated. The planner runs
after relocation (#65), so the array words in guest memory are final targets.

## Order

The rules below describe the default loader-owned policy. An explicitly
entry-owned main can instead use `Lifecycle::with_main_owner`; see
[main CRT ownership](MAIN_CRT_OWNERSHIP.md). Delegated work is never counted
as completed by this lifecycle.

The reference is FreeBSD rtld's startup path
([`rtld.c`](https://github.com/freebsd/freebsd-src/blob/6d3244ec2b637828c2832a8fd6b810c069ec59c7/libexec/rtld-elf/rtld.c)).
No code was copied. `_rtld` sets `preload_tail` before `load_needed_objects` and
then calls `initlist_for_loaded_obj(main, preload_tail)`. With no preloaded
objects, `main == preload_tail`, so `initlist_add_objects` does not walk main's
successors in the global list. Every library is reached through
`initlist_add_neededs`. That function processes the rest of the needed list before
the current entry, and it appends an object after its needed objects.

1. The main module's DT_PREINIT_ARRAY, in order (`preinit_main`).
2. Modules in dependency post-order from main: each module's dependencies come
   first, and the **last declared dependency is visited first**. Each module runs
   DT_INIT, then DT_INIT_ARRAY in order (`objlist_call_init`). Main is last.
3. Finalization is the exact reverse of the modules that completed: per module,
   DT_FINI_ARRAY from last to first, then DT_FINI (`objlist_call_fini`).

Examples: if main needs [2, 1] and both need 3, the order is 3, 1, 2, main. With
load order [main, A, B, C], main needing [A, B] and A needing [C], the order is B,
C, A, main. Input position has no effect, and duplicate edges are harmless.

The walk is iterative. rtld marks an object scanned before descending; for an
acyclic graph, the planner's three-colour walk gives the same order.

**Unreachable modules: rejected (decided).** A module that main cannot reach
through dependencies would be a preloaded object in rtld, and this profile has no
preload support. It returns `Error::Unreachable { module }`.

**Cycles: rejected (decision 5).** rtld tolerates a cycle by skipping
scanned objects, which runs some module before a dependency. Here a dependency
already on the walk's stack returns `Error::Cycle(modules)`. The modules are
listed so that each needs the next and the last needs the first. A
self-dependency is a cycle of one. A dependency on main is a cycle through main.

**Entry skipping, from rtld.** Init and fini array entries 0, 1 and -1 are skipped.
Preinit entries 0 and 1 are skipped, but -1 is not, as in `preinit_main`. A preinit
-1 therefore reaches admission and is rejected unless it is an admitted target. A
DT_INIT or DT_FINI of 0 means none, whatever the bias. Skipped entries keep their
original positions, so `InitCall::index` is the array index the guest sees.

## Reading and admission

Each array is read from guest memory once, with one `Memory::read_exact` of
`count * 8` bytes at `bias + address`. That is at most 2M + 1 reads: one init and
one fini array per module, plus main's preinit array. The start must be 8-byte
aligned and the end must not overflow (`Address`). Unmapped, partly mapped or
unreadable ranges return `Memory { module, phase, error }`. DT_INIT/DT_FINI targets
are `bias + address`, checked for overflow. Array entries are absolute relocated
addresses.

`admit` is asked about every loader-owned target, fini included, before the first
call. An unadmitted target returns `Unadmitted(call)`, and nothing has run.

**Snapshot limit.** rtld reads each array entry when it calls it. This planner
reads every loader-owned preinit, init **and fini** array once, after relocation and before any
constructor runs. A constructor write to any init or fini array, in its own module
or another, is therefore not observed.

Other rejections, all before ordering or reading: caps (`Limit`); not exactly one
main (`MainModule`); dependency out of range (`Dependency`); unknown or repeated
record tag, more than five records, or a nonempty preinit array outside main (`Record`). The
gABI allows DT_PREINIT_ARRAY only in executables. rtld ignores it in other objects,
but the default profile rejects a nonempty shared array. An explicit zero-length
record is vacuous metadata and adds no call or read. The explicit `Lifecycle::with_ownership`
policy can delegate selected shared preinit spans to their retained DT_INIT.
It checks and records the exact relocated aligned span and initializer, without
reading slots or pre-admitting their targets. Canonical execution checks actual
CRT reads/calls; the policy itself proves no mapped coverage or execution.
See [COMPANION_STARTUP.md](COMPANION_STARTUP.md). The researched console startup
selection of every nonempty shared array, and the run-time check that its
`DT_INIT` reads every slot, are in [PREINIT_OWNERSHIP.md](PREINIT_OWNERSHIP.md).
Other arrays and main ownership retain their separate rules.

## State machine

`State`: `Initializing -> InitCall(call) -> ... -> Initialized | InitFailed(failure) | InitAborted`,
then `Finalizing -> FiniCall(call) -> ... -> Finalized | FiniFailed(failure)`.

- `begin_init()`/`begin_fini()` return the next call and mark it in flight, or
  `None` when the phase has finished. `finish(result)` records the result.
  `run_init`/`run_fini` drive the same steps over an `InitCaller`. A coordinator
  continuation can use the step API directly, because each guest call is made by
  the owning participant's thread, never from inside a service.
- **Completed modules.** `completed()` is observable at any time. A module counts
  as completed once every one of its calls has returned, so the list grows while
  initialization runs. A module with no calls completes when its predecessors have.
- **Reentry.** Calling `begin_*`, `run_*` or `abort` while a call is in flight
  returns `Reentry`, for example when a constructor re-enters the loader.
- **Abort.** `abort()` between calls, in `Initializing`, moves to `InitAborted`
  (for example when the contained process is cancelled). The remaining
  initializers never run. Completed modules can then be finalized.
- **Duplicates.** Asking for initialization again once it has finished, failed or
  been aborted, or for finalization again once it has finished or failed, returns
  `Duplicate`. Nothing is called twice. `finish` without a call in flight,
  finalization before initialization ends, or `abort` outside `Initializing`
  returns `Order`.
- **Failure.** A failed call moves to `InitFailed` or `FiniFailed` with
  `Failure { call: { module, phase, index, target }, error }` and stops. Nothing is
  rolled back. Preinit belongs to main, which runs last, so a preinit failure
  completes nothing. After an init failure, `begin_fini` finalizes the completed
  prefix in exact reverse. A module that failed part-way is not finalized. rtld has
  no failure concept, because its constructors cannot fail. Here a failure is an
  emulator-side call failure that terminates the contained process.

## Costs and caps

For M modules, E dependency edges and A array entries, `Lifecycle::new` takes
O(M + E + A) time and O(M + A) memory. The walk uses an explicit stack, examines each
edge once and pushes each module once. Cycle naming copies at most M positions.
There are at most 2M + 1 checked reads, totalling 8A bytes. `begin_*` and `finish`
are O(1). `completed()` is O(log M), a binary search over module call ends.

Caps are checked in one O(M) pass before ordering or any memory read. They are the
loader's own constants, so they cannot drift. Caller `InitCaps` may lower them,
never raise them:

| Cap | Bound |
|---|---|
| modules | `MAX_INIT_MODULES` = loader `MAX_MODULES` = 64 |
| edges | `MAX_INIT_EDGES` = `linkage::MAX_DECLARATIONS` = 16,384 |
| entries (all arrays) | `MAX_INIT_ENTRIES` = `dynamic::MAX_PROCESS_ARRAY_ENTRIES` = 262,144 |
| entries per array | `dynamic::MAX_ARRAY_ENTRIES` = 65,536 |
| records per module | 5, one per tag |

`MAX_DECLARATIONS` and `MAX_PROCESS_ARRAY_ENTRIES` are the existing
`linkage::Limits` and `InspectionLimits::arrays` defaults, now named.

## Evidence

`crates/nw-exec/src/init/tests.rs` (16 tests, Model backend memory):

- Hand-checked orders for a chain, both diamond declaration orders, the
  load-order example, a reordered input, main not at position 0, and duplicate
  edges.
- 2,000 random acyclic sets of up to 10 modules. Input positions are shuffled, so
  edges point both ways, and needed lists are shuffled too. Each order must match
  an oracle written directly from `initlist_add_objects` and
  `initlist_add_neededs` (recursive, marks before descending, processes the rest of
  the list first). Each must also pass an order-free check: a permutation with
  every dependency first and main last.
- Unreachable modules, cycles of one and three, a cycle below an acyclic prefix,
  and a dependency on main, each named exactly.
- No main or two mains, a dependency out of range, unknown, repeated or excess
  records, and preinit outside main.
- A two-module process with relocated arrays in memory gives the exact call
  sequence, including 0, 1 and -1 skipping, preinit, reversed fini arrays, DT_FINI
  last and bias-relative DT_INIT/DT_FINI. Its pre-relocation `values` are
  deliberately wrong, which proves they are never followed. DT_INIT/DT_FINI 0
  with a nonzero bias make no call, even when every target is admitted.
- Misaligned, overflowing, oversize (`MAX_ARRAY_ENTRIES + 1`), unmapped and
  partly mapped arrays are rejected. An unskipped preinit -1 and an unadmitted
  DT_FINI are rejected before any call.
- Failures at the first preinit call, at lib's last call, at main's first call and
  inside main's array record the phase. Fini runs only for completed modules, in
  reverse. A fini failure stops and is recorded.
- `completed()` grows call by call during initialization.
- `abort()` is refused while a call is in flight and outside `Initializing`. After
  an abort, the completed prefix is finalized in reverse.
- Reentry while a call is in flight (init and fini), duplicate `run_*`, and
  out-of-order `finish`/`begin_fini` are refused.
- Caps at the limit and one past it: 64 modules in one chain (full walk depth),
  65 modules, each hard cap + 1, and the edge and entry caps.

Mutation check: 23 targeted mutations to `init.rs` each compiled and were each
killed by a failing test. The file was restored byte-exactly (SHA-256 compared).
They covered:

- order: walk root, dependency order, cycle detection, unreachable detection,
  WHITE-arm no-op;
- array reading: preinit -1 rule, the 1-skip, alignment check, fini reversal;
- record checks: preinit outside main, zero DT_INIT/DT_FINI;
- caps: edge, entry and per-array;
- admission;
- state machine: completed-prefix boundary, completed observable during init,
  fini start for completed modules, separate fini cursor, reentry refusal,
  fini-before-init refusal, abort state, finalization after abort.

The order test alone kills the WHITE-arm no-op, the reversed dependency order and
a walk rooted at position 0 instead of main.

## Limits

- No real guest call: `InitCaller` is implemented by a recording model. Wiring it
  to #63's call path, `MAX_CALLBACK_DEPTH`, and the gates (relocation done, TLS
  ready, required providers ready) are the integration slice.
- No `LinkageReport` adapter yet (see Input).
- Arrays are snapshotted before any constructor runs (see Reading and admission).
- Preloaded modules, dynamic load/unload (dlopen-style) initialization and
  at-exit registration are not covered.
- Process entry and argument blocks are slice 3.

## Decisions

- **Decision 5: dependency cycles reject with `Error::Cycle(modules)`.** Because
  rtld breaks a cycle by skipping scanned objects, which runs some module's
  constructors before a dependency's; a typed stop that names the cycle is
  safer than a silent misorder, and no target module set is known to need a
  cycle. Implemented: the GRAY arm of the walk in `init.rs`; test
  `cycles_are_rejected_naming_the_cycle`; the cycle-detection mutation is
  killed (see Evidence).
- **Modules unreachable from main reject with `Error::Unreachable`; preloading is
  not supported.** Because an unreachable module is what rtld calls a preloaded
  object, and this profile has no preload source, so such a module would have
  no defined place in the order. Implemented: the final WHITE scan in
  `init.rs`; test `modules_unreachable_from_main_are_rejected`; the
  unreachable-detection mutation is killed.
- Repeating a finished, failed or aborted phase returns `Err(Duplicate)` without
  calling anything. This supersedes the design note's "duplicates are no-ops
  returning the recorded state". A typed refusal cannot be mistaken for a second
  successful run, and `state()` still reports the recorded outcome. Tested by
  `reentry_duplicate_and_out_of_order_runs_are_refused`.
- Nonempty DT_PREINIT_ARRAY outside main rejects by default, as rtld runs preinit only for
  main (`records_must_be_known_unique_and_preinit_only_in_main`). Explicit
  companion CRT ownership is the separate policy described above.
- A module whose initializers fail part-way is not finalized, because its
  state is unknown and fini code may assume a completed init
  (`failure_records_the_phase_and_fini_runs_only_for_completed_modules`).
- Every loader-owned array is snapshotted before the first call, so a constructor that
  writes an array cannot change what runs
  (`phases_follow_rtld_order_and_arrays_come_from_memory`).
- The step API is the primitive, and admission is a predicate separate from the
  caller.

## Canonical scalar initialization and entry

`GuestThread::run_initialized` consumes one pooled thread and a fresh Lifecycle.
It rejects externally advanced lifecycle progress: this owner must execute every
initializer itself. It checks the Machine/participant Memory identity and all initializer code ranges
before any constructor; a permissive planner admission closure cannot bypass
that runtime range check. Instructions remain checked on demand, so a valid entry
range is not proof of complete instruction coverage. Logical import addresses are
not constructor entries. The original process entry is checked before calls too.

Each constructor runs on the same participant and TP. Its call frame sits below
the original entry's red zone, leaving the original argc/argv/envp/auxv storage
unchanged. Six explicit scalar constructor arguments are supplied by the caller,
per module, as a `CallerProfile`; a module without one refuses the start, and
an optional checked DT_INIT status stops it on a mismatch. Only the #140
companion C-library profile is admitted from evidence
([remaining startup evidence](STARTUP_TCB_ARGUMENT_EVIDENCE.md)); no other
console constructor signature is guessed. In particular FreeBSD rtld's
`call_init_pointer` passes argc/argv/environ, while another profile may differ.
Main CRT ownership must be established separately to prevent double initialization.
The bridge does not replace dependency planning or establish relocation readiness.

The existing begin/finish state machine records actual completed calls. Balanced
root returns use ReturnToOwner behavior, without thread-exit notifications.
Explicit service Exit (even value zero), failed instructions, cancellation or
budget exhaustion fail the in-flight call and prevent process entry. The existing
completed prefix remains observable. Every instruction/transition shares one total
budget across constructors and entry; each constructor setup consumes another unit.
Only the process entry's ordinary completion uses the thread-exit callback protocol.
The whole owner is consumed on every path, so failed callback depth cannot be reused.

Runtime prechecks are O(C(log R + log I)) for C calls, R retained code ranges
and I import entries; execution
adds O(C) bounded frame writes and the budgeted instruction work. Callback storage
is bounded at eight frames. The existing Machine loop allocates that bounded
continuation Vec once per call (O(C) allocations, O(8) peak frame storage); calls
are not allocation-free. No pool lock is held during execution or service waits.
Tests execute authored instructions on checked and exact-native canonical providers,
including shared TLS, persistent argument mutation, constructor imports, deferred
exit notification, explicit early exit and cumulative-budget failure.

Finalizers, main CRT policy, relocated TLS readiness, process parameters and broader
CPU/ABI coverage remain separate. This bridge does not assert target first instruction
or first screen. Primary semantic references and the pre-implementation decisions
are in [STARTUP_INTEGRATION_PLAN.md](STARTUP_INTEGRATION_PLAN.md).

## Acceptance for this integration

Source a1292637: Windows workspace debug/release each pass 924 tests, zero
failures; 57 existing hardware/SDK/benchmark tests are excluded by default.
Formatting, check/build, Clippy, replay/status pass; Linux-target all-target
Clippy passed for the runtime integration. Nine canonical thread/initializer tests
pass 100 fresh release processes (900 passes), with source and executable hashes
unchanged. Three existing CPU/service/GPU ownership regressions pass in debug and
release at 9340248e; the later runtime delta is only the fresh-lifecycle guard.
The GPU uses RTX 5090 / driver 617.42, implicit layers disabled, Khronos validation
retained. A first hardware attempt lacked the SDK layer search path and failed
setup; that log is retained and excluded, not counted as a GPU pass.

Separate independent source/cost review approves the runtime. Four thread-owner/
page-padding mutations and five initializer/exit/budget mutations were caught and
restored in isolated snapshots. Independent authored probes cover malformed returns,
unsupported instructions, constructor failures, early explicit exits and cancellation.
The main-only canonical marker probe is retained in the test suite. Hosted CI must
be checked at the published head; local checks do not imply hosted success.

No private input was used and no target code was executed. Draft dependency #87,
#65 linked-image/template readiness, verified startup ABI/CRT policy, console
provider adapters and general CPU coverage remain outside this acceptance.
