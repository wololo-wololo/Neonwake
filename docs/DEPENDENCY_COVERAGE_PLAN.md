# Runtime dependency coverage plan (#128)

Research and plan recorded on 3 December 2026 before implementation, based on
the bounded startup integration at `b7c54c7d` (PR #127). Exact target identities,
names, versions and symbol identifiers stay in the ignored private matrix.

## Observed gate

The bounded `startup-check` attempt on the admitted three-input profile stops at
`link/missing-dependency` before storage allocation or guest execution. The
dependency gate in `SparseProcessPlan::link_adapters_with` accepts a declaration
only when the supplied set has exactly one provider, or when the outcome is
`MissingProvider` and the service resolver `supplies` it.

`Catalog::supplies` admits only newer-namespace `ModuleImport` declarations whose
exact module name and version appear in an explicit coverage manifest. ELF
`DT_NEEDED` declarations can therefore only be satisfied by a supplied module's
`DT_SONAME`. The real profile has unresolved declarations in both namespaces, so
no catalog can currently clear the gate even for a fully implemented family.

The private matrix (aggregate only here) reproduces the 123 records exactly with
the real reader: 62 `DT_NEEDED` and 61 console module-import occurrences, covering
54 distinct ELF names and 53 distinct module/version pairs. Only exact-candidate
and missing-provider outcomes occur. Behind them are 758 unresolved undefined
symbol requirements (753 functions, 5 data objects, 2 of them weak-policy rows),
694 distinct identities in 50 module scopes. The existing catalog matches none.

In every inspected input the `DT_NEEDED` entries and module imports pair
one-to-one by position and adjacent string-table placement. That is a strong
structural lead, not a documented format contract, so the plan below still
requires an explicit association per entry. One supplied companion declares no
`DT_SONAME`: its module import resolves to that companion while the matching
`DT_NEEDED` stays missing. A fourth inventoried input is refused by the container
reader; nothing in the readable inputs names it, and its requiredness is unknown.

Two further facts shape the design:

- No production catalog exists. Every registry and coverage table in the tree
  is an authored fixture. Real provider identities are private evidence and
  must not be committed, so the target catalog has to be supplied as a private,
  strictly parsed manifest rather than compiled in.
- `check_guests` refuses a symbol that both a supplied guest and the catalog
  claim, but nothing refuses a *dependency* that both claim. Catalog coverage of
  a module or SONAME that a supplied guest also provides would be ignored
  silently, because the guest's exact candidate wins before `supplies` runs.

## Contract

1. **Independent namespaces.** Console module coverage stays exact
   module name plus raw version. ELF coverage is a separate explicit list of
   exact SONAME byte strings. Neither is derived from the other, from a suffix,
   from a filename or from a matching symbol. A same-looking name in the other
   namespace never satisfies a declaration.
2. **Explicit association.** Each ELF coverage entry names the console module
   coverages it stands for. Every named coverage must itself be declared, and
   so must have at least one implemented provider in that exact scope. An ELF
   entry with no association, a missing associated module or a duplicate
   SONAME refuses catalog construction. Whether a SONAME stands for a module is
   recorded per entry with its evidence in the private manifest; the public
   code checks consistency, it does not infer the relation.
3. **No mixed claims.** Catalog coverage of any dependency declaration that the
   supplied guest set also provides (exact, ambiguous or other-version) refuses
   with a conflict before any storage is created, as symbols already do.
4. **Unchanged failure order.** Wrong versions, ambiguity, conflicts, partial
   service families and unsupported identity families still refuse. Coverage
   admits only the declaration; every imported symbol must still bind to an
   implemented, signature-exact provider or a unique guest definition.
5. **Supplied modules without a SONAME.** A manifest entry may state that one
   exact `DT_NEEDED` string is satisfied by the supplied guest module that
   exports one exact console module identity. It applies only when exactly one
   supplied module exports that identity, that module declares no `DT_SONAME`,
   and the declaring importer's own module import of that identity resolves to
   the same module. Any other case refuses. Filenames and original-filename
   records are never consulted.
6. **Private manifest.** A bounded, line-oriented text manifest declares
   service bindings, module coverage and ELF coverage. Parsing is strict:
   unknown directives, unknown service names, malformed identities, oversized
   names or counts, and duplicate entries refuse. The manifest never contains
   behavior; it selects existing implemented services by name.
7. **Reproducible reporting.** `startup-check --providers <manifest>` builds the
   catalog in the contained worker, links with it and reports aggregate counts
   only: missing dependency declarations after coverage, unresolved undefined
   symbol requirements after guest and catalog lookup, raw attributes and
   unresolved weak records. Running it with manifests that add one family at a
   time gives the per-family unresolved trend without publishing identities.

## Costs

Catalog construction stays O(P log P + C log P) for P providers and C coverage
entries, plus O(E log E + E·A log C) for E ELF entries with A associations
each, bounded by the existing 4,096 provider/coverage limits. `supplies` is one
binary search. The conflict check is one pass over dependency requirements with
a binary search each. Manifest parsing is linear in manifest bytes with a
separate byte and entry cap checked before allocation.

## Limits retained

- This does not qualify any provider family. Binding a real identity to an
  existing service still needs the family's ABI evidence (#130-#141).
- The full #128 acceptance, a successful strict diagnostic link for the selected
  profile, depends on those families and on #129's attribute and weak policy.
- The fourth inventoried input's requiredness stays an explicit open question
  until evidence resolves it.
