# Issue #18 implementation evidence

Date: 1 December 2026. Branch: work/m0-memory-kernel. This implements the synthetic
M0 memory/kernel foundation described in the [plan](ISSUE_18_IMPLEMENTATION_PLAN.md).
Review the host/memory commit before the kernel/consumer commit. The PR records the
exact tested revision and CI run URLs, avoiding a self-referential commit hash here.

## Changes after independent review

The evidence below describes `a722ff21`. An independent review then found problems
that were fixed when #24 and #28 were combined with main. Where they differ, this
section is current:

- Publication rechecks protection after it takes the backing lock. Before, a race
  with `protect` could leave a publication that could never be published.
- Host views map only their aligned window. The table below compares the results.
- Each blocked kernel thread has its own wake-up. Worker exit no longer checks every
  mutex, and each check during shutdown no longer goes through every worker.
- Exact reads of a backing can overlap, and so can their byte copies. At first, only
  their reservations could. Workers can start other workers. Dropping the
  kernel keeps finished results joinable until every worker has exited. A panic payload
  whose own drop panics can't prevent an exit from being recorded.
- nw-host's platform calls are now `unsafe`, with documented preconditions. A failed
  unmap is never retried.
- The duplicate reference memory model and the `nw.memory` import, which wasn't
  connected to anything, were removed. The shared tests now run on Model and Host.
- #37: content versions stay per backing, and the unused dirty-range tracking was
  removed. The `nw.thread`/`tls`/`event`/`mutex`/`clock`/`file` labels were also
  removed, since nothing resolved them; the loader's MissingSymbol tests cover
  "no missing service silently succeeds".

Windows x86-64, Rust 1.98.1, release build, one run of each version. Mapping times are
means of 50 operations on a 4 KiB alias. Round trips are means of 2,000. These are
observations, not CI limits:

| Workload | `a722ff21` code | Fixed |
| --- | --- | --- |
| Map (Read), backing of 1 / 64 / 256 MiB | 4.3 / 143.4 / 547.6 us | 2.6 / 2.5 / 2.5 us |
| Protect (Read to ReadWrite), same backings | 3.3 / 100.8 / 391.0 us | 0.5 / 0.4 / 0.4 us |
| Unmap, same backings | 4.8 / 155.5 / 584.9 us | 1.1 / 0.9 / 0.9 us |
| Event round trip with 0 / 50 / 200 unrelated waiters | 0.5 / 10.4 / 24.2 us | 1.4 / 1.6 / 1.6 us |

With no unrelated waiters, an event round trip is about 1 us slower, because each wait
now registers itself. In exchange, unrelated waiters have little effect. The combined
workspace has 95 passing tests on Windows, with 3 GPU tests ignored.

### Exact-copy fast path

A `read_exact`/`write_exact` range inside one mapping no longer allocates, and
skips the general path's preflight. Windows x86-64, Rust 1.98.1, release, on a
shared machine at about 25% load. Best of 3 x 7 alternating rounds, ns per call
(read / write), from `cargo test --release --locked -p nw-memory --test copy_cost
-- --ignored --nocapture`:

| Copy | Before | After |
| --- | --- | --- |
| One mapping, 8 / 64 / 4,096 bytes, Model | 177 / 178 / 201 read | 26 / 26 / 47 read |
| One mapping, 8 / 64 / 4,096 bytes, Host | 181 / 179 / 202 read | 27 / 27 / 48 read |
| Two mappings, 8 / 64 / 4,096 bytes, Host | 221 / 222 / 245 read | 178 / 179 / 197 read |

Writes match reads within 10%. `tests/copy_allocations.rs` counts 0 allocations
per copy within one mapping and 4 per copy across mappings, for every size.
Fifteen targeted mutations of the fast path, and removing the backing sort on the
general path, each fail a test.

During this work one workspace run failed
`nw-exec/tests/process.rs::windows_execution_abi_callbacks_tls_and_cancellation_repeat_100_times`
once. It passed in 830 later runs on this branch and its base. nw-exec takes no
waiting leases, so it can't wait on nw-memory. The likely cause is one of the
test's wall-clock deadlines on the loaded machine.

## Acceptance evidence (`a722ff21`)

| Stage | Implementation and executable evidence |
| --- | --- |
| A: contracts/lookup | Typed non-reused identities, checked arithmetic, O(log n) point lookup, prevalidated cross-segment copies; contracts.rs and segments.rs |
| B: OS backing | Windows section/shared views/VirtualProtect, Linux memfd/shared mmap/mprotect; host alias and subprocess access-violation tests; allocation/map/protect failure injection and owner accounting |
| C: memory integration | Identical six-test corpus on original reference, new Model and Host backends (18 cases); deterministic 2,000-operation alias byte oracle |
| D: publication/faults | Single-owner staged completion, partial writes, cancellation, out-of-order/duplicate completion, lost authority, 1,024-operation bound, shutdown retention and stale fault generation tests; mailbox overflow tests |
| E: waits | Manual/auto events, absolute/manual time, cancellation, spurious notification, close, mutex ownership/owner death and real-clock integration tests |
| F: workers/files | TLS isolation/key destruction, self/double join, panic/poison, shutdown timeout and join interruption; positional file reads, EOF, invalid paths/handles, host errors, retained/bounded I/O |
| G: consumers | Replay worker/publication/alias flow and loader map/relocate/protect flow run on Host and Model through public interfaces; actual #3 adoption remains an integration gate |
| H: verification | Pinned-toolchain debug/release suites, Clippy, Windows/Linux CI configuration, reproducible release measurements and explicit limits below |

