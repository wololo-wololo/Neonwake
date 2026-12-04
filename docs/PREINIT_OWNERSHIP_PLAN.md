# Shared preinit-array ownership (#195): research and plan

Research and plan, 4 December 2026. Child of #66, found by the bounded
diagnostic run of #145; launch gate L2. Public wording is "the target title".
Exact module identities, addresses, relocation rows and code listings stay in
ignored private evidence.

## Question

The bounded `startup-run --deferred-stops` diagnostic (#145) refuses at the
lifecycle gate (`init-record`) because a supplied shared module carries a
nonempty `DT_PREINIT_ARRAY`. Who consumes such an array on the console: the
module's own `DT_INIT`/CRT, the loader, or nobody? Which slot values matter?

## Public evidence

- **ELF gABI** ([dynamic section](https://gabi.xinuos.com/elf/08-dynamic.html),
  table 8.1 and section 8.6). `DT_PREINIT_ARRAY`/`DT_PREINIT_ARRAYSZ` are
  processed only in an executable and are *ignored* in a shared object. Pre-init
  functions run after relocation and before any shared-object initialization.
  Within one object `DT_INIT` runs before `DT_INIT_ARRAY`. Arrays run in array
  order. The gABI defines no 0 or -1 sentinel for these arrays.
- **FreeBSD rtld** ([`rtld.c`](https://github.com/freebsd/freebsd-src/blob/main/libexec/rtld-elf/rtld.c)).
  `preinit_main` is called only for the main object, and only when the main
  CRT does not run its own arrays (`crt_no_init`). Otherwise rtld clears main's
  preinit, init and fini arrays and DT_INIT/DT_FINI, leaving them to the main
  CRT. The preinit array of any other object is never walked by rtld. The
  console's process model descends from this lineage, but the console loader
  itself is not available for inspection.
- **FreeBSD csu** ([`crtbegin.c`](https://github.com/freebsd/freebsd-src/blob/main/lib/csu/common/crtbegin.c)).
  Legacy `.ctors`/`.dtors` lists carry a -1 sentinel at index 0. The shared
  CRT does not walk preinit arrays.
- **Console homebrew CRT** ([OpenOrbis `crtlib.c`](https://github.com/OpenOrbis/OpenOrbis-PS4-Toolchain/blob/0a1aaf9dd4a92695538bdeb09fb056d06dd11725/src/crt/crtlib.c)).
  A shared module's start routine walks its own constructor array itself
  (no preinit array, no null or -1 check). This is precedent that the
  platform's shared-module CRT, not the loader, walks the module's own
  constructor lists. It is a different toolchain and proves nothing about the
  target title's CRT.
- **LLVM console driver** ([`PS4CPU.cpp`](https://github.com/llvm/llvm-project/blob/c8187ce00b05d2b4fca9d02aedea78bdc5ab6160/clang/lib/Driver/ToolChains/PS4CPU.cpp)).
  Selects `-fno-use-init-array`, so constructors go to legacy lists that a CRT
  walks. Compiler policy, corroboration only.
- **Comparison implementation, not copied** ([shadPS4 `module.cpp`/`linker.cpp`
  at e771049b](https://github.com/shadps4-emu/shadPS4/blob/e771049b94e75517dbb8504ed159b0dce81f33b6/src/core/module.cpp)).
  Records the preinit and init array tags but never walks any of them, for
  libraries or the executable. It calls each module's `DT_INIT` and leaves the
  arrays to guest code.

No public source states the console loader's behavior for a shared preinit
array directly.

## Private target observation (summary)

Read-only static observation of the supplied target-title inputs, through the
existing checked range reader, with unchanged input fingerprints and no
execution (details in ignored `local/nw195-research/`):

The module that carries the nonempty shared preinit array walks that span
itself, from its own `DT_INIT`. The code, relocations and per-module details
stay private.

## Conclusion: owner

**The module's own `DT_INIT` consumes its preinit array. The loader does not.**

- The module's code proves consumption by `DT_INIT` for the inspected inputs.
- A separate loader pass would call each nonzero slot a second time, before
  the CRT's own ordering. That contradicts the module's code, and it
  contradicts the gABI and the rtld lineage, which never walk a shared preinit
  array.
- "Nobody consumes it" contradicts the module's code.

Ordering that follows from this: a delegated array runs inside its module's
`DT_INIT`, so after all of that module's dependencies have initialized and
before that module's own `DT_INIT_ARRAY`. It does not run before all shared
initialization, as the main executable's preinit array does under rtld.

Slot semantics are the owning CRT's, not the loader's. The loader must not
read, skip, admit or call slots. The interpreter executes the CRT's actual
code, so whatever that code does with a null, relocated or -1 slot is what
happens; a transfer to a -1 slot is refused at the transferring instruction.
rtld's "skip 0 and 1" preinit rule does not apply to a delegated array. The
authored fixtures model a generic forward walk that skips null slots and calls
every other value.

### What remains unproven

- The console loader itself was not observed. The conclusion rests on the
  module's own code plus the gABI and rtld lineage.
- A different module, toolchain or CRT might not walk its preinit array.
  Static proof covers only the inspected inputs. The policy below therefore
  checks consumption at run time instead of assuming it from the tag.
- A shared preinit array whose module has no `DT_INIT` has no demonstrated
  consumer. It stays refused.
- The main executable's preinit array keeps the existing main-ownership rules
  ([MAIN_CRT_OWNERSHIP.md](MAIN_CRT_OWNERSHIP.md)); this plan does not change
  them.
- Runtime consumption on the real inputs is not yet observed (see
  [BOUNDED_STARTUP.md](BOUNDED_STARTUP.md)).

## Plan

1. **Named default policy (nw-exec).** `init::crt_owned_shared_preinit(modules)`
   selects every shared module with a nonempty preinit record. Passed as
   `Ownership::shared_preinit`, the existing lifecycle then requires a nonzero
   `DT_INIT` and an aligned, in-bounds span, and records `DelegatedPreinit`.
   `Lifecycle::new` and `with_main_owner` keep refusing a nonempty shared
   array; the library default does not change.
2. **Runtime consumption check (nw-exec).** When `run_initialized` calls a
   `DT_INIT` that owns a delegated span, the participant arms a slot watch for
   that span. Every successful 8-byte guest instruction load exactly at a slot
   marks it. If the call returns without every slot having been read, the call
   fails with `Error::PreinitUnconsumed` (`preinit-unconsumed`), the lifecycle
   stops in `InitFailed`, and the entry never starts. Loads made by host
   services, partial or unaligned loads do not count. A delegated array is
   therefore accepted only when its owner actually traverses it.
3. **Startup path default (CLI).** `startup-run` uses the policy by default.
   `--companion-preinit` keeps `delegate` (now the default) and `reject` (the
   strict library default, for comparison). Any other value remains a usage
   error. There is no option to have the loader run a shared array or to
   ignore it.
4. **Authored fixtures.** Canonical and native Machine cases with an authored
   forward-walking CRT: a relocated slot runs once, inside `DT_INIT`, after a
   dependency's `DT_INIT` and before the module's `DT_INIT_ARRAY`; a null slot
   is skipped and still counts as consumed; a -1 slot is called by the CRT and
   stops; an owner that reads no slot, or only some, refuses as unconsumed;
   missing `DT_INIT` refuses; the policy selects exactly the nonempty shared
   arrays. Model fixtures for the selector. Compiled mutations of the
   selector, the watch and the check.
5. **Real run.** Repeat the bounded diagnostic without the option, with cold
   processes and unchanged input fingerprints, and record whether it reaches
   target instructions.

Cost: one branch per guest instruction load while no watch is armed, and an
O(1) range test plus a bitmap update while one is. The bitmap holds at most
`MAX_ARRAY_ENTRIES` bits per call, allocated only for a delegating `DT_INIT`.
The selector is O(M + R) for M modules and R dynamic initialization records.
