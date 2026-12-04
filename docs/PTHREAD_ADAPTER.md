# Pthread mutex adapter

The startup dispatcher provides KernelMutexAttrInit/Destroy/SetType/GetType and
KernelMutexInit/Destroy/Lock/Trylock/Unlock. These are explicit pointer-slot
adapters, separate from the authored handle-valued MutexCreate family. A private
manifest binds exact imports; no identity or compatibility range is inferred.

## Contract and references

An attribute or mutex is an opaque eight-byte guest handle slot. The adapter
keeps bounded state and never exposes a host pointer. Attribute initialization
selects error-checking type 1; types 2, 3 and 4 select recursive, normal and
adaptive/error-checking semantics. Adaptive spinning is omitted as an
optimization only. Attribute destruction clears the slot; mutex destruction
marks it destroyed (2). Static slots 0 and 1 initialize on first locking use. Unlocking either static
value returns EPERM without changing the slot or allocating anything.
Names are optional, checked strings bounded to 256 bytes, and affect no lock
semantics. No priority-protocol, process-shared or robust operation is bound.

Public behavioral references (consulted 4 December 2026):
- [FreeBSD 11 mutex attributes](https://github.com/freebsd/freebsd-src/blob/releng/11.0/lib/libthr/thread/thr_mutexattr.c)
- [shadPS4 mutex contract and import registrations](https://github.com/shadps4-emu/shadPS4/blob/main/src/core/libraries/kernel/threads/mutex.cpp)
- [shadPS4 type definitions](https://github.com/shadps4-emu/shadPS4/blob/main/src/core/libraries/kernel/threads/pthread.h)

These are references for the chosen diagnostic profile, not console ABI proof.
The implementation uses Neonwake's existing checked memory and wait engine;
no external host-thread or host-pointer implementation is copied.

## Failure and lifetime rules

The KernelMutex calls use a signed 32-bit kernel status.
PosixMutexLock/Unlock share the same pointer-slot state but return a positive
FreeBSD error number directly, including delayed wait completion; they never
write errno. Null object slots and unknown or
stale handles return EINVAL; inaccessible memory returns EFAULT. Invalid type
updates preserve state. Attributes have a 1,024-live-object cap (ENOMEM).
Mutexes have an independent 1,024-entry adapter cap as well as the existing
wait-table object cap, even when authored APIs close backing handles. Monotonic handles are never
reused. An output is checked before allocation or mutation. Destroying a held
mutex returns EBUSY and preserves it. A recursive mutex releases ownership only
on its last unlock; depths above INT_MAX return EAGAIN. Normal self-lock blocks
(or a trylock reports EBUSY), whereas error-checking self-lock reports EDEADLK.
Waiters receive FIFO ownership through the existing canonical wait table.
The shared engine marks owner death unrecoverable. POSIX wait completion returns
ENOTRECOVERABLE (95); the kernel adapter stops because its corresponding SCE
status is unqualified. Robust recovery is not implemented.

## Costs and evidence

Attributes and adapter handles use bounded BTreeMaps: O(log A) lookup/update
for A <= 1,024 live attributes and O(log M) for M <= 1,024 adapter entries. Live backing objects are
separately bounded by the wait-table cap. Storage is O(A + M); each guest slot copy is eight bytes. Existing
wait/unlock costs remain O(log N + log W), with constant-time recursion tracking.
No host waiting occurs inside guest memory access.

Authored dispatcher tests cover defaults, type changes, destroy/stale handles,
invalid pointers, recursive lifetime and static initialization. Wait-table tests
cover final-unlock handoff, non-owner refusal, normal self-lock polling and
recursion overflow. Authored guest code repeats the contract through the
checked Machine on both canonical backends and through `startup-run`, from
the guest registers it leaves (#215). Real-input details stay in ignored local evidence.

## Condition broadcast subset

PosixCondBroadcast checks an eight-byte guest slot and lazily initializes a
static zero slot with an opaque handle. Known handles return success because
this profile admits no condition-wait service. Destroyed sentinel 1 and unknown
handles return EINVAL; inaccessible slots return EFAULT. The independent set
has a 1,024-object cap (ENOMEM), O(log C) lookup and O(C) storage. Errno is
unchanged. This is not a substitute for wait support: adding waits requires
atomic mutex release/parking and reacquisition before their completion.
The static/destroyed slot convention is researched from shadPS4's public
[condition adapter](https://github.com/shadps4-emu/shadPS4/blob/main/src/core/libraries/kernel/threads/condvar.cpp);
its implementation is not copied.
