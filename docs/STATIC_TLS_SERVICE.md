# Canonical static TLS address service

`Service::StaticTlsGetAddr` supplies the bounded static part of the amd64
`__tls_get_addr` contract to prepared canonical Machine sessions. The caller
must explicitly register its exact module/library/version/NID identity; there
are no built-in console bindings. It is a singleton catalog family and can be
linked without claiming the unrelated thread-service family is complete.

## Research and implemented contract

The primary reference is FreeBSD commit
`860f88a7be61798289bbb62fe80a243186c3c324`: its amd64
[`tls_index`](https://github.com/freebsd/freebsd-src/blob/860f88a7be61798289bbb62fe80a243186c3c324/libexec/rtld-elf/amd64/rtld_machdep.h#L80-L85)
is the module/offset word pair, and
[`__tls_get_addr`](https://github.com/freebsd/freebsd-src/blob/860f88a7be61798289bbb62fe80a243186c3c324/libexec/rtld-elf/amd64/reloc.c#L638-L640)
selects the calling thread. These are source references with BSD notices;
this implementation uses Neonwake's existing plan, memory and thread ownership,
without adapting the reference resolver code. The reference's lazy allocation
and DTV generation machinery are outside this profile.

RDI points to exactly 16 readable guest bytes: a little-endian u64 module index
followed by a little-endian u64 offset. The existing sealed argument marshaller
checks and copies the whole pair from canonical guest memory. Unaligned and
adjacent-mapping inputs are accepted when all bytes are readable. The result
in RAX is a guest address, never a host TLS pointer:

```
current thread TP - current plan module TP offset + requested byte offset
```

The module index is the current immutable `StaticTlsPlan`'s 1-based index, as
used by its DTPMOD relocation values. Offset must be strictly less than that
module's memory size. Initialized bytes and zero-fill both belong to that
extent; padding, the TCB, the DTV and errno do not. Empty modules, one-past
addresses and modules added after the plan was built are unsupported.

The session driver binds resolver authority from the actual `GuestThread`
after attachment/adoption and before root or child execution. The participant's
issuing coordinator must match the dispatcher owner; equal slot numbers or
equal Memory do not establish session identity. Constructors
share the root's authority. Each existing thread record retains the pool and
a read-only identity: slot, globally unique start token and plan generation.
Every query rechecks these against the live pool. Only `GuestThread` owns the
slot; retaining resolver authority cannot prevent exit or authorize slot reuse.
The existing handle-keyed exit removes the authority with the thread record,
including when a participant slot was reused before an old exit arrived.

No guest DTV word is read by this profile. Guest modifications of DTV contents
cannot redirect it. No TLS template is copied and no module is allocated during
a query. Ordinary guest loads/stores through the returned VA continue to use
the canonical backing and version/ownership rules. The query itself writes no
guest bytes.

## Failures and limits

| Condition | Terminal execution result |
| --- | --- |
| Null, unreadable, truncated or wrapping pair | `UnsupportedProfile` |
| Zero/unknown module or stale plan generation | `Tls(StaleModule)` |
| Offset outside a nonempty module | `Tls(AddressRange)` |
| Exited, foreign or reused pool slot | `Tls(StaleThread)` |
| Attached low-level participant without resolver authority | `UnsupportedProfile` |
| Canonical copy/ownership failure | Original execution error |

These are containment failures, with no fabricated pointer, guest errno or
successful return. The driver aborts and prevents guest continuation. The
low-level `Dispatcher::attach` API alone supplies no resolver authority.

This does not establish a console TCB/DTV layout, dynamic TLS, a verified
console service identity, or target-title startup. Direct guest access to
TCB/DTV words other than the self word stops with `tls-unproven-tcb-word`
until the layout is separately evidenced; see
[TCB admission](TLS_LIFECYCLE.md#initial-thread-tcb-admission-140). No title
was executed.

## Costs and authored checks

Per call: one 16-byte input staging allocation through the existing marshaller,
O(log M + k log k) canonical range work over M mappings and k crossed
mappings (k <= 16 for this pair), including inherited piece sorting/dedup,
O(log T) thread-record lookup, one pool mutex, and O(1) checked slot/module
lookup and arithmetic. T is bounded by the existing participant/thread limits;
there are at most 256 static modules. Retained authority is O(T), with one Arc
clone per admission and no additional identity map. No TLS/backing allocation
or byte write occurs in the query.

Authored tests use 1, 8 and 64 modules and calls, independently computed addresses
and values, unchanged memory allocation statistics and canonical bytes, strict
extent boundaries, stale/foreign/reused identities, corrupted DTV data, exact
catalog identity/signature, constructor calls, and actual created-thread
isolation/join results. Machine calls run with both checked translated memory
and exact native aliases. Invalid inputs must leave a continuation marker
untouched. These counts establish bounded work, not runtime throughput.

Validation evidence is recorded after the full checks and independent review.