Windows local validation: **52 tests passed in debug and 52 in release; 0 failed,
0 ignored**, on x86_64-pc-windows-msvc, Rust 1.98.1 (48a229cea), LLVM 22.1.8,
Windows 10.0.26200, AMD64 Family 26 Model 68. Formatting and all-target Clippy pass.
The subprocess test checks Windows exception 0xC0000005; Linux checks SIGSEGV.
Platform test assertions differ deliberately; unavailable platform coverage is not
counted as passing. Linux evidence is recorded in the PR's CI results.

Commands:

```text
cargo fmt --all -- --check
cargo check --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --locked
cargo test --workspace --locked
cargo test --workspace --release --locked
cargo run -p nw-memory --example memory_measure --release --locked
cargo run -p nw-kernel --example kernel_measure --release --locked
```

Negative tests check unchanged bytes/versions, rolled-back reservations/budgets,
non-reused mappings/handles, explicit host errors, retained submitted ownership and
zero resource accounting after confirmed teardown. Host failure injection covers
create, post-create cleanup, map, initial/replacement protection and Linux resize;
instrumented owner counters complement actual alias/protection tests. These are not
whole-process OS leak measurements or fault injection into every allocator instruction.
No Loom, Miri, sanitizer, Vulkan or private title test is claimed.

## Initial local performance baseline

Single release run on the Windows machine above, synthetic buffers, warm caches.
The examples print all parameters. Values are observations, not CI pass thresholds
or hardware-independent promises. Very short operations hit the timer's roughly
100 ns reporting resolution; a reported zero percentile is not zero elapsed work.

| Workload | Observed result |
| --- | --- |
| Resolve among 1 / 1,000 / 100,000 mappings; 100,000 lookups | 11.8 / 14.7 / 134.4 ns mean |
| Host read+write, 4 KiB / 64 KiB / 1 MiB / 16 MiB | 94.06 / 84.07 / 68.88 / 22.12 GiB/s |
| Independent 64 KiB backing writes, 1 / 2 / 4 / 8 workers | 72.60 / 133.60 / 257.45 / 344.93 GiB/s |
| Lease acquisition p50/p95/p99, 1 worker | 0 / 100 / 100 ns |
| Lease acquisition p50/p95/p99, 2 workers | 100 / 100 / 100 ns |
| Lease acquisition p50/p95/p99, 4 workers | 100 / 100 / 200 ns |
| Lease acquisition p50/p95/p99, 8 workers | 100 / 200 / 600 ns |
| Host map -> publish 4 bytes -> protect -> unmap, 1,000 iterations | 5.04 us mean |
| Event signal -> worker -> channel ACK, 1,000 iterations | 900 / 900 / 9,400 ns p50/p95/p99 |
| Cached file read and publication, 256 x 1 MiB, one in flight | 23.35 GiB/s |

The 100,000-map lookup uses Model storage to isolate the shared address index from
host view-count limits. Copy throughput includes read plus write bytes, while worker
throughput counts writes only; cache bandwidth is not DRAM bandwidth. The event
measurement includes acknowledgment overhead, and file throughput includes staging
and publication but benefits from the OS cache. These results establish a baseline;
they do not prove a 10% improvement over the original implementation. Compare repeat
medians on the same controlled host before drawing regression conclusions.

## Limits and remaining acceptance gates

- #3's actual replay fixture agreement/adoption is outstanding. The executable
  synthetic contract is proposed in KERNEL_CONTRACT.md; teammate review should
  explicitly address it. Do not close #3 or mark agreement as already obtained.
- #17 owns native image placement, executable mappings, console ABI/TLS transitions,
  installed fault handlers and safe parking/resume. #18 supplies checked-copy access,
  a restricted synchronous unsafe host adapter, and bounded fault transport only.
- #22 supplies genuine Vulkan completion evidence; #4–#6 own GPU residency and
  coherence. The staged producer test proves CPU-side ownership/publication only.
- Physical residency telemetry, sparse commitment and native executable profiles
  are not implemented.
- Synchronous regular-file I/O and worker shutdown are cooperative. Uncooperative
  host code can delay Drop indefinitely; explicit shutdown reports Timeout/Busy.
- Target import inventory and gameplay/input/audio/persistence acceptance require
  local title evidence. There is no writable save filesystem or claimed playability.
- #2 is closed. A second contributor has reproduced the build.

Keep #18 open for the outstanding integration/target-evidence requirements in its
current issue description. This report establishes the implemented M0 service subset,
not completion of every future title-dependent service.
