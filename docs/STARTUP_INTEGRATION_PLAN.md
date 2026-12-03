# Canonical startup integration research and plan (#66 / #67)

Research date: 3 December 2026. Baseline 66234f6c includes accepted main
80b7bbcf and the reviewed draft #87. This plan precedes implementation.
The active #65 linker and #8 wave work belong to other sessions.

## Established behavior and boundaries

ELF dynamic linking requires relocation before transfer to application code;
initialization follows dependency ordering. Reference:
https://gabi.xinuos.com/elf/08-dynamic.html (initialization/termination section).
FreeBSD amd64 crt1 at commit 6d3244ec2b637828c2832a8fd6b810c069ec59c7,
lib/csu/amd64/crt1_s.S lines 34-82, takes an argument-block pointer in RDI and
cleanup in RSI, realigns its stack and calls __libc_start1. This is a named
compatibility profile, not proof of console startup or generic ELF process entry.
The reference is retained locally; no implementation is copied.

Existing Lifecycle already reads relocated init arrays, pre-admits their targets,
and records actual per-call results. It rejects cycles/unreachable modules and
snapshots every array before any call. Reuse those explicit restrictions.
Main CRT ownership is unresolved for target startup: some FreeBSD CRT profiles
run main initialization themselves. Never run both CRT and emulator initialization.
Required entry/process parameters, ABI/control state and provider closure remain
independent gates; no synthesized defaults discharge them.

Existing Machine runs canonical scalar instructions through Participant, including
imports and callbacks. Its root sentinel return currently asks Participant::exiting
and releases the participant. That is correct for a thread entry but wrong between
constructors. GuestThread already owns a ThreadPool slot and Participant, validates
canonical memory identity before ordinary/reserved writes, and releases participant
before slot on every exit. It is unnecessarily coupled to the Windows fixture
Runtime. Reuse this ownership rather than add another stack/TLS manager.

ThreadPool currently accepts caller-provided templates, not proof of relocation.
The #65 owner is implementing binding/relocation publication and its TLS adapter.
Do not duplicate that builder or label existing preflight candidates ready.

## Planned topic PRs

### #66 canonical thread and lifecycle caller

1. Make existing GuestThread ownership portable; keep legacy Runtime entry behind
   its existing platform cfg. Add Machine execution through the same owner.
   Reuse a private borrowed Machine loop while retaining public consuming run RAII.
2. Distinguish balanced function return from explicit thread exit in outcomes.
   Add a bounded initializer-call sequence on one retained participant/TLS slot;
   intermediate returns do not send exit notifications. Explicit Exit, failed
   instruction, budget exhaustion and cancellation are terminal. Never mark an
   initializer complete because a worker stopped or returned an exit code of zero.
3. Prepare each canonical call frame through its participant after identity and
   admission checks. Never hold the pool/coordinator lock across guest execution.
   Preserve source pins, logical PCs, canonical stack and TLS across service phases.
4. Reuse Lifecycle begin/finish to record completed prefix and forbid process entry
   after failure. The first call profile is explicit authored scalar SysV calls;
   this does not assert target main CRT ownership or complete CPU coverage.
5. Connect verified #65 outputs only when its typed ownership/generation APIs are
   available. Record remaining dependency gates if that work is still in progress.

### #67 canonical service driver

Consume GuestThread/Machine requests with the existing Dispatcher, provider
registry, waits, files and callback machinery. No parallel service catalog or raw
host-pointer ABI. Exact binding identity comes from #65; authored explicit imports
exercise the bridge before that dependency lands. Independently research driver
cancellation, reserved thread starts, completion draining and failure containment.
No unknown service/trap/fabricated return counts as a working provider.

## Validation and cost plan

Author scalar code with independently calculated expected stack/TLS/output bytes.
Exercise ordinary and reserved starts, two slots, canonical alias visibility,
imports/callbacks, wrong Memory with equal VAs, cancellation, budget and unsupported
instruction failures, early explicit Exit, balanced return and cleanup. Prove an
initializer and process entry share TLS and constructor failure prevents entry.
Mutation checks must catch lost identity guards, premature slot release, false
lifecycle success and constructor-as-thread-exit behavior.

Thread ownership adds O(1) beyond existing O(S+K) TLS setup and O(n+b) entry-frame
encoding. Guest execution stays budget-bounded; callback depth remains eight.
Lifecycle overhead is O(C) for C calls plus existing planner/guest work. Measure
three increasing call/thread/template sizes and retain failures separately.

Run pinned Rust 1.98.1 formatting, check/build/Clippy, debug/release workspace tests,
replay/status and Windows/Linux CI. Threaded checks run 100 repetitions; independent
correctness/cost review precedes readiness. Hardware evidence is separate.
No target execution, private input, complete x86 support, startup success or
throughput claim follows from authored integration tests. No new dependency.

## Threat and ownership boundaries

Untrusted metadata, entries, pointers and service arguments must stay bounded and
fallible. Matching virtual addresses do not establish Memory identity. Service and
GPU transitions require actual canonical version publication and completed GPU
ownership. Retain owners until workers/callbacks stop. Child-process containment is
not a security sandbox. Public evidence uses only authored inputs; private evidence
stays ignored/local. Control the game only through command-driven harnesses.

## Integration findings before the thread bridge

Independent source review found that pool TLS+errno mappings are usually shorter
than one host page. NativePagePlan correctly rejects those partial pages. Round
the owned allocation/mapping and start image to LAYOUT_PAGE, retain the logical
ThreadBlock length, charge the full backing budget, and zero all padding on reuse.
Do not relax native mapping validation or silently switch address modes.
Sparse materialization currently budgets only module bytes; #65 integration must
reserve explicit process headroom in the same Memory for stacks/TLS. No second
Memory can stand in for that missing budget.

## Constructor call profile

Independent primary-source review pins FreeBSD rtld to
860f88a7be61798289bbb62fe80a243186c3c324: rtld.c lines 954-982 confirms TLS
initialization after relocations and conditional main-CRT ownership;
amd64/rtld_machdep.h lines 69-70 passes argc/argv/environ to constructors.
The first execution bridge accepts explicit scalar argument values, not inferred
console arguments. It keeps the original process argument frame untouched above
the constructor stack entry; constructor calls use space below its red zone.
No stack argument block is rebuilt between calls. A single total instruction/
transition budget covers all calls and entry. Intermediate returns skip thread
exit, explicit Exit fails initialization, and only actual return completes a call.
Main initializer ownership must already have been chosen when constructing the
Lifecycle. This bridge does not turn an unlinked image into a startup capability.
