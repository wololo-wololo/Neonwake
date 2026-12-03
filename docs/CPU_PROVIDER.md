# Canonical CPU coordinator provider (#64)

**Continuation, 3 December 2026:** [NATIVE_EXECUTION.md](NATIVE_EXECUTION.md)
describes the implemented exact-native pointer provider and canonical scalar
guest-stack executor. The checked-only statements below describe the earlier
86a3c217 acceptance baseline, not the current complete API.

This continues [the checked epoch primitive](CPU_EPOCHS.md) and follows the
[recorded integration plan](CPU_PROVIDER_PLAN.md). It implements checked CPU
ownership, service handoff, restricted topology refreeze and an actual Vulkan
publication boundary. It does not expose native guest pointers or implement a
general canonical guest stack. The complete native/target-fit gates in #64 stay
open; authored evidence is not target-title execution.

## Checked CPU and service access

`CheckedCanonicalPort` implements the existing `MemoryPort` in `nw-exec`, over
`Memory::begin_cpu_epoch`. `PortKind::CheckedCanonical` identifies canonical
ownership/copy evidence on the explicitly selected Model or Host storage; it
does not assert native placement. `ExactNative` rejects before freezing.

CPU admission groups every accessible mapping by backing identity, reserving
writable backings exclusively and readonly ones shared. It preflights all
conflicts and version capacity before taking ownership. Every alias retains
its own extent, offset and permissions. CPU copies fit one mapping; unsupported
cross-mapping instructions are not split into non-atomic operations. Code read
pins still exclude writers to their backing. `claim_stack_frame` uses canonical
backing offsets, including high guest addresses, for the existing 16-byte
import-frame claim; it is not a native stack capability.

The coordinator's quiesced capability seals each potentially writable backing
once, including unchanged backings. Checked copies have no escaping pointers.
A failed checked seal closes memory before releasing ownership; this is not the
native quarantine rule for potentially running pointer users. Unsealed drop is
terminal. Shared closure now wakes all waiters even when earlier metadata is
poisoned; ordinary access and shutdown retirement still report poison.

Services run only after sealing, using existing complete-range checked copies.
`MappingSnapshot::check_access` shares their coverage/permission rules with the
model port. The frozen table continues to pin holes and permissions. Service
writes publish through existing memory APIs. `Sealed::versions` is explicitly
historical CPU-seal evidence; later services/GPU writes can supersede it.

Thread TLS loads now read canonical bytes on every admitted load. Another
participant can write a TLS alias inside the same CPU epoch, so clearing a
value cache only at imports/polls was insufficient. Callback/exit behavior from
accepted main is preserved. Earlier cached-TLS timings do not characterize this
implementation; no throughput claim is made.

## Topology refreeze

`Coordinator<CheckedCanonicalPort>::refreeze` requires a sealed epoch with no
running, parked, blocked or reserved participant. This prevents invalidation of
live logical stack/TLS/return-frame addresses. It closes entry, releases its
table pin, runs the edit outside the coordinator mutex, and freezes a fresh
space/epoch identity. External table/code pins remain enforced. The callback
must not wait for guest progress. A failed edit, failed refreeze or panic closes
the session; partial changes never silently resume using an old capability.
Supporting topology changes while frames remain live is a separate extension.

## Actual GPU handoff

Enable `nw-exec/gpu` to use `Coordinator::begin_gpu` and `GpuPhase`. This optional
bridge uses the existing `nw-vulkan::schedule::Scheduler`; memory has no reverse
dependency on execution or Vulkan. CI checks the feature on Windows and Linux.

The move-only phase retains the CPU seal and exclusively borrows the scheduler.
It checks canonical Memory identity and a freshly healthy/drained scheduler
before entry. GPU inputs come from current canonical bytes after any services.
Submissions use the existing bounded authored operation API, with at most 1024
tokens per phase. It admits neither presentation nor waits requiring parked CPU
progress. Driver calls/polling hold no coordinator mutex.

`finish` requires a fresh successful poll, every required token published and
no pending batch. Poll includes readback/publication and retirement. An old
`CpuVisible` token alone cannot authorize readmission after later pending work,
device failure, publication failure or retirement failure. Pending retains the
phase for an explicit later poll. Success returns the seal for services or fresh
CPU admission. Scheduler `finish` is reserved for terminal shutdown. Dropping an
unfinished phase closes the CPU/memory session; unobserved work stays quarantined
by the scheduler rather than being marked complete. A finished phase cannot be
reused. Presentation retirement remains outside this operation subset.

