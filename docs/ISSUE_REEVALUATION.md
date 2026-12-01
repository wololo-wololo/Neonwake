# Reevaluation of the existing issues

## Primary goal and playability update — 1 December 2026

All 21 implementation issues serve one goal: make the target title playable on
Windows x86-64 PCs through a Rust-based PS5 translation layer. The
[playability contract](PLAYABILITY.md) strengthens NW-15 with actual interactive
gameplay, progression, save/relaunch/load, fidelity, cold/warm frame pacing, input
latency and endurance gates. Missing evidence blocks the playable claim. NW-15 owns
the service/blocker inventory and integrated acceptance; each foundation issue
identifies the gameplay outcome it enables. Promote measured performance blockers
when they prevent acceptance. General-purpose compatibility remains outside scope.

The mapping below records the Rust reset reevaluation; its historical observations
are not evidence that the new playability gates have passed.

Reviewed all 16 live issues (overview plus NW-01 through NW-15) on 1 December 2026.
They were open when inspected. Preserve existing issue numbers, assignments and
discussion history; rewrite scope and dependencies. No suspected reference defect
is promoted to a proven target-title bug. Six missing foundation tasks are added.

The previous plan reused the memory tracker, renderer, compiler and RT machinery.
That instruction is superseded by a fresh Rust implementation. Preserve the completed
source import as historical work; its uncompleted C++ checks are not retroactively passed.

| Work item | Disposition | Acceptance prerequisites |
| --- | --- | --- |
| [NW-01 #2](https://github.com/wololo-wololo/Neonwake/issues/2) | Rewrite: imported source is completed historical work; the active baseline is Rust. | None |
| [NW-02 #3](https://github.com/wololo-wololo/Neonwake/issues/3) | Rewrite as the shared Rust harness; retain strict correctness requirements. | NW-01 |
| [NW-03 #4](https://github.com/wololo-wololo/Neonwake/issues/4) | Retain correctness objective; replace C++ patch scope with Rust backing implementation. | NW-02, NW-17, NW-19, NW-21 |
| [NW-04 #5](https://github.com/wololo-wololo/Neonwake/issues/5) | Rewrite as mandatory Rust ownership work; historical alias defect remains unconfirmed. | NW-02, NW-03 |
| [NW-05 #6](https://github.com/wololo-wololo/Neonwake/issues/6) | Retain as a Rust representation and publication gate. | NW-03, NW-04, NW-19, NW-21 |
| [NW-06 #7](https://github.com/wololo-wololo/Neonwake/issues/7) | Reword and defer behind the compiler foundation; do not assume an observed title failure. | NW-02, NW-03, NW-20 |
| [NW-07 #8](https://github.com/wololo-wololo/Neonwake/issues/8) | Retain P0 semantics; implement and validate in the Rust compiler/backend. | NW-02, NW-19, NW-20 |
| [NW-08 #9](https://github.com/wololo-wololo/Neonwake/issues/9) | Retain conditional investigation; move to Rust materialization/lowering. | NW-02, NW-04, NW-05, NW-20 |
| [NW-09 #10](https://github.com/wololo-wololo/Neonwake/issues/10) | Retain as Rust implementation/validation; withdraw any assumption that reference BC support is absent. | NW-03, NW-04, NW-05, NW-20 |
| [NW-10 #11](https://github.com/wololo-wololo/Neonwake/issues/11) | Expand from measuring inherited RT to implementing and validating Rust RT. | NW-02, NW-03, NW-04, NW-05, NW-20, NW-21 |
| [NW-11 #12](https://github.com/wololo-wololo/Neonwake/issues/12) | Retain conditional extension; use Rust evidence instead of inherited format assumptions. | NW-10 |
| [NW-12 #13](https://github.com/wololo-wololo/Neonwake/issues/13) | Retain measured optimization; remove VMA and old collector implementation prescriptions. | NW-03, NW-04, NW-05, NW-10, NW-19, NW-21 |
| [NW-13 #14](https://github.com/wololo-wololo/Neonwake/issues/14) | Retain but defer until Rust RT correctness and profiling exist. | NW-04, NW-10, NW-11 |
| [NW-14 #15](https://github.com/wololo-wololo/Neonwake/issues/15) | Retain measured optimization; migrate to Rust caches and job ownership. | NW-06, NW-07, NW-08, NW-19, NW-20 |
| [NW-15 #16](https://github.com/wololo-wololo/Neonwake/issues/16) | Expand final gate to include the new Rust loader/runtime; retain strict fidelity criteria. | NW-05, NW-06, NW-07, NW-08, NW-09, NW-10, NW-11, NW-16, NW-17, NW-18, NW-19, NW-20, NW-21 |
| [NW-16 #17](https://github.com/wololo-wololo/Neonwake/issues/17) | New prerequisite: replaces loader reuse in the previous plan. | NW-01, NW-02, NW-17 |
| [NW-17 #18](https://github.com/wololo-wololo/Neonwake/issues/18) | New prerequisite: canonical memory and kernel foundation for the full Rust rewrite. | NW-01, NW-02 |
| [NW-18 #19](https://github.com/wololo-wololo/Neonwake/issues/19) | New prerequisite: Rust command front end and queue semantics. | NW-02, NW-17 |
| [NW-19 #20](https://github.com/wololo-wololo/Neonwake/issues/20) | New prerequisite: Rust backend, replacing inherited Vulkan reuse. | NW-01, NW-02 |
| [NW-20 #21](https://github.com/wololo-wololo/Neonwake/issues/21) | New prerequisite: Rust shader compiler before advanced shader/RT fixes. | NW-01, NW-02, NW-19 |
| [NW-21 #22](https://github.com/wololo-wololo/Neonwake/issues/22) | New prerequisite: synchronization and lifetime cannot be inferred from Rust ownership. | NW-02, NW-17, NW-19 |

## Changes to sequencing

The GPU-selected-call task is P1 until demonstrated as the next execution blocker;
the old title-specific wording had no supplied replay evidence. Wave semantics stay
P0 because they shape the compiler/backend contract. Narrow atomics, extra texture
formats and RT extensions remain conditional on evidence. Optimizations start at P2
and are promoted when measurements show they block the playability contract.

NW-01 now validates Rust reproducibility. NW-02 supplies the independent harness.
NW-17 is the CPU memory/kernel contract; NW-03/04 extend it to GPU residency/coherence.
NW-19 brings up host-authored Vulkan workloads; NW-20 proves guest shader translation.
NW-18 and NW-21 separately cover guest queues and host synchronization/lifetime.
NW-15 includes loader/kernel integration, required title services and every gate in
the playability contract. Its completion cannot be inferred from boot or scene replay.

The archived C++ test names are references, not runnable Rust acceptance commands.
New tests must establish the same properties in the new runtime. Conditional issues
may close as not required with evidence; required Rust foundations cannot close on
the strength of historical C++ tests. Nothing is closed as implemented by this planning change.
