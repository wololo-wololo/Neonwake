# Initializer and finalizer lifecycle (#66, slice 4)

Implementation contract, 2 December 2026. This is slice 4 of
[#66](https://github.com/wololo-wololo/Neonwake/issues/66): a pure planner for
DT_PREINIT_ARRAY/DT_INIT/DT_INIT_ARRAY/DT_FINI_ARRAY/DT_FINI order and a state
machine that drives a caller one call at a time. It runs no guest code itself.
The real caller (#63's admitted CPU profile through the coordinator) and the
gates that must hold before the first call are later slices; see
[the TLS plan](TLS_LIFECYCLE.md) for slices 1 and 2.

## Input: `nw_exec::init::Lifecycle::new`

`Lifecycle::new(&[InitModule], &Memory, InitCaps, &impl InitCaller)` reuses the
loader's types rather than defining new ones:

- `InitModule::placement` is the sparse plan's `ModulePlacement` (ordinal, role,
  bias). Exactly one module has `Role::Main`; ordinals must be unique.
- `InitModule::records` is the module's `dynamic::Metadata::initialization()`. The
  loader already checks each array's size (multiple of 8, at most
  `MAX_ARRAY_ENTRIES`) and that DT_INIT/DT_FINI are executable. The planner uses a
  record's address and `values.len()` (the DT_*ARRAYSZ element count). It never
  follows `values`, which were recorded before relocation.
- `InitModule::needed` lists dependency positions in the input slice, in
  declaration order. Positions are the `LinkageReport` module indexes. The
  integration slice derives them from `LinkageReport::dependencies()` and must
  block on any outcome other than `ExactCandidate`. That adapter is not in this slice.

