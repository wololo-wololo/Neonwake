# Companion initialization ownership and arguments

Research and implementation plan, 3 December 2026. Part of #66; baseline #105.

## Evidence and limits

Generic ELF preinit rules and FreeBSD constructor arguments do not establish
every CRT contract. LLVM's pinned [console toolchain driver](https://github.com/llvm/llvm-project/blob/c8187ce00b05d2b4fca9d02aedea78bdc5ab6160/clang/lib/Driver/ToolChains/PS4CPU.cpp)
selects `-fno-use-init-array` for both console targets. This is compiler policy,
not evidence that an arbitrary executable has no constructor lists. The public
[module entry interface](https://github.com/shadps4-emu/shadPS4/blob/e771049b94e75517dbb8504ed159b0dce81f33b6/src/core/module.cpp)
also differs from FreeBSD's argc/argv/environ constructor convention; it is
implementation evidence for another platform, not an interchangeable retail ABI.
No reference implementation is copied.

Private bounded static research tests array ownership and register use against
relocations and initialized source coverage. Its detailed findings remain in
ignored local reports. No executable image is extracted or run. A static call
site does not prove runtime reachability, callback authority, complete argument
semantics, or the meaning of a returned status.

## Implemented ownership policy

`Lifecycle::with_ownership` allows an explicit owner to delegate a selected shared module's preinit array
   to that module's DT_INIT. Preserve nonempty shared-array rejection by default. Select modules
   individually, require a nonempty preinit array and a nonzero DT_INIT, and
   retain existing graph, record, count and target checks. The loader must not
   read, schedule or report a separate call to a delegated array entry. Retained
   `DelegatedPreinit` records bind each choice to its exact relocated, aligned
   array span and DT_INIT address. Main
   ownership and other arrays remain governed by their existing rules.

An explicit zero-length shared PREINIT record is accepted as empty metadata,
with no array read, address arithmetic, scheduled call or delegation record.
The production inspector retains paired pointer/size tags when size is zero;
zero count is distinct from a nonempty array whose slots contain zero. Tag
uniqueness, graph and cap checks still apply. The selected-owner API continues
to require a nonempty span. This case adds one constant-time count check and
no allocation or guest operation. It does not select a module-start ABI.
The change adds O(M+S) validation and O(S) retained ownership for M modules
and S explicitly delegated modules, bounded by the existing module cap. A fixed
module-cap bitmap detects duplicate choices without a nested scan. It changes
neither canonical memory, execution budget, target checks nor thread ownership.

## Researched default and runtime check (#195)

[PREINIT_OWNERSHIP_PLAN.md](PREINIT_OWNERSHIP_PLAN.md) establishes that a
shared module's preinit array is consumed by that module's own `DT_INIT`,
not by the loader. `init::crt_owned_shared_preinit` selects every nonempty
shared array for this primitive, and `startup-run` uses it by default.
`GuestThread::run_initialized` now fails an owning `DT_INIT` that returns
without guest loads of every delegated slot (`preinit-unconsumed`). See
[PREINIT_OWNERSHIP.md](PREINIT_OWNERSHIP.md). `Lifecycle::new` and
`with_main_owner` still refuse a nonempty shared array.

## Argument research decision

The initial plan considered distinct register bindings per planned call. Further
research did not establish the admitted caller's argument values, callback
authority or return-status contract. That extension is deferred until a concrete
caller needs it. The existing runner still takes explicit supplied arguments;
no guessed argc/argv/envp, callback, parameter pointer or status interpretation
is installed. Shared-preinit ownership does not settle those separate questions.

Update for #140: one concrete caller is now decoded. The runner takes one
optional `CallerProfile` per module position, and a module with a planned call
and no profile is refused before any call runs. Only the companion C-library
initializer's profile (zero arguments, checked status 0) is admitted. See
[remaining startup evidence](STARTUP_TCB_ARGUMENT_EVIDENCE.md#caller-profiles-admitted-from-private-call-site-decoding).

## Acceptance

Use independently authored model and actual Machine cases. Prove a delegated
preinit executes once inside DT_INIT, default rejection, missing-owner/DT_INIT
refusal, unchanged main and other array behavior, and preservation of graph and
caps. Exercise checked and native paths, failure before entry and retained
thread/TLS ownership. Measure 2/8/64-module growth with main at every position. Run pinned
workspace checks, Windows/Linux CI, 100 repeats for threaded cases, and separate
source/cost review with compiled mutations. No title-startup claim follows from
these authored fixtures.
