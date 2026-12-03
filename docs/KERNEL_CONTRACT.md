# Synthetic kernel services (#18)

nw-kernel supplies explicit M0 semantics. It is not a console ABI implementation.
It does not depend on nw-memory, which is used only by its consumer tests, or on
graphics. nw-memory does not depend on it either. It has no import-name registry:
names that resolve to nothing are worse than no names. Imports are bound by the
loader (`load_program_with_imports`), and an undefined symbol fails with
MissingSymbol rather than appearing to succeed (#37).

## Objects and waits

Typed process-unique handles are never reused; a foreign/closed handle cannot reach
a replacement object. One control mutex protects small object tables/predicates.
Each blocked thread has its own condition variable, so a wake-up reaches only
the threads it is meant for, in O(log n) each. If a woken thread times out or is
cancelled while its event or mutex is available, the next waiter is woken instead. Bulk memory copies, file syscalls,
thread callbacks and native joins run outside this mutex.

Manual events stay signaled until reset and wake all eligible waiters. Auto events
consume one stored signal for one waiter; repeated signals coalesce, they are not a
counting semaphore. Fairness is unspecified. A close observed by an already waiting
caller returns Closed; lookup after close returns InvalidHandle. Under the predicate
lock, shutdown/cancellation wins over readiness, readiness wins over an expired
deadline, and absence after registration wins over readiness/timeout. These are
synthetic rules, not an inferred target title contract.

Deadlines are absolute Durations from a service-local monotonic origin. The real
clock uses Instant; the manual clock advances only via advance(), which wakes the
threads whose deadlines have passed. Overflow is rejected. Spurious wakeups retain the original deadline.
Guest clock domains (wall, elapsed, virtual TSC) derive from this clock; see
[STARTUP_SERVICES.md](STARTUP_SERVICES.md).
Cancelling a token immediately wakes the threads that are waiting with it. Closing a token makes
its future use invalid. Thread join has a deadline and is interrupted by shutdown
when its target is still running; an already exited target may still be joined.

Guest mutex ownership belongs to ThreadContext. Recursive lock and wrong-owner
unlock fail; contention supports timeout/cancellation. Closing an owned mutex is
Busy. Owner exit marks it permanently OwnerDied and wakes contenders; recovery and
priority inheritance are unsupported, never silently approximated.

## Workers, TLS and teardown

Kernel owns native join handles. Workers can start other workers with
ThreadContext::spawn until shutdown starts. If a thread can't be created, its task
is dropped after the control mutex is released. Managed workers can join exited
workers until every worker has exited. Other threads may get Shutdown instead. Registration precedes worker execution; states are
Created, Running and Exited, and a successful join removes the handle. Self-join and
double join fail. Panics are caught and returned as ThreadPanicked. Before Exited is
published, guest TLS values are cleared and owned mutexes are marked owner-dead.
TLS keys are non-reused typed handles; values default to None and are scoped by
guest worker identity. Freeing a key clears all its
values, and only visits the workers that set one.

Kernel and ThreadContext are !Send/!Sync owners. Services is cloneable and shareable;
the context cannot escape into a foreign worker and impersonate a mutex owner.
Managed tasks must cooperate with stop requests. Kernel::shutdown uses a real
monotonic timeout even when service time is manual. It rejects new work, wakes waits,
waits for workers and registered file I/O, then joins outside locks and releases
service resources. A timeout retains every unresolved worker/I/O owner for retry.
Drop uses the same steps without a timeout, so exited workers stay joinable until
every worker has exited. It can block for an uncooperative worker. There
is no safe forced termination/detachment shortcut.

When composing services, stop kernel producers first, complete or confirm-cancel
their memory publications, then call Memory::shutdown. Memory Busy and kernel Timeout
are actionable retained-work results. Successful shutdown is idempotent. The host
OS may block a regular-file syscall; cancellation does not pretend to cancel it.

## Filesystem capability profile

A mount is an explicit manifest of guest-relative UTF-8 names and already-open
regular File capabilities. The trusted bootstrap selects/opens those host files.
Guest lookup never traverses a host path or follows a new symlink/reparse point.
The guest namespace is case sensitive and uses /mount/path. Empty components,
dot/parent components, backslashes, colons, NUL and host absolute paths are rejected.
There is no directory traversal, writable mount, device/network file or save API.

Open creates an owned handle; metadata returns length. read_at uses positional
offsets, permits zero bytes, returns short counts/EOF, retries Interrupted and
returns other OS failures as numeric Host codes without private paths. Per-call
buffers are limited to 1 MiB and at most 64 file operations may be in flight; excess
work returns Busy. Closing/unmounting removes future lookups while in-flight Arc
owners remain valid. Shutdown reports retained I/O and waits for it on retry.
Input file immutability is not implied by read-only guest access: external host
writers remain possible, so reproducible capture must verify its inputs separately.

### Host manifest builder rule (#67)

No manifest builder exists yet; tests pass handles they opened themselves.
The builder that later turns a host directory into a mount must keep the
"never follows a link" property for the files it selects, not only for guest
lookups:

- Enumerate with `symlink_metadata` (`lstat`), never `metadata`, and reject
  every entry that is a symlink, a junction or any other reparse point, or
  not a regular file.
- Open each file without following a link: `FILE_FLAG_OPEN_REPARSE_POINT`
  on Windows (and reject the handle if it is a reparse point), `O_NOFOLLOW`
  elsewhere, so a link swapped in after enumeration is not followed.
- Verify that the opened handle's final path (`GetFinalPathNameByHandleW`,
  `F_GETPATH`, or `/proc/self/fd/N`) lies under the canonical mount root,
  and that it is still a regular file, before the handle enters the manifest.

`Services::open_files()` reports the open handles (from `open_file`, not yet
closed) so adapters can test that refused opens, stats and closes release
theirs.

## Consumer fixture contract and later imports

tests/consumers.rs demonstrates two independent public-API callers: replay builds
fresh logical-ID mappings, runs a controlled worker publication and reads an alias;
loader builds adjacent image segments, applies a cross-segment relocation and seals
the header read-only. Neither fixture executes guest instructions or Vulkan.

The #3 fixture format is already defined in [replay fixtures](REPLAY_FIXTURES.md),
as version 1. It has its own test model and does not use nw-memory yet. These
consumer tests are not a second format. Using nw-memory for replay needs: logical
backing/view IDs; size, guest extent,
backing offset and protection; ordered CPU writes and staged producer completion or
confirmed cancellation; exact expected output bytes/errors; no raw host pointers or
process-local handles. The fixtures are executable examples, not agreement from
#3's owner. Keep its actual harness integration acceptance gate open until adopted.

For #17/#16, extract required imports locally from the permitted target image,
record signatures and observed callers, map each to a verified semantic subset,
and open scoped issues for unsupported I/O/audio/input/persistence services. Public
reports use sanitized identifiers and synthetic reproductions. No private import
inventory, gameplay or save/relaunch/load evidence is available from this suite.