The module set is the whole static set, loaded and relocated. The planner runs
after relocation (#65), so the array words in guest memory are final targets.

## Order

FreeBSD rtld ([`rtld.c`](https://github.com/freebsd/freebsd-src/blob/6d3244ec2b637828c2832a8fd6b810c069ec59c7/libexec/rtld-elf/rtld.c),
`initlist_add_objects`, `initlist_add_neededs`, `preinit_main`,
`objlist_call_init`, `objlist_call_fini`) was the reference. No code was copied.

1. The main module's DT_PREINIT_ARRAY, in order.
2. Modules in **dependency post-order**, each running DT_INIT then
   DT_INIT_ARRAY in order.
3. Finalization is the exact reverse of the modules that completed: per module,
   DT_FINI_ARRAY from last to first, then DT_FINI.

**Tie-break (deterministic).** The walk visits root modules in reverse input order,
with main last, because rtld walks the later entries of its load-ordered list first.
From each module it visits dependencies in reverse declaration order, because
`initlist_add_neededs` recurses into the next entry before the current one. A
module is appended after all its dependencies. So input order is load order, and
it decides ties between unrelated modules. Duplicate edges, such as a module import
and a DT_NEEDED for the same provider, are harmless.

**Main last.** A dependency on the main module is rejected (`Dependency`), because
an executable has no SONAME to be needed by. Main is then always appended last.

**Deviation from rtld.** rtld marks every listed object as scanned before following
dependencies, so a dependency already in its list can initialize after a dependent,
and cycles are tolerated. This planner always puts dependencies first.

**Cycles: rejected (decision 5, [WOLOLO]).** A dependency already on the walk's
stack is a back edge. `Error::Cycle(modules)` names the cycle: each module needs
the next, and the last needs the first. A self-dependency is a cycle of one. If a
required module set does need a cycle, a later profile must define the order
rtld would use and test it. This profile does not guess.

**Entry skipping, from rtld.** Init and fini array entries 0, 1 and -1 are skipped.
Preinit entries 0 and 1 are skipped, but -1 is not, as in `preinit_main`. A preinit
-1 therefore reaches admission and is rejected unless it is an admitted target. A
DT_INIT or DT_FINI of 0 means none. Skipped entries keep their original
positions, so `InitCall::index` is the array index the guest sees.

## Reading and admission

Each array is read from guest memory once, with one `Memory::read_exact` of
`count * 8` bytes at `bias + address`. The start must be 8-byte aligned and
the end must not overflow (`Address`). Unmapped, partly mapped or unreadable
ranges return `Memory { module, phase, error }`. DT_INIT/DT_FINI targets are
`bias + address`, checked for overflow. Array entries are absolute relocated
addresses.

Every target of every phase, fini included, is passed to `InitCaller::admit`
before the first call. An unadmitted target returns `Unadmitted(call)`, and nothing
has run. rtld reads array entries lazily as it calls them. This planner takes one
snapshot after relocation instead. A constructor that rewrites a later entry of its
own array is not observed, and that is a documented limit.

Other rejections, all before ordering or reading: caps (`Limit`); not exactly one
main (`MainModule`); duplicate ordinal (`DuplicateModule`); dependency out of range
or on main (`Dependency`); unknown or repeated record tag, more than five records,
or a preinit array outside main (`Record`). The gABI allows DT_PREINIT_ARRAY only
in executables. rtld ignores it in other objects, but this profile rejects it.

## State machine

`State`: `Initializing -> InitCall(call) -> ... -> Initialized | InitFailed(failure)`,
then `Finalizing -> FiniCall(call) -> ... -> Finalized | FiniFailed(failure)`.

- `begin_init()`/`begin_fini()` return the next call and mark it in flight, or
  `None` when the phase has finished. `finish(result)` records the result.
  `run_init`/`run_fini` drive the same steps over an `InitCaller`. A coordinator
  continuation can use the step API directly, because each guest call is made by
  the owning participant's thread, never from inside a service.
- **Reentry.** Calling `begin_*` or `run_*` while a call is in flight returns
  `Reentry`, for example a constructor that re-enters the loader.
- **Duplicates.** Asking for initialization again once it has finished or failed,
  or for finalization again once it has finished or failed, returns `Duplicate`.
  Nothing is called twice. `finish` without a call in flight, or finalization
  before initialization ends, returns `Order`.
- **Failure.** A failed call moves to `InitFailed` or `FiniFailed` with
  `Failure { call: { module, phase, index, target }, error }` and stops. Nothing is
  rolled back. A module counts as completed only when every one of its calls
  returned. Preinit belongs to main, which runs last, so a preinit failure completes
  nothing. After an init failure, `begin_fini` finalizes the completed prefix in
  exact reverse. A module that failed part-way is not finalized. rtld has no failure
  concept, because its constructors cannot fail. Here a failure is an emulator-side
  call failure that terminates the contained process.

## Costs and caps

For M modules, E dependency edges and A array entries, `Lifecycle::new` takes
O(M log M + E + A) time and O(M + A) memory. The log term is the duplicate-ordinal
sort, and M is at most 64. The walk is iterative with an explicit stack: each edge is
examined once and each module is pushed once. Cycle naming copies at most M
positions. There are at most `3M` checked reads, one per array, totalling 8A bytes.
Each `begin_*`/`finish` step is O(1). Recording a failure is O(log M) (a binary
search over module call ends).

Caps are checked in one O(M) pass before ordering or any memory read. Caller
`InitCaps` may lower the hard bounds, never raise them:

| Cap | Bound |
|---|---|
| modules | `MAX_INIT_MODULES` = loader `MAX_MODULES` = 64 |
| edges | `MAX_INIT_EDGES` = 16,384, the linkage declaration cap |
| entries (all arrays) | `MAX_INIT_ENTRIES` = 262,144 |
| entries per array | loader `MAX_ARRAY_ENTRIES` = 65,536 |
| records per module | 5, one per tag |

## Evidence

`crates/nw-exec/src/init/tests.rs` (12 tests, Model backend memory):

- Hand-checked chain, diamond, forest, declaration-order and duplicate-edge orders.
- 2,000 random acyclic sets of up to 10 modules match an independent recursive
  oracle of the documented rule. They also pass an order-free property: a
  permutation with every dependency first and main last.
- Cycles of one, of three, and beside an acyclic prefix, each naming exactly the cycle.
- Duplicate ordinal, no main or two mains, dependency out of range or on main,
  unknown, repeated or excess records, and preinit outside main.
- A two-module process with relocated arrays in memory gives the exact call
  sequence, including 0, 1 and -1 skipping, preinit, reversed fini arrays, DT_FINI
  last and bias-relative DT_INIT/DT_FINI. Its pre-relocation `values` are
  deliberately wrong, which proves they are never followed.
- Misaligned, overflowing, oversize (`MAX_ARRAY_ENTRIES + 1`), unmapped and
  partly mapped arrays are rejected. An unskipped preinit -1 and an unadmitted
  DT_FINI are rejected before any call.
- Failures at the first preinit call, at lib's last call, at main's first call and
  inside main's array record the phase. Fini runs only for completed modules, in
  reverse. A fini failure stops and is recorded.
- Reentry while a call is in flight (init and fini), duplicate `run_*`, and
  out-of-order `finish`/`begin_fini` are refused.
- Caps at the limit and one past it: 64 modules in one chain (full walk depth),
  65 modules, each hard cap + 1, and the edge and entry caps.

Mutation check: 18 targeted mutations to `init.rs` were each killed by a failing
test, and the file was restored byte-exactly (SHA-256 compared). They covered
the root order, the dependency order, cycle detection, the -1 rule for preinit,
the 1-skip, the alignment check, the fini reversal, the completed-prefix
boundary, dependency on main, the preinit-outside-main check, the duplicate
ordinal check, the edge, entry and per-array caps, admission, the fini start
for completed modules, reentry refusal and fini-before-init refusal.

## Limits

- No real guest call: `InitCaller` is implemented by a recording model. Wiring it
  to #63's call path, `MAX_CALLBACK_DEPTH`, and the gates (relocation done, TLS
  ready, required providers ready) are the integration slice.
- No `LinkageReport` adapter yet (see Input).
- Array entries are snapshotted once after relocation (see Reading and admission).
- Dynamic load/unload (dlopen-style) initialization and at-exit registration are
  not covered.
- Process entry and argument blocks are slice 3.

## Decisions

Taken here without waiting: dependencies are always first (a deviation from rtld's
scan marking); dependencies on main reject; DT_PREINIT_ARRAY outside main rejects;
a module whose initializers fail part-way is not finalized; arrays are snapshotted
before the first call; the step API is the primitive.

**[WOLOLO]** Decision 5: dependency cycles reject in this profile.
