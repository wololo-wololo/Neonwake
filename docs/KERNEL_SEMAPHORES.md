# Kernel semaphore startup profile (#220)

The manifest can bind KernelSemaphoreCreate, KernelSemaphoreWait,
KernelSemaphorePoll, KernelSemaphoreSignal and KernelSemaphoreDelete as one
complete family. Identities remain private and exact; this does not add POSIX
sem_t, named/opened semaphores or a general console-compatibility claim.

## Qualified subset

Creation takes an eight-byte opaque handle output, a required NUL-terminated
name, a u32 attribute, signed 32-bit initial and maximum counts, and an options
pointer. This diagnostic profile accepts only FIFO attribute 1 and null options.
Counts must satisfy 0 <= initial <= maximum <= INT_MAX, with maximum positive.
A name must terminate within 256 bytes (an implementation admission limit).
Names are checked but not retained. Handles are table IDs, never host pointers,
and are never reused during a session. Creation writes exactly eight bytes.

Wait and poll acquire one unit. Wait accepts only a null timeout. Signal accepts
positive signed 32-bit counts and rejects an addition above the maximum before
changing count or waking anyone. Pending unit waits receive permits in FIFO
order. A signal loops over actual waiters, never over the numeric signal count.
Delete invalidates the handle and wakes only pending waits; an already granted
permit remains successful. Session cancellation drains the existing move-only
wait tokens through the canonical coordinator.

Every return is a signed 32-bit kernel status, sign-extended in RAX; errno is
untouched. Invalid creation counts, null names and invalid signal counts return
EINVAL, as do nonpositive wait/poll counts. Empty polls return EBUSY, unknown/wrong-kind/deleted handles ESRCH,
output/name memory faults EFAULT, and pending waits interrupted by deletion
EACCES. Output spans are checked before allocation; failed delivery rolls back
the new object. Host failures remain failures, never guest success.

Priority ordering, other attributes/options, non-null timeouts, multi-unit
wait/poll, unterminated names and table-cap exhaustion stop with
UnsupportedProfile. The two public implementations below disagree about whether
a multi-unit waiter can be passed; this profile does not guess. No unsupported
operation is bound to an event or a fake-success replacement.

## Sources and scope

Public primary sources consulted 4 December 2026:

- [OpenOrbis declarations](https://github.com/OpenOrbis/OpenOrbis-PS4-Toolchain/blob/master/include/orbis/libkernel.h) and [types](https://github.com/OpenOrbis/OpenOrbis-PS4-Toolchain/blob/master/include/orbis/_types/kernel.h): argument widths, opaque pointer handle and FIFO/priority attributes.
- [AnyPS5 semaphore behavior](https://github.com/boykopovar/AnyPS5/blob/main/core/libs/prx/libkernel/Semaphore/src/Semaphore.cpp): pointer-sized output, count validation, overflow, poll, wait and deletion results.
- [shadPS4 semaphore behavior](https://github.com/shadps4-emu/shadPS4/blob/main/src/core/libraries/kernel/threads/semaphore.cpp): independent outcome/order reference. Its current internal slot ID is not used as the guest ABI width here.

These open-source behavioral references support the selected diagnostic subset;
they do not prove every target version or provide proprietary SDK authority.
Implementation reuses Neonwake's checked marshaller, wait tables and completion
protocol; no external host-thread implementation is copied.

## Bounds and verification

Semaphores share the existing cap of 4,096 live objects and 64 pending/resolved
waiters. Create, lookup and immediate wait cost O(log N); parking costs
O(log N + log W). Signal/delete cost O(log N + k(log N + log W)) for k affected
waiters, with k <= W <= 64. Persistent space is O(N + W); name staging is bounded
by 256 bytes. No guest memory lease survives a blocked call.

Authored tests cover exact eight-byte outputs and guards, invalid counts and
pointers without leaked objects, stale handles, count exhaustion, overflow with
no partial wakeups, FIFO grants, deletion after a grant, cancellation, untouched
errno and kernel statuses on immediate and delayed paths. The table exercises
1, 8 and 32 waiters with INT_MAX signals. Guest code runs on both canonical
memory backends, plus the contained launcher with an authored manifest.
