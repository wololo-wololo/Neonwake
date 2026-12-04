# Attribute and weak policy acceptance (#129)

Audit and plan recorded 4 December 2026, before code changes, for the two
acceptance items of issue #129. The policy itself is described in
[ATTRIBUTE_WEAK_POLICY.md](ATTRIBUTE_WEAK_POLICY.md) and its research in
[the plan](ATTRIBUTE_WEAK_POLICY_PLAN.md). This branch starts from the open
audit-fix pull request #191 (`97eedaad`), because that pull request already
changes the two files this work touches (`startup/windows.rs` and the weak test
module). Nothing here executes guest code or claims target-title startup.

## Audit of the acceptance items

Code examined: `container::attributes`, `container::binding`,
`container::patches`, `sparse::linked` (link order), `sparse::linked::services`
(`summarize`), the `nw-exec` catalog guest check, `startup/windows.rs`, and the
fixtures in `attributes.rs`, `sparse/linked/weak.rs`, `catalog/coverage.rs` and
`neonwake/tests/startup.rs`.

### Item 1: fixtures

| Clause | Status before this change | Evidence |
| --- | --- | --- |
| Every admitted attribute combination | Covered | import `0x9` and export `0x1` alone and together, several libraries in one module, admitted records on a linkable image (`attributes.rs`, `weak.rs`) |
| Every admitted weak combination | Covered for resolutions | weak definitions for every binding/visibility, strong and weak references against global, weak protected and weak default candidates, proven absence (`weak.rs`) |
| Conflicting authorities | Covered | attribute direction conflict, duplicate record, ambiguous library (inspection refusal); guest-proven absence beside an implementing resolver (`weak.rs`) and beside the real catalog (`coverage.rs`); catalog binding of an unproven weak reference never proves absence |
| Unknown bits | Covered | every reserved bit 16..47 in both directions, every single flag bit, zero, `0x1f`, `0xffff`, other direction's value, unknown tags, orphan IDs |
| Missing strong symbols | Covered | a strong reference in a proven scope stays `MissingProvider`, a hidden definition is not absence evidence, unresolved strong references refuse the patch plan |
| Weak relocation results: absent weak | Covered by #191 | targets prefilled with a sentinel read zero after linking for 64-bit, GLOB_DAT and JUMP_SLOT; nonzero addends refuse |
| Weak relocation results: other uses of an absent weak | **Gap (narrowed during implementation)** | inspection admits only kinds 0, 1, 6, 7, 8 and 16..18; `NONE` and `RELATIVE` need symbol zero and TLS kinds a TLS symbol, so a function symbol can only be used by 64-bit, GLOB_DAT or JUMP_SLOT. The reachable refused use is a nonzero addend, covered for each kind; the gap is that this check runs only inside the patch plan |
| Weak relocation results: bound weak rows | **Gap** | resolutions are checked, but no fixture reads the value written for a weak reference bound to its candidate, or for a reference to a non-preemptible weak definition |

### Item 2: independent reporting of the unchanged-profile attempt

| Clause | Status before this change | Evidence |
| --- | --- | --- |
| Attribute gate reported independently of dependency coverage | Met | `attribute_gate` is evaluated before the link and keeps its typed code while the dependency gate refuses; integration test covers both |
| Weak gate reported independently of dependency coverage | **Gap** | `startup-check` evaluates `BindingPlan::strict_diagnostic` with `if let Ok(..)`; when it errs (`Limit`, `Allocation`) the weak counts stay zero, so a refused weak classification reads like "no weak rows" |
| Weak relocation admission reported independently | **Gap** | proven-absent rows are counted as `weak_absent_records`, but whether their relocation uses are admissible (`AbsentWeakUse`) is only checked by the patch plan, which runs after the dependency gate. With a dependency missing, an inadmissible use is reported as absent and never as refused |
| Absent count consistency | **Gap** | `weak_absent_records` comes from `services::summarize`; the strict plan's own absent count is never compared with it |
| Conflicting catalog authority | Met | the catalog's guest check runs before the dependency gate and refuses the link (`Services`) |
| No blanket masking | Met | every attribute record is classified individually; refusal names the first record |
| No default-zero weak policy | Met | zero only for a function whose exact scope one supplied module proves absent; object, untyped and unproven rows stay refused |
| No speculative interposition | Met | default-visibility weak definitions and candidates stay refused |
| Repeat the unchanged-profile attempt | To repeat | run privately on this branch; results stay in ignored `local/` |

## Plan

1. `patches::check_absent_weak_uses(&BindingPlan) -> Result<usize, Error>`:
   one pass over relocations, no allocation, counting absent-weak uses and
   refusing the first inadmissible one with `AbsentWeakUse`. One predicate,
   shared with `PatchPlan`, decides admission (64-bit, GLOB_DAT or JUMP_SLOT,
   addend zero), so the gate and the link cannot drift. TLS kinds and every
   other kind refuse in the gate; the link keeps refusing them with its existing
   errors (`UnresolvedSymbol`, `TlsRequired` or `AbsentWeakUse`).
2. `startup-check` gets a typed weak gate, encoded in the previously reserved
   byte 15 of the unchanged 112-byte `NWSTART3` record and printed as
   `weak_gate`:
   `not-evaluated` (0), `classified` (1), `weak-binding-limit` (2),
   `weak-binding-allocation` (3), `absent-weak-use` (4). A binding refusal leaves
   the bound and blocked counts at zero and is now visible as a refusal; an
   absent-weak-use refusal keeps the classification counts. Decoding refuses
   inconsistent combinations (bound or blocked counts with a binding refusal or
   without evaluation, an absent-weak-use refusal with no absent rows). The
   worker refuses with `linkage-invariant` when the strict plan's absent count
   differs from the summary's.
   Byte 15 is used because the open pull requests #190 and #194 take bytes 12
   and 13 and move to `NWSTART4`; this keeps the record size and version
   unchanged and avoids widening that conflict. The record only passes from the
   worker to its own parent process, which is the same executable.
3. The weak gate is computed by a function that takes the strict plan's result,
   so tests can supply each refusal; a test fails if a refusal is reported as
   zero or as `classified`.
4. Fixtures: the absent-weak use check agrees with the link for every admitted
   kind and addend, and refuses beside an unrelated unresolved row that stops
   the patch plan first, and finds a companion module's uses through its own
   symbol offset (other kinds cannot reach it; see the table); written values
   for a weak reference bound to a protected weak or global candidate and for a
   reference to a protected weak definition of the same module, and the
   service entry written for a catalog-bound weak reference; an
   integration test where a dependency is missing and an absent weak use is
   inadmissible, reported as `absent-weak-use` while the reason stays
   `missing-dependency`.
5. Repeat the private three-input `startup-check` with and without the
   existing private manifests and record only aggregate results locally.

Costs: the new check is O(R) for R relocation records, no allocation, after the
existing O(S) strict plan. The record size is unchanged.

## Not covered

Console meaning of individual attribute flag bits, interposition, symbol
versioning and module attributes stay unproven and refused. `Limit` from the
strict plan is not reachable through `startup-check` today (preflight already
enforces the same symbol limit); it is still reported rather than hidden.

## Result

Implemented as planned. The previously silent case is now a typed gate: a
strict-plan refusal is `weak-binding-limit` or `weak-binding-allocation`, and an
inadmissible absent-weak use is `absent-weak-use` while the dependency gate still
refuses. Validation and the private repeat of the unchanged-profile attempt are
recorded with the pull request; private details stay in ignored `local/`.
