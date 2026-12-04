# Process exit callbacks in the authored Machine session

Part of #67. The implementation uses the registration and finalization
contract in [Itanium C++ ABI §3.3.6](https://itanium-cxx-abi.github.io/cxx-abi/abi.html#dso-dtor).
Static startup research motivated these abstract services.
An exact console provider binding remains unverified.

## Supported session

An explicitly declared complete service catalog family supplies
`CxaExitRegister(function, context, dso) -> int` and
`CxaExitFinalize(dso) -> void`. The identifiers and signatures remain issuing
catalog data. The dedicated Machine session sets the process main thread.
The callback must refer to admitted executable guest code in that Machine.
The dispatcher gives it the exact opaque 64-bit context word as its first
argument and never reads the context or DSO values.

Registration returns zero after recording a pending entry. The bounded capacity
is 256 pending registrations for one process. A full table returns signed
`-1` with no registration or errno write. Identical registrations have
separate sequence positions. Invalid callback code is a terminal Machine
admission error in this profile. The low-level dispatcher without the owning
Machine refuses these imports.

Finalization with a nonzero DSO selects entries with that DSO. A zero DSO
selects all entries. Each step selects the newest eligible pending registration
and sends a coordinator callback reply. An accepted reply consumes the entry
before guest readmission. The callback runs on the invoking guest thread
using its canonical stack, TLS and suspended continuation. Its scratch RAX
is ignored. Reentrant same-thread finalization and additional registration
can use the same list. A second participant trying to finalize while a
scope is live fails with an unsupported-profile error. A thread cannot
terminate itself nonlocally inside one of these callbacks.

A successful first registration arms the retained root participant's normal
return notification. The authored main entry's actual return then runs all
remaining entries before the session returns the original value or frees
that thread's stack or TLS. Constructor returns do not start process
finalization. The authored main return drops the main thread's key values. Worker thread-key callbacks remain a separate protocol, and
an explicit process finalization call can nest inside them. A guest fault,
callback exhaustion, deadline or cancellation remains terminal. No extra
guest cleanup is executed after such an abnormal stop, and host resource
cleanup still runs through the existing driver.

This profiles a normal return of the contained root's prepared entry. Native
retail CRT exit, standalone `exit` or `_Exit` imports, ordering relative to
guest loader fini lists, dynamic unload, and simultaneous finalization on
multiple guest threads require separate qualification. The provider does not
mark loader finalizers complete or claim the target title reached entry.

## Costs

For R pending registrations and D represented DSO handles, insertion,
reverse selection and removal use O(log(R + 1)) index work and O(R + D)
space. A scope that runs F callbacks performs O((F + 1) log(R + 1)) index
work at the current upper bound R, with no rescans of unrelated DSOs.
The finalization scope stack is preallocated for eight entries. Callback
and epoch bounds include the existing coordinator answer search, canonical
memory transitions and Machine instruction budget. There are no additional
guest mappings, TLS blocks or host callback threads.

## Acceptance

The authored Machine fixtures test actual callback side effects, reverse order,
duplicate registrations, per-DSO and all-DSO selection, nested finalization
that registers another callback, normal process completion, constructor
registration, a worker's nested key cleanup and double-owner rejection.
They also cover guest execution faults, invalid callback addresses and
signed capacity failure. The ordered-work probe uses 1, 8 and 64 accepted
registrations through both checked translated and exact-native canonical
memory backends. Those counts describe work and bytes, not measured title
throughput.

Two further authored fixtures (#133) fix the callback boundary and scope
reentrancy. At callback entry RSP is 8 mod 16 whether the finalizing frame is
16-byte aligned or not, RDI is the registered context, and the suspended
caller's 128-byte red zone and return path are intact afterwards. A DSO-scoped
finalization runs entries of that DSO that its own callbacks add, but leaves an
entry registered for another DSO pending. The normal main return then runs
every remaining entry newest first, including one a callback of that same
scope registers, on the still-live root thread (unchanged TP). These are
authored-implementation checks; they do not identify the console provider.

A catalog test checks both signatures and complete matching-scope ownership.
The PR records exact-head mutation, repeat, independent review and workspace
evidence.
