# Canonical Machine service sessions (#67)

A prepared process can now dispatch imports from scalar guest instructions
through the existing startup providers. The caller supplies one fresh
`Coordinator<CheckedCanonicalPort>`, the matching `Machine` and TLS
`ThreadPool`, a session-bound `Dispatcher`, and explicit execution limits.
The driver checks the address space, dispatcher owner, empty roster and root
entry before admission. The Machine's guest address table supplies the dense
import IDs. Provider identity, ABI signatures, and preflight remain owned by
the dispatcher, registry and linkage layers.

`run_machine_session` starts the prepared entry directly.
`run_initialized_machine_session` first runs an explicit `Lifecycle` on
the same retained thread, with one caller-supplied `CallerProfile` per module
(a module with a planned call and no profile refuses the start, #140). An
initializer may use the same services as the entry. A failed initialization
keeps its typed error and prevents root entry. A dispatcher failure keeps its
original execution error even when it wakes the worker during a constructor.
The lifecycle's state records the constructor at which it stopped.

## Epochs and shutdown

The driver waits for a guest request, a ready completion, its earliest guest
monotonic deadline, or the host run deadline. Reader and worker notifications
are sent after work is published. A future manual-clock deadline cannot
advance with host time. A host that advances the manual clock must then use
the coordinator notifier to wake the driver.

The coordinator quiesces participants and seals CPU ownership before the
driver expires waits, handles every call (including callback results and
requested thread exits), prepares pending reserved children, and finishes
eligible wait/read completions. It resumes before launching prepared
children on host workers. The next quiescence waits for the admitted children.
Service reads/writes use checked canonical access. An async read copies bytes
in the existing bounded sealed slices and the guest sees completed writes
through any valid alias.

Created workers may return or end through `ThreadExit`. The driver reaps by
dispatcher handle, after the thread's participant and pool slot have stopped.
Child failure aborts the session and leaves pending joins without a fabricated
value. Root return ends the contained process. Explicit root `ThreadExit`
is outside this first profile and stops with `UnsupportedProfile`. Missing
services and diagnostic traps stop with `MissingImport`. The published
abstract service ABIs still need verified console adapters.

A root return or wall deadline cancels remaining guest workers, closes the
canonical port, and drains pending waits and reads. The dispatcher stops
and joins its host readers before releasing every handle in its descriptor
table. Other users' kernel file handles retain their ownership. The wall
deadline returns `Error::Limit`. Scope-local cancellation also wakes parked
workers during unwinding. Primary execution or provider errors are preserved.
`Coordinator::failure` retains terminal port failures. A failed coordinator
may retain frozen mappings until dropped. Shutdown relies on cooperative
instruction polling and host provider I/O. It cannot interrupt a blocking
host file operation. Runtime initializers/finalizers owned by the target
or its CRT still require verified startup policy.

## Costs

For P at most 64 participant slots, C queued calls, X exits, S starts and
K retained code ranges plus import addresses, the runner and call bookkeeping
cost O(P + C² + X log P + S(P + log K)) per processed epoch. The C² term
includes the coordinator's linear scan per call response or block. Reservations
scan the roster per start and the Machine checks each start address against
its retained tables. Providers and backing acquisition/publication have
their existing costs. The driver retains O(P) worker handles, exit records
and unlaunched threads, counting unreaped workers toward the cap. A start
copies O(T + F) initialization bytes for T prepared TLS bytes and F frame
bytes. Closing D remaining descriptors takes O(D log H) kernel table work
for H file handles in the shared kernel, after the reader threads stop.

The asynchronous path retains the configured slice/worker/buffer limits. Its
authored cases verify 32, 4,096 and 12,288 published bytes with a 4,096-byte
slice cap.

## Authored acceptance

`crates/nw-exec/tests/machine_services.rs` exercises the public runner with
checked translated storage and exact native storage. It verifies alias bytes
and backing version identity, read-only output errors and descriptor cleanup,
reserved child starts with per-thread errno and TLS, destructor callbacks,
real join results, rejected imports and bad starts, timeout completion,
worker failure, typed constructor failures and open file cleanup on return or
abort. The tests use generated instructions, file contents and provider keys. This evidence establishes the
tested scalar startup service path. Console-specific import resolution,
title startup, and gameplay acceptance remain separate.

Windows source revision `cb806dfb` passed 936 tests in each workspace profile,
with 60 existing hardware, SDK and benchmark tests ignored. A separate
fault-injection run passed 88 tests, with one existing test ignored. Four
100-process sweeps verified 2,200 test executions. Nine isolated compiled
defects were detected. The source and test executable hashes stayed unchanged
during the stress runs.
