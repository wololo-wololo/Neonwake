# Linking attribute and weak policy (#129)

This extends the [checked diagnostic linker](CHECKED_LINKING.md) with the
attribute and weak cases demonstrated by the target title's unchanged
three-input diagnostic profile. Research, aggregate observations and decisions
are in [the plan](ATTRIBUTE_WEAK_POLICY_PLAN.md). Nothing here authorizes
execution or proves target-title startup.

## Attribute records

`container::attributes::AttributePlan::check` classifies every retained
dynamic attribute record of a `LinkageReport`. It replaces the earlier blanket
`UninterpretedAttributes` refusal with `linked::Error::Attributes(Refusal)`,
which names the first refused record by module and attribute index.

| Record | Admitted when | Retained kind |
| --- | --- | --- |
| Export-library attribute `0x61000017` | flags (bits 0..15) exactly `0x1`, bits 16..47 zero, ID (bits 48..63) names exactly one newer-family `LibraryExport` of the same module | `ExportLibrary` |
| Import-library attribute `0x61000019` | flags exactly `0x9`, bits 16..47 zero, ID names exactly one newer-family `LibraryImport` of the same module | `ImportLibrary` |

Every other case refuses with a typed reason: any other retained tag (module
attribute `0x61000011`, `DT_SYMBOLIC`, `DT_BIND_NOW`, `DT_FLAGS`, `DT_FLAGS_1`)
is `UnsupportedTag`; nonzero bits 16..47 `ReservedBits`; any other flag value,
including the other direction's value, `UnsupportedFlags`; an ID naming no
library `MissingLibrary`; an ID naming only the other direction
`DirectionConflict`; several same-direction declarations with one ID
`AmbiguousLibrary` (inspection already refuses the authorable cases); a legacy
library `UnsupportedFamily`; a second record for one library `Duplicate`.

Admission relaxes nothing. The diagnostic linker gives no runtime meaning to an
individual flag bit: an import whose provider is missing still refuses, and no
import becomes optional, whatever bit `0x8` may mean on the console. Export
eligibility stays the existing exact-key rule. Admitted records are retained in
`DiagnosticLinkedImage::attributes()` as typed, unexercised obligations. A
library declaration without an attribute record keeps the prior behaviour.

## Weak policy

`BindingPlan::strict_diagnostic` now classifies weak rows instead of refusing all
of them. A weak symbol with default visibility is preemptible; binding it would
need an interposition policy, so it stays refused.

| Row | Result |
| --- | --- |
| Weak definition, protected/hidden/internal visibility | binds to itself |
| Weak definition, default visibility | `Blocked(WeakPolicy)` |
| Reference with a unique exact candidate that is global, or weak and protected | binds to the candidate (strong or weak reference) |
| Reference whose unique exact candidate is weak with default visibility | `Blocked(WeakPolicy)` |
| Weak function reference, no candidate, exact scope proven | `AbsentWeak` |
| Weak reference, no candidate, otherwise | `Blocked(WeakPolicy)`; a catalog may bind it to an implemented service |
| Strong reference, no candidate | `Blocked(Preflight(MissingProvider))` as before |

Absence is proven by `SymbolRequirement::absence_scope`: preflight records the
single supplied module that exports both the exact newer-family module scope
(name and version) and, once, the exact library scope of the reference. That
module's complete checked symbol table then has no exportable definition of the
identity in any version or kind, so the gABI value zero applies. No supplied
scope, a different module or library version, a missing library scope or two
modules exporting the module scope leave absence unproven. A service catalog is
never absence evidence: a catalog that lacks the identity leaves the row refused.
Guest-proven absence is itself a guest authority, so a catalog (or any resolver)
that implements the same identity refuses the link as `services::Error::Conflict`
in `check_guests` and again, defensively, in service binding.

`PatchPlan` writes zero for `AbsentWeak` only through 64-bit (`R_X86_64_64`),
GLOB_DAT and eager JUMP_SLOT relocations with addend zero; a nonzero addend
(which would fabricate a non-null pointer) or any other kind is
`patches::Error::AbsentWeakUse`, and TLS uses stay unresolved. Weak object and
untyped references are not admitted as absent. Guest code reaching a zero
JUMP_SLOT without first testing its GOT entry would fault at address zero; the
observed uses test it.

`patches::check_absent_weak_uses` applies the same admission rule, through one
shared predicate, to every relocation use of an `AbsentWeak` row without building
patches, so it can run while other rows are still unresolved. Inspection admits
only 64-bit, GLOB_DAT and JUMP_SLOT relocations against a function symbol (`NONE`
and `RELATIVE` need symbol zero, and a TLS kind that names a symbol needs a TLS
symbol), so a nonzero addend is
the only inadmissible absent-weak use that reaches it.

`BindingPlan::weak_summary` counts weak rows by result and `services::summarize`
adds `weak_resolver_symbols` and `absent_weak_symbols`, so reports use the link's
own rules. Proven-absent rows are not unresolved.

## Startup record

`startup-check` emits the 160-byte `NWSTART5` record ([STARTUP_ATTEMPT.md](STARTUP_ATTEMPT.md),
[support imports](SUPPORT_IMPORTS.md)) with `attribute_gate`,
`admitted_attribute_records`, `weak_gate`, `weak_bound_records`,
`weak_absent_records` and `weak_blocked_records`, evaluated from the same
classifiers before, and independently of, the dependency gate. The weak gate
reports a strict-plan refusal or an inadmissible absent-weak use as a typed
code instead of zero counts ([acceptance audit](ATTRIBUTE_WEAK_ACCEPTANCE.md)).

## Costs

For D declarations, A attribute records, S symbols and W weak rows without a
candidate: attribute classification is O(D log D + A log D) time and O(D + A)
memory (A, D <= 16,384, charged to the link workspace before use); the scope
index is O(D log D) inside the preflight budget plus O(log D) per weak row; weak
binding, `patches::check_absent_weak_uses` (`O(R)` time for `R` relocation
records and `O(1)` memory), and the weak summary are O(S) + O(R). No pass is
nested over another.

## Validation

Authored fixtures cover each admitted combination, every refusal reason
(including all reserved bits, every single-bit flag change and both directions'
values), the first refusal across modules, admitted attributes on a linkable
image, weak definitions for each binding and visibility, strong and weak
references against global and weak candidates, proven absence (with and without
supplied symbols), unproven scopes (none, other versions, missing library scope,
two module scopes), weak object and untyped references, missing strong symbols,
hidden same-identity definitions, a library scope exported twice, conflicting
guest-absence and catalog authorities, absent-weak patches for each admitted kind and
for nonzero addends (targets prefilled with a nonzero sentinel), the absent-weak
use check agreeing with the link for every admitted kind and addend and refusing
beside an unrelated unresolved row, the addresses written for weak references
bound to global and weak protected candidates and for a module's reference to its
own protected weak definition, catalog binding of an implemented weak reference
(including the entry written) and refusal without one, and the `startup-check`
record including attribute and weak gate reporting, each weak gate code and
strict-plan refusal, while the dependency gate refuses. Compiled mutation and review results are recorded with
the change.

## Not proven

No interposition, symbol versioning, module attributes or flag-bit semantics;
no default-zero weak policy. The target profile's two weak references stay
refused until their provider scopes are supplied or implemented, and the policy
does not establish target-title startup or playability.