## Non-executing native page plan

`NativePagePlan` retains a mapping snapshot and scans ordered mappings into
complete page runs. Adjacent segments combine only when backing identity,
contiguous canonical offset and protection agree. Partial pages, holes, mixed
permissions/backings and offset misalignment reject without widening access.
Inaccessible mappings remain holes. Page size is explicit and validated.

This proves page decomposition only. It does not reserve a host address, detect
OS collisions, replace placeholders, grant executable access, create a native
pointer, establish phase protections or prove target-layout compatibility.
Those obligations remain before native execution. The planner intentionally
does not enumerate all pages or duplicate the canonical address tree.

## Costs and validation

For M mappings/B accessible backings, checked admission is O(M log M + B),
metadata O(M+B), a CPU copy O(log M + bytes), sealing O(B). M is capped at 4096
before collecting ownership. Service validation is O(log M + K) for K crossed
mappings; copying retains the existing reservation/copy costs. Refreeze costs
O(P + M) plus the callback, P <= 64. Native planning is O(M) time/metadata.
GPU phase bookkeeping is bounded O(T), T <= 1024; fresh readiness adds token
checks to the existing completed-work publication/retirement cost. Closure scans
all allocated backings. No allocation size is described as physical residency.

Deterministic growth checks cover 1/8/64 aliases and three working-set sizes.
The actual GPU oracle covers 32/256/4096-byte outputs, overlapping aliases,
post-seal service writes, exact bytes/versions, unchanged guards and a second
phase without terminal shutdown. Separate fault tests cover old-token reuse,
pending work, foreign memory/tokens, device/publication/retirement failure,
uncertain work on drop, poisoned waiters and stale/forbidden CPU access.

Validation commands use Rust 1.98.1. Exact revisions/results are recorded in the
PR and ignored local evidence. No private input or target-title execution is
part of these tests. Native pointer lifetimes/all-alias protections, arbitrary
guest stack/data operands, cross-page partial-fault/atomic semantics and the
full target-fit assessment remain unverified.

### Acceptance at source 86a3c217

Windows debug/release each pass 894 workspace tests (59 SDK/hardware/benchmark
cases excluded by default). Explicit Vulkan/replay suites pass 121 each and the
two new hardware handoff cases pass in both modes. Hardware is RTX 5090 / driver
617.42, implicit layers disabled and Khronos synchronization validation retained.
Formatting, check/build, Clippy, replay and status pass. Separate code/cost review
approved the source and main-merge resolution. The final 100-repetition sweep
passes 500 fresh processes / 2600 tests, with source and executable hashes
unchanged. Eight compiled mutations were caught at pre-merge source 1f1d6038;
its restored source/suite passed. Relevant provider/memory/Vulkan code is unchanged
by the later accepted-main merge, whose callback/TLS resolution was re-reviewed.

The initial GPU attempt lacked layer discovery and failed ValidationUnavailable;
only the later explicitly configured clean runs count as acceptance. A merge
Clippy failure was corrected before the final clean matrix. Hosted CI is tracked
on the PR separately; local evidence does not establish a hosted result.

Reproduce the CPU and feature-enabled checks with the pinned toolchain:

```text
cargo fmt --all -- --check
cargo check --workspace --features nw-exec/gpu --locked
cargo build --workspace --features nw-exec/gpu --locked
cargo clippy --workspace --all-targets --features nw-exec/gpu --locked -- -D warnings
cargo test --workspace --features nw-exec/gpu --locked
cargo test --workspace --features nw-exec/gpu --release --locked
cargo test -p nw-exec --features gpu --test canonical_gpu --locked -- --ignored --test-threads=1
cargo test -p nw-vulkan -p nw-replay --locked -- --include-ignored --test-threads=1
```

Repeat the last two commands with `--release` before `--locked`. The GPU commands
require a supported device and discoverable Khronos validation installation;
acceptance sets `VK_LOADER_LAYERS_DISABLE=~implicit~` explicitly.
