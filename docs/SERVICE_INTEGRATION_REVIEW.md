# Service integration review

This umbrella consolidates the following teammate pull requests without merging
itself into main or closing their feature issues. Original author commits remain
in merge ancestry:

| Area | Included pull requests |
| --- | --- |
| Startup, teardown and kernel services | #169, #170, #171, #179, #185 |
| User, controller and audio services | #173, #174, #177, #178, #180, #181, #184, #197 |
| GPU, display and command builders | #176, #182, #183, #186, #198, #199, #200 |

## Review corrections

- CRT admission owns its checked request and revalidates the cleanup target on
  the machine that actually executes the session. Module cleanup registration
  refuses after main return starts, including an already armed exiting thread.
- Queued read admission checks a 64 KiB command snapshot limit and a session
  budget of 32,768 retained records before allocation. Charges remain until the
  owning submission storage is released.
- Declined audio creations leave unused output addresses alone. Context creation
  marshals its fixed 4 KiB work area. A failed host port open leaves the guest
  handle untouched; a failed handle publication closes the newly opened port.
- The combined service catalog uses a checked two-word mask for 126 core and
  20 network services. Both halves participate in completeness checks.
- Command builders check canonical backing offsets before writes, including
  object/output overlap and output ranges that alias themselves. Adjacent
  nonoverlapping canonical bytes remain accepted.
- GPU code and descriptor reads account for pending writes through canonical
  aliases. A provisional descriptor failure is retried after a preceding writer
  publishes; readable words split across mappings use the same bounded retry.
- Built display flips notify registered queues, including accepted prefix flips
  before a later command fails. Each waiting caller receives its event; excess
  events coalesce without work proportional to the guest flip count.

The draw extension also rejects canonical target/index feedback from writable
shader buffers, checks dimensions and aggregate vertex/raster work before
expensive processing, validates before expanding dependencies, and coalesces
duplicate access records. It admits the explicit triangle edge profile only,
counts writable fragment buffers in device output limits, enables wide-index
support only when available, uses supported depth layouts and initializes the
last packed depth word for odd-sized copies. Early draw refusal preserves
commands that preceded it.

## Costs and bounds

The catalog mask has constant 32-byte storage and constant-time union/comparison.
Catalog grouping retains the existing bounded sorting algorithm. Canonical overlap
checks use O(log M) time and no allocation for single-mapping ranges; fragmented
ranges use O(log M + S log S) time and O(S) memory for S crossed mapping spans.
Translation metadata remains frozen and grants no byte ownership.

Queued admission uses O(log B + R + log Q) time for B command buffers, R submitted
records and Q submissions, plus O(log M + K) per canonical range check. One
admission stages at most 64 KiB. Retained command storage is capped at 32,768
records, with bounded submission overhead. Allocation/charge probes cover
1, 32 and 2,048 records. Canonical range probes cover increasing fragmented
mapping counts. Event delivery is bounded by the registered queues and actual
parked waiters, then one coalesced pending event per queue; it is independent of
an arbitrarily large excess flip count. Audio records and handles remain fixed
size; port lookup/insertion is bounded by the existing 32-port cap. GPU code
and descriptor hazard queries cost O(log M + B), with B at most 64 batch
bindings; a flush empties the batch so descriptor materialization retries at
most once for the current command prefix.

Draw admission caps aggregate per-batch work at 2,097,152 logical vertex/index
items and 67,108,864 triangle/scissor candidate samples before coverage or
culling. Checked work estimates precede dependency expansion; stage bindings
are bounded and identical dependency accesses are coalesced. These are
admission limits, not measured performance guarantees.

## Fixture admission and failure evidence

Concurrent draw readers may legitimately make nonblocking admission return Busy.
The regression now verifies unchanged scheduler counters and no pending canonical
publication before one retry while the fixture reader is gated; ordinary attempts
retain concurrent exact-frame checks. No runtime operation is retried.

