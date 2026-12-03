# Main initialization owned by the entry/CRT

Part of #66. `Lifecycle::with_main_owner` adds explicit ownership to the
existing canonical initializer caller. `Lifecycle::new` retains the current
`MainOwner::Loader` behavior.

`MainOwner::EntryOwnsInitFini` delegates main DT_INIT and DT_FINI to the entry
and its CRT. Main is excluded from loader call lists, order, completion and
finalization. The dependency graph, all record tags and all count bounds are
still validated including main. Nonempty main DT_PREINIT_ARRAY, DT_INIT_ARRAY
or DT_FINI_ARRAY rejects with `MainOwnership`, even if every slot is zero.
This bounded policy has no rule for ownership of those arrays. Empty arrays
do not establish a general console initialization profile.

`main_owner()` remains available after initialization/finalization. Lifecycle
states describe loader-owned work only; `Initialized` does not prove that the
main CRT ran. A delegated DT_INIT is not pre-admitted as a loader call. The
CPU validates actual targets when entry code calls them, under the same
canonical execution rules and budget. A failure in a dependency prevents
entry; after entry begins, the existing result reports its failure separately.

Selection is explicit. No OSABI, module name, magic value, or discovered code
pattern automatically chooses this policy. Module initializer arguments remain
caller-supplied. In particular a generic argc/argv/envp constructor signature
must not be imposed on a different module-start convention. Finalizer execution
by a CRT and its teardown callback still need a working guest implementation.

Research precedes the change in [STARTUP_ABI_RESEARCH.md](STARTUP_ABI_RESEARCH.md).
The public FreeBSD rtld ownership split is a semantic precedent; no donor
implementation or private fixture is copied. This change does not establish a
console process-parameter, TCB, callback or complete instruction profile.

Authored model cases cover 1/8/64 modules with exactly M-1 loader initializers
and finalizers, unchanged loader-owned defaults, and graph/record/array rejection.
An authored Machine entry calls its own initializer after its dependency and
returns the independently calculated TLS result. Checked translated and exact
native paths both verify exactly-once main initialization and no entry after a
dependency fault. The delegated main finalizer never appears in the loader list.

The policy adds one O(M) in-place filter, with no additional allocation, to the
existing O(M+E+A) planning cost for modules, dependency edges and array entries.
The ownership tag is constant storage. Call execution and its shared budget are
unchanged. Neither these checks nor parameter-envelope inspection proves title
startup or gameplay.
