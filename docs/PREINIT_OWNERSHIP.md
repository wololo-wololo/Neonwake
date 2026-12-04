# Shared preinit-array ownership (#195)

Implemented contract, 4 December 2026. The research and evidence behind it are
in [PREINIT_OWNERSHIP_PLAN.md](PREINIT_OWNERSHIP_PLAN.md). The underlying
delegation primitive is described in [COMPANION_STARTUP.md](COMPANION_STARTUP.md).

## Rule

A shared module's nonempty `DT_PREINIT_ARRAY` belongs to that module's own
`DT_INIT`. The loader never reads, skips, admits or calls its slots. The
owning `DT_INIT` is an ordinary loader-owned call in dependency order, so the
array runs after the module's dependencies have initialized and before the
module's own `DT_INIT_ARRAY`. Slot semantics are whatever the owning code does;
the interpreter executes that code, so a null slot skipped by the CRT is never
called, a relocated slot is called at its relocated address, and a -1 slot
that the CRT calls stops at an unadmitted target. rtld's "skip 0 and 1"
preinit rule applies only to a loader-owned (main) preinit array.

## Library (`nw_exec::init`)

- `crt_owned_shared_preinit(modules) -> Vec<usize>`: every module with
  `Role::Shared` and a preinit record that has at least one entry, in input
  order. Main, empty records and other tags are never selected. A repeated
  preinit tag is left to the lifecycle's record refusal. O(M + R).
- Pass the result as `Ownership::shared_preinit` to
  `Lifecycle::with_ownership` (or `StartupOwner::lifecycle`). The existing
  checks still apply: a selected module needs a nonzero `DT_INIT`
  (`init-preinit-ownership` otherwise) and an aligned, in-bounds relocated
  span; graph, record, count and cap checks are unchanged.
- `Lifecycle::new` and `Lifecycle::with_main_owner` keep refusing a nonempty
  shared preinit array (`init-record`). The library default is unchanged; the
  policy is opt-in for callers that adopt the console startup rule.

## Runtime consumption check

`GuestThread::run_initialized` (and every session or startup-owner path built
on it) arms a slot watch on the calling participant before calling a
`DT_INIT` that owns a delegated span (`Lifecycle::shared_preinit`, matched by
module, phase and target). Every *successful* scalar guest instruction load of
exactly 8 bytes at a slot address marks that slot. The watch is disarmed on
every path. If the call returns and any slot is unmarked, the call fails with
`nw_exec::Error::PreinitUnconsumed` (`preinit-unconsumed`). The failure
keeps the returned call's evidence: phase `EntryReturn` at the return
sentinel, with the call's retired steps and budget. The lifecycle
moves to `InitFailed`, the owning module does not complete, its
`DT_INIT_ARRAY` and the entry never run. Earlier modules stay completed.

Counted: every successful scalar load made by a guest instruction on this
participant during the call, including stack pops and returns, memory `CMOV`
whose condition is false, and loads made by guest callbacks that run inside the
call. Not counted: loads by host services, vector loads, locked or otherwise
atomic accesses, the interpreter's read of a service reply's return slot,
partial, wider or misaligned loads, loads outside the span, and loads made in
any other call or by any other participant. A failed call keeps its own error. The check proves that the owner
traversed every slot, not what it did with each value; the executed code
determines that. The abstract `Lifecycle::run_init(InitCaller)` model path
cannot observe loads and performs no check.

Cost: one branch per scalar guest load while no watch is armed; while one is,
a range test and one bit update. The bitmap holds one bit per slot, at most
`MAX_ARRAY_ENTRIES` (65,536) bits, allocated once per owning call.

## Startup path (`startup-run`)

`--companion-preinit` now defaults to `delegate`, which applies
`crt_owned_shared_preinit` to the linked modules. `reject` keeps the strict
library refusal for comparison. No other value is accepted: there is no
policy that has the loader run a shared preinit array or that ignores one.
The `NWRUN001` record, its option byte and its validation are unchanged; a
default run now sets the delegation option. An unconsumed span is reported as
class `initializer-refused` with code `init:preinit-unconsumed`.

## Evidence

- Model fixtures (`init/tests/companion.rs`): the selector takes exactly the
  nonempty shared records; a repeated tag stays a record refusal; a selected
  module without `DT_INIT` refuses; no preinit call is scheduled.
- Slot-watch unit tests (`init/watch.rs`): only exact aligned 8-byte loads
  inside the span count; multiword bitmaps; misaligned or oversized spans
  refuse.
- Machine fixtures (`tests/machine_threads/preinit_ownership.rs`), canonical
  and native: an authored CRT that finds its own span through RIP-relative
  addresses and walks it forward. A relocated slot runs exactly once, inside
  the owner's `DT_INIT`, after the dependency's `DT_INIT` and before the
  owner's `DT_INIT_ARRAY`. Null slots are skipped and still count as read. A
  -1 slot is read and its call is refused at the call instruction
  (`execution-range`) before entry. An owner that walks no slot, or only
  some, fails with `preinit-unconsumed` after returning, with its call's
  evidence, and neither its `DT_INIT_ARRAY` nor the entry run. A dependency
  that reads every slot before the owner does not consume the owner's span.
  With two delegated owners each is judged on its own span and call: the
  failing one is identified and earlier completed modules stay completed.
- Existing companion fixtures still pass: an owner reading its slot through
  `call [rdi]` is a counted load.

## Not claimed

The console loader itself is not observed; see the plan for the evidence and
its limits. A main executable's preinit array keeps the separate rules of
[MAIN_CRT_OWNERSHIP.md](MAIN_CRT_OWNERSHIP.md). A run that passes the
lifecycle gate is a diagnostic, not startup.
