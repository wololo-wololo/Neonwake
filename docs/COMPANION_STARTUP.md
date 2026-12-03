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

## Planned bounded changes

1. Allow an explicit owner to delegate a selected shared module's preinit array
   to that module's DT_INIT. Preserve rejection by default. Select modules
   individually, require a nonempty preinit array and a nonzero DT_INIT, and
   retain existing graph, record, count and target checks. The loader must not
   read, schedule or report a separate call to a delegated array entry. Main
   ownership and other arrays remain governed by their existing rules.
2. Bind constructor register arguments to individual planned calls. Reject a
   missing, extra, reordered or mismatched binding before any constructor runs.
   Preserve the explicit uniform-argument option. No guessed argc/argv/envp,
   callback, parameter pointer or success-status interpretation is installed.

The first change adds O(M+S) validation and O(S) retained ownership for M modules
and S explicitly delegated modules, bounded by the existing module cap. The
second adds O(A) preflight and O(1) lookup per call for A already bounded planned
calls, with borrowed arguments and no runtime allocation. Neither changes the
canonical memory, execution budget, call-target checks or thread ownership.

## Acceptance

Use independently authored model and actual Machine cases. Prove a delegated
preinit executes once inside DT_INIT, default rejection, missing-owner/DT_INIT
refusal, unchanged main and other array behavior, and preservation of graph and
caps. Distinct arguments must reach distinct calls, including a guest tail
callback, while a mismatched binding causes no constructor side effects.
Exercise checked and native paths, service-session propagation, failure before
entry and retained thread/TLS ownership. Measure 1/8/64-module growth. Run pinned
workspace checks, Windows/Linux CI, 100 repeats for threaded cases, and separate
source/cost review with compiled mutations. No title-startup claim follows from
these authored fixtures.
