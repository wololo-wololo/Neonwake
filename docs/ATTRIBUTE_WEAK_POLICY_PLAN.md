# Linking attribute and weak policy plan (#129)

Research and decisions for issue #129, recorded 3 December 2026 before code
changes, on top of the #128 dependency-coverage branch (`c1a83910`). Implemented
scope and validation are in [ATTRIBUTE_WEAK_POLICY.md](ATTRIBUTE_WEAK_POLICY.md).
Private per-module evidence stays in ignored local research; only aggregate
counts and generic structure appear here. No guest instruction was executed.

## Starting point

The checked linker ([CHECKED_LINKING.md](CHECKED_LINKING.md)) refused every
retained dynamic attribute record (`UninterpretedAttributes`) and every weak row:
`BindingPlan::strict_diagnostic` blocked any symbol whose binding is weak before
looking at its definition, and `PatchPlan` refuses if any resolution is blocked,
whether or not a relocation uses it. The startup record ([STARTUP_ATTEMPT.md](STARTUP_ATTEMPT.md))
counted raw attribute records and preflight `UnresolvedWeakPolicy` rows only.

## Private observation (aggregate)

The unchanged three-input diagnostic profile of the target title has:

- 69 attribute records, all of two kinds: 66 import-library attributes
  (`0x61000019`) and 3 export-library attributes (`0x61000017`). Each value
  carries the library ID in bits 48..63 and flags in bits 0..15; bits 16..47 are
  zero. Every record names exactly one newer-family library declaration of the
  same direction in the same module, and every such declaration has exactly one
  record. All import records carry flags `0x9`, all export records `0x1`, across
  three separately built modules, including core runtime imports every module
  needs. No module attribute, `DT_SYMBOLIC`, `DT_BIND_NOW`, `DT_FLAGS` or
  `DT_FLAGS_1` record occurs.
- 2 weak undefined function references without any candidate. Each has exactly
  one GLOB_DAT and one eager JUMP_SLOT use, both with addend zero. Their provider
  scopes are not supplied in this profile. The guest code at every RIP-relative
  use tests the GLOB_DAT slot for zero and only then calls through the PLT stub
  that jumps through the JUMP_SLOT: the classic guarded weak-call pattern.
- Hidden weak blockers absent from the old count: 36,057 weak defined symbols
  (all protected visibility, none referenced by a relocation of its own module)
  and 22 strong imports whose unique exact candidate is a weak protected export.
  With all dependencies covered, the old strict policy would still refuse.

## Primary semantics

- [gABI symbol table](https://gabi.xinuos.com/elf/05-symtab.html): weak
  definitions are definitions; an unresolved weak reference has value zero and is
  not an error. Protected, hidden and internal definitions are not preemptible
  outside their component. A unique definition is the definition whether its
  binding is global or weak.
- [gABI dynamic section](https://gabi.xinuos.com/elf/09-dynamic.html) and
  [relocation](https://gabi.xinuos.com/elf/06-reloc.html): `S` is the symbol
  value; GLOB_DAT stores `S`, eager JUMP_SLOT and 64-bit store `S + A`.
- [x86-64 psABI relocation types](https://gitlab.com/x86-psABIs/x86-64-ABI/-/blob/e1ce098331da5dbd66e1ffc74162380bcc213236/x86-64-ABI/object-files.tex#L450-L458)
  do not special-case weak symbols, so an absent one gives `S = 0`.
- [FreeBSD rtld `find_symdef`](https://github.com/freebsd/freebsd-src/blob/ebaa1f1b00d9a112f4ca9cff327aafe8b746a0b3/libexec/rtld-elf/rtld.c#L2140-L2147),
  the upstream lineage of the console loader according to public leads, resolves
  an undefined weak reference without a definition to a zero-valued symbol; strong
  references fail. It honours `DT_SYMBOLIC`, which this policy does not admit.
- C runtime finalizer guards ([GCC crtstuff](https://github.com/gcc-mirror/gcc/blob/8f38977ffd79d05bcf36ed9cddd291fed77acc8b/libgcc/crtstuff.c#L376-L391),
  FreeBSD and LLVM crtbegin) declare the finalizer weak and call it only after a
  non-null test, matching the observed guest pattern. A non-zero stub would make
  the guard pass.
- Console attribute tags, the ID-in-bits-48..63 layout and flag names (export
  `0x1`, import `0x9`, bit `0x8` described as a loose/weak import) come only from
  public research leads: emulators, homebrew toolchains and older handheld SDK
  heritage. Those leads also disagree on flag width and on which newer tag is the
  library export. No public console loader was found to act on the bits. Here the
  checked association data settles the direction (every import-attribute ID is a
  library-import ID). Leads are not proof of the target provider's behaviour, and
  no code was copied from them.

## Decisions

1. **Attributes.** Replace the blanket refusal with a checked classifier. Admit
   only the two demonstrated combinations: export-library flags exactly `0x1` and
   import-library flags exactly `0x9`, with zero bits 16..47, associated to
   exactly one newer-family library declaration of the same direction in the same
   module. Refuse every other tag (module attribute, standard flag tags), flag
   value or bit, reserved bit, orphan ID, ID that only names the other direction,
   ambiguous library declaration, non-newer family and duplicate record.
   Admission relaxes nothing: missing providers, versions and identities keep
   their existing strict refusals, and the image retains typed admitted records
   as unexercised obligations. A declaration without an attribute record keeps the
   existing behaviour.
2. **Weak definitions.** A weak definition with protected, hidden or internal
   visibility binds to itself like a global definition. A default-visibility weak
   definition stays refused (preemption/interposition is unproven, unobserved).
3. **Weak candidates.** A reference whose unique exact candidate is a weak export
   with protected visibility binds to it; the exact module/library/NID identity
   admits no strong alternative. A weak default-visibility candidate stays refused.
   A weak reference with a unique eligible exact candidate binds to it.
4. **Proven-absent weak references.** A weak function reference with no
   candidate resolves to zero only when its exact module and library scope is
   exported by exactly one supplied guest module, so that module's complete
   checked symbol table proves absence. Every use must be GLOB_DAT, eager
   JUMP_SLOT or 64-bit store with addend zero; TLS or nonzero-addend uses refuse.
   A service catalog lacking the identity is not proof of absence and a missing
   provider remains a dependency blocker. A catalog-implemented weak reference may
   bind to the service. Other weak kinds and unproven scopes stay refused.
5. **Reporting.** The startup worker record (new `NWSTART3`) reports the
   attribute gate and a weak breakdown (bound, proven absent, still blocked)
   computed from the same classifiers, independently of the dependency gate.

## Fixture matrix

Authored fixtures cover: each admitted attribute combination, every refusal
above, admitted attributes with otherwise linkable images, global/weak
definitions per visibility, weak/strong references against global/weak
candidates, proven-absent weak references per relocation kind with zero and
nonzero addends, unproven weak references (no scope, ambiguous scope, catalog
lacking or implementing the identity), missing strong symbols, and the startup
record encoding. Compiled mutations must show each refusal is load-bearing.

## Explicitly not done

No default-zero weak policy, no interposition, no symbol versioning or version
ranges, no meaning for import flag bit `0x8` (the console's possible tolerance of
an absent library is not exercised: missing providers still refuse), no module
attributes, and no target-title startup or playability claim.