Native fixture setup selects another address only for a Windows pre-execution
address conflict with retained matching diagnostics, no cleanup errors and proven
retirement. It is bounded to eight attempts, rebuilds address-dependent code, and
fails on every other error. Real occupied-address checks cover successful rollback,
untouched foreign bytes, exhaustion, and failure before any guest executes. A
duplicate earlier Windows CI run hit native admission error 487 while the PR run
passed at the same head. The exact historical collision source remains unproven;
the new setup behavior is tested with actual occupied addresses.

## Acceptance limits

These are authored service and GPU tests. They do not establish target-title
startup, rendering, gameplay, audio fidelity or sustained performance. No game
was launched and no private input was used by this review. The admitted service
profiles remain deliberately narrow; unsupported calls continue to refuse.
Controller and audio host-device behavior beyond the documented fixtures remains
separate. Hardware validation on one NVIDIA GPU does not establish other vendors.

## Final validation

Runtime/test source: `7783cb9f2371af3e26cfc220c7742b6f8507fb31`. The subsequent evidence-only
commit changes this document. The frozen source passed formatting, workspace
check/build, warnings-as-errors Clippy, synthetic replay and CLI status checks.

| Check | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: |
| Windows workspace debug | 1619 | 0 | 148 |
| Windows workspace release | 1619 | 0 | 148 |
| Host/memory fault injection | 110 | 0 | 4 |
| GPU services debug, explicitly included | 31 | 0 | 0 |
| GPU services release, explicitly included | 31 | 0 | 0 |
| Vulkan/replay debug, explicitly included | 248 | 0 | 0 |
| Vulkan/replay release, explicitly included | 248 | 0 | 0 |

The workspace checks enable `nw-exec/gpu`; hardware suites explicitly use
`--include-ignored --test-threads=1`. Default ignored tests are not silently
counted as passed. The host/memory check enables `nw-memory/fault-injection`.
Local debug/test builds disable debug symbols and incremental compilation;
the release profile remains the repository default. Rust stays pinned to 1.98.1.

Hardware: RTX 5090, driver 617.42, Vulkan SDK 1.4.363.1, with implicit overlay
layers disabled and Khronos core/synchronization validation retained. All 13
SPIR-V binaries pass `spirv-val --target-env vulkan1.3`. The new resolve binary
reproduces exactly with `glslc --target-env=vulkan1.3 -O` (SHA256
`E620C83D0B6689D726CA915F035122F2DB2F48AB03DCB6EC69902BC6F14746EE`).

The final 100-repetition sweep ran 600 fresh processes and
55,700 passing tests, with zero failures. Each repetition runs the
executor CPU unit suite alongside sequential machine-service, GPU-service,
draw, submission and odd-depth suites; only one GPU process runs at a time.
The CPU suite excludes 19 optional tests by default (1,900
repeated exclusions). The GPU-service suite explicitly runs the 17 excluded
GPU cases; the host-audio-device test and optional read-latency measurement
remain unrun.
Source revision and all five executable hashes match before and after the sweep.
This repetition is correctness evidence, not a throughput benchmark.

Twenty-nine isolated compiled behavioral mutations were caught: eight
service/startup/catalog and eight GPU command mutations at `82a4cb70`, then
thirteen draw/descriptor mutations at `9c15d6f9`. Compiler errors are not counted;
all mutations were restored. The final clean checks above include the later
fixture corrections and reviewed draw extraction/integration.

Both exact-source Windows/Ubuntu CI runs passed:
[PR CI](https://github.com/wololo-wololo/Neonwake/actions/runs/47340901365) and
[branch CI](https://github.com/wololo-wololo/Neonwake/actions/runs/47340896421).
Independent review covered source, integration resolutions, costs and unsafe
ownership/lifetime boundaries. Local raw logs, mutation restoration hashes and
repetition records are retained under ignored `local/`.

Earlier failed integration fixtures, the duplicate CI admission conflict,
missing local validation-layer setup and a resource-exhausted release link are
retained locally and excluded from passing results. The historical CI conflict
source remains unproven as described above. Wide-index feature absence and
other GPU vendors are not hardware-covered by this adapter.
