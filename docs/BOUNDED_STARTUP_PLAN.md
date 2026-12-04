# Bounded target startup: research and plan (#145)

Research record, 4 December 2026, written before the runtime changes it plans.
The contract that was implemented is [BOUNDED_STARTUP.md](BOUNDED_STARTUP.md).
Target-specific identities, coordinates and counts stay in ignored private
evidence. Public wording is "the target title".

## Starting point

On main `cc79ac10` the real three-input `startup-check` (main plus two
companions, with or without a private provider manifest) completes its worker
protocol and stops at phase `link`, reason `missing-dependency`, with zero guest
instructions. Main already contains every component the startup path needs
except dependency closure:

| Component | Where | State |
| --- | --- | --- |
| Contained Windows worker | `nw_host::worker` (#123) | Job with one active process, kill-on-close, deadline, bounded capture. No memory limit. |
| First-stop evidence | `machine::Failure`, `StartupFailure` (#124) | Error, phase, logical PC, steps and budget of the failed call; initializer prefix retained. |
| Supported lifecycle | `init::Lifecycle`, `run_initialized` (#66, #125) | Dependency post-order initializers, explicit main owner, one shared budget, process exit callbacks. |
| Checked linking | `link_diagnostic_with_services` (#65) | Strict closure: every dependency must be a supplied module or catalog coverage; unresolved symbols refuse. |
| Retained owner | `startup::StartupOwner` (#143, open PR #194) | Admits a linked image into one Machine, pool and dispatcher; runs once; typed cleanup. |
| Service catalog | manifest + `Catalog` (#128-#139) | Implemented providers bind to layout-reserved service entries; a dispatcher already treats a trap-bound import as a recorded `missing-import` stop. |

The real input set needs many console system libraries that are not supplied
and are not implemented. Closing that gap is the L1 milestone and spans many
issues (#128-#141, most still open, several with open PRs). Strict closure is
therefore not reachable in this issue.

## Pull request reconciliation

Heads were refreshed against `origin/main` `cc79ac10` on 4 December 2026 by
ancestry (`git merge-base --is-ancestor`). Nothing was merged, closed or
retargeted.

| Pull requests | State at refresh | Relation to main |
| --- | --- | --- |
| #46, #91-#100, #101-#110, #113-#127 (all listed by #145) | Closed | Every head is an ancestor of main (integrated through #148, #172 and #175). No outstanding delta. The #46 lifetime/exit, #91-#96 graphics, #114/#116/#118-#120/#122 optimization and #117 documentation work is on main; #127 is no longer a separate integration target. |
| #187, #188, #189 (#131, #138, #144 follow-ups) | Open, base main | One commit each; independent of this work. |
| #191 (post-#175 audit fixes) | Open, base main | Independent. |
| #190 (#130 data imports), #192 (#139 support imports), #193 (#135 save data) | Open, base main | Each reduces unresolved requirements. #190 and #192 define conflicting `NWSTART4` records with #194; whichever merges later must renumber. Not needed for the execution path; not composed here. |
| #194 (#143 retained owner) | Open, base main | Required: this branch composes its head `5fa4e0cd` through a merge commit, unchanged. |
| #169, #170, #171 (Joao, drafts) | Open, base main | Cleanup hooks (#133), caller profiles (#140), kernel status/files (#132). #170 is the caller-profile owner the run's explicit diagnostic registers stand in for. |
| #173 -> #177 -> #180 (#136), #174 -> #178 -> #181 -> #184 (#137), #176 -> #182 -> #183/#186, #171 -> #179 -> #185 (#132/#141/#142) | Open drafts, stacked | Each stack's base commit is on main. Service, audio, input, GPU and display providers. Not composed. |

## What stands between the result and executed target instructions

Each gate below is checked in order; any refusal is the run's recorded stop.

1. **Dependency closure.** A missing provider refuses the link before storage
   exists. Without closure no instruction can run.
2. **Unresolved function imports.** Strict binding refuses every unresolved
   requirement. Only `NOTYPE`/`FUNC` requirements can bind to service entries;
   `OBJECT` requirements cannot bind at all.
3. **TLS adapter.** `startup-check` links with no TLS adapter. A run needs the
   static TLS adapter that `StartupOwner` retains.
4. **Admission.** The owner needs a pool window inside a link-time reservation,
   explicit memory headroom for stacks and TLS blocks, code limits, and a
   single code range per executable LOAD (the preview reports this gate).
5. **Lifecycle.** Dependency edges must come from exact module candidates only,
   every module must be reachable from main, and main DT_INIT ownership must be
   selected explicitly. Constructor registers and the process entry's
   arguments are caller-supplied; no console caller profile is proven (#140).
6. **CPU coverage.** The Machine interprets a checked scalar subset. Unsupported
   instructions, unpolled control flow and unproven TCB words are first stops.
7. **Services.** Only implemented, catalog-bound providers run. Everything
   else must stop when it is first used, never return a fabricated result.

## Plan

### A separate, explicitly selected execution command

Add `neonwake startup-run`, distinct from the admission-only `startup-check`.
It takes the same optional provider manifest and inputs and requires the
explicit `--deferred-stops` selection: without it the command refuses before
reading any input. It runs only in the contained worker. `startup-check`, its
record and its exit status stay unchanged, so the open `NWSTART4` record
conflict between PRs is not widened; the run uses its own record version.

### Deferred-stop diagnostic binding policy

A named loader policy, selected only by an explicit stop base in the service
layout. It changes two strict rules and nothing else:

- A dependency whose outcome is `MissingProvider` is accepted as *deferred*
  instead of refusing the link. Ambiguous, other-version and every other
  dependency outcome still refuse.
- A symbol requirement still blocked after strict binding and catalog binding,
  whose preflight outcome is `MissingProvider` or an unresolved weak reference,
  and whose symbol type is `NOTYPE`, `OBJECT` or `FUNC`, binds to its own
  *deferred-stop entry*. Every other blocked row, including TLS symbols, still
  refuses. Each row gets a distinct page-aligned entry in a reserved,
  never-mapped region that must not overlap modules, service entries or any
  declared reservation.

Relocations against a deferred entry are admitted only for the 64-bit
absolute, GLOB_DAT and JUMP_SLOT kinds with a zero addend; anything else
refuses with a typed reason. Weak references bound this way are non-null, so
a guarded call reaches the stop instead of silently skipping it.

At run time a call or jump to a deferred `NOTYPE`/`FUNC` entry is an admitted
import whose dispatcher slot is a trap, so it stops with `missing-import` at
that entry. A data access through a deferred `OBJECT` entry touches unmapped
memory and stops with a guest memory error at the accessing instruction. In
both cases the stop is recorded, never skipped or answered.

This policy never counts as dependency coverage, never qualifies a provider
and never changes `startup-check`. Its counts are reported separately.

### Admission, lifecycle and the run

- Link with the static TLS adapter (FreeBSD amd64 layout, common subset
  profile), the manifest catalog (or an empty one) and a service layout with
  one pool reservation and the deferred-stop base. Diagnostic placements stay
  the existing disjoint 4 GiB slots.
- Admit through `StartupOwner` with explicit code limits, pool slots, stack
  and guard sizes. The deferred `NOTYPE`/`FUNC` entries join the Machine's
  import table after the catalog services; their dispatcher slots are traps.
- Build `InitModule`s from the retained plan: dependency edges only from
  exact module candidates, deferred dependencies excluded (they have no
  module and no initializer). The main DT_INIT owner is an explicit option;
  the default delegates it to the entry, following public emulator leads,
  which are leads only. Constructor registers are an explicit all-zero set.
- The process entry uses the existing FreeBSD amd64 process-entry form with a
  one-element argument vector of a neutral program name and a zero exit
  procedure. A guest call through that zero pointer is a recorded fetch stop.
- File services use an empty kernel namespace: no host file access.
- Run once with explicit limits: a total instruction/transition budget, a
  wall-clock run timeout, the worker's own deadline, logical storage limits and
  a Job memory limit added to the contained worker.

### Reporting

The worker record carries: the gate reached (link, admission, lifecycle,
dispatcher, run), a typed stop reason, whether the first target instruction
retired, completed initializer calls, whether the process entry started,
steps and budget of the failed call, the stop phase and error code, the stop
class (deferred import, deferred data, unsupported instruction, memory fault,
budget, timeout, other), deferred dependency and entry counts, and separate
admission and storage cleanup results. The public JSON keeps the same privacy
rules as `startup-check`: no names, paths, addresses or bytes.

Private coordinates (module ordinal and module-relative offset of the first
instruction and of the stop, and the deferred row's module and symbol index)
are written only to an explicitly named `--evidence` file that the parent
creates and refuses to overwrite. They are never printed.

### Evidence

Authored fixtures (no private input) cover: the policy off by default, deferred
dependencies and rows, refusal of TLS and addend uses, a call reaching a
deferred import stop after real instructions retired, a data read through a
deferred object stopping at the reading instruction, an initializer completing
before the entry stops, budget exhaustion, and command usage/privacy. Then
compiled mutations of the new gates, a 100-process repetition sweep, repeated
cold real runs with unchanged input and executable fingerprints, and an
independent source, cost and unsafe review.

## Differences found during implementation

- A deferred `OBJECT` entry is not an import: a jump to it is refused at the
  jumping instruction (`Range`), and a data access stops at the accessing
  instruction. Only `NOTYPE`/`FUNC` entries become trap imports.
- The trap is a Machine import limit (`with_traps_from`), not only a
  dispatcher slot, so the stop keeps the failed call's execution evidence.
- The real lifecycle refuses a nonempty companion preinit array by default,
  so the existing explicit delegation policy became the opt-in
  `--companion-preinit delegate`.
- The record is 320 bytes: the private stopping-import identity was added so
  a stop can be mapped to an issue without public names.
- #190 was not composed: it conflicts with this work in seven files of the
  same loader paths. Whichever lands later reconciles them.

## Not claimed

Executing target instructions under this policy is a diagnostic, not startup.
Deferred stops are not providers and do not reduce the L1 work. Missing
modules' initializers never run, so their side effects are absent; any use of
their code or data stops. The diagnostic layout, caller registers, argument
block and main ownership are explicit choices, not a proven console profile.
A new refusal is progress, not a launch.
