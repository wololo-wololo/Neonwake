# Service integration review

This umbrella consolidates the following teammate pull requests without merging
itself into main or closing their feature issues. Original author commits remain
in merge ancestry:

| Area | Included pull requests |
| --- | --- |
| Startup, teardown and kernel services | #169, #170, #171, #179, #185 |
| User, controller and audio services | #173, #174, #177, #178, #180, #181, #184, #197 |
| GPU, display and command builders | #176, #182, #183, #186, #198, #199, #200, #203, #205, #207, #209 |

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

The initial draw extension also rejects canonical target/index feedback from writable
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

## Prior 20-PR validation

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

## PR #203: display-sized draw follow-up

This follow-up preserves author head `a30a3466408d3732b708e46a767805baa6dc5c18`
and the prior 20-PR umbrella through merge ancestry. Reviewed runtime/test source
is `e12a3ab1f30e319b54345b2e19dec2b34feacc14`; the subsequent documentation-only
commit records its evidence.

Review reproduced two defects before fixing them:

- Unreferenced draw metadata could size shared images and overflow the scratch
  charge. Extent now comes from validated operation references in the bounded
  operation pass, uses checked arithmetic, and is shared by planning and allocation.
  A giant unused scissor is covered by both CPU admission and actual GPU rendering.
- A partially admitted command could promote an earlier read binding to a write,
  or leave provisional output bindings behind after failure. Binding write intent
  now commits only after every range is admitted; both split and error rollback
  remove provisional entries. Fallible command preparation precedes this commit.
  Actual GPU tests cover split/error prefix publication and successful read-to-write
  reuse, checking bytes, canonical generations and complete retirement.

The shared color/coverage images replace per-draw padded depth copies. The earlier
packed-depth description and binary hash above apply only to the prior integration.
The vertex/index cap remains 2,097,152, candidate-sample cap 67,108,864, walk limit
8 MiB and per-dispatch word slice limit 65,535 times 256 bytes. Draw byte admission
is 64 MiB with an absolute 512 MiB logical scheduler budget. Shared scratch charges
18 logical bytes per pixel in the cross-combined extent; this is not physical GPU
allocation accounting. Extent selection is O(n) time for n <= 256 operations
and constant extra space. The transactional write-intent pass adds O(R) time and
no allocation; existing range lookup remains O(R log B) for at most 64 bindings.
Budget tests cover 1, 8 and 64 draws plus 256 repeated operation references.
Vertex and raster costs remain separately bounded; see GPU_SCHEDULING.md.

Independent review approved source, cost and unsafe/lifetime obligations at the
reviewed head. All 14 isolated compiled behavioral mutants failed their intended
regressions and were restored byte-for-byte; compiler failures are not counted.
One mutation harness initially failed to match CRLF text; the corrected attempt
compiled and failed behaviorally. The original geometry overflow and two original
binding failures are retained separately from passing results.

The GPU conversion oracle exercises 1,555 authored binary32 cases. An independent
binary64 checker also matches all 75,497,472 inputs reaching the shader's integer
product and 20 constant-return probes, with zero differences. This establishes the
documented deterministic conversion profile, not exact console color-buffer fidelity.
All 13 SPIR-V files validate for Vulkan 1.3. The new resolve binary reproduces with
SDK 1.4.363.1 `glslc --target-env=vulkan1.3 -O`, SHA256
`78fb54d6e06124e201f1848b874f6b9f68823245fc7ef258edbb9a41f17087b1`.

The frozen source passed formatting, workspace check/build, warnings-as-errors
Clippy, synthetic replay and CLI status. The same pinned toolchain, build settings,
hardware and validation layers described above apply. Hardware checks explicitly
included ignored tests and used one test thread.

| Check | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: |
| Windows workspace debug | 1624 | 0 | 153 |
| Windows workspace release | 1624 | 0 | 153 |
| Host/memory fault injection | 110 | 0 | 4 |
| GPU services debug, explicitly included | 31 | 0 | 0 |
| GPU services release, explicitly included | 31 | 0 | 0 |
| Vulkan/replay debug, explicitly included | 258 | 0 | 0 |
| Vulkan/replay release, explicitly included | 258 | 0 | 0 |

The changed concurrent draw fixture and all three binding transaction regressions
passed 100 repetitions: 400 tests in 200 fresh, sequential GPU processes, zero
failures and zero ignored. Source revision and both executable hashes remained
unchanged. This is correctness evidence, not a performance benchmark.

Both exact-source Windows/Ubuntu runs passed: [pull_request CI](https://github.com/wololo-wololo/Neonwake/actions/runs/47353697552) and [push CI](https://github.com/wololo-wololo/Neonwake/actions/runs/47353689367).
The subsequent documentation-only commit does not alter runtime/test source;
its newly triggered CI is separate from the acceptance recorded here. Raw local
logs, source/binary hashes, mutation results and independent review are retained
under ignored `local/`. No title was launched or private input used.


## PRs #205, #207 and #209: paired and full NGG mesh draws

This follow-up preserves all three author heads through merge ancestry:

| PR | Author head |
| --- | --- |
| #205 | `968762f6bd97f40fa7ae3c0e57024fbf28039116` |
| #207 | `c8c4357934fdc4ef3c138c6878a72dd5d2213cd7` |
| #209 | `9442737b7e119525c795f77a62ee5203b78f5501` |

The earlier umbrella `e44c6fb23a5721d806da5bf9a3e68d1963efaaf5` is also
preserved. #207 overlaps the already integrated #203; its feature-gated test,
fixed push-constant array and corrected test name are included without losing
the umbrella's transactional binding, validated extent or unsafe-boundary fixes.

Reviewed implementation: `80f5f2725e4b43945a636fbc0cec438e545d7862`.
Final validated source: `79abd35bdfbe5728ee2da21224284d928988a93f`, which only
updates the public complexity comment relative to that implementation.

Review corrections:

- An export with constant operands and explicit all-lane EXEC was emitted only
  for the lower slot of Paired lowering. The authored full-wave regression has
  a passing Native control and reproduces missing positions 32 through 63 under
  unfixed Paired lowering. Geometry exports now execute in both slots.
- Mesh output storage undercharged the standalone CullPrimitiveEXT location.
  The gate now charges 16 bytes per primitive for it. An emitted shader with
  eleven vec4 parameters passes exactly 53,248 bytes and refuses one byte below
  either output-memory limit. Sparse parameter locations use their span for a
  conservative component bound, while byte storage counts only occupied outputs.
  The basis is [Vulkan mesh output](https://docs.vulkan.org/spec/latest/chapters/VK_NV_mesh_shader/mesh.html#mesh-output),
  [shader interfaces](https://docs.vulkan.org/spec/latest/chapters/interfaces.html#interfaces-iointerfaces-locations)
  and [Khronos CTS](https://github.com/KhronosGroup/VK-GL-CTS/blob/main/external/vulkancts/modules/vulkan/mesh_shader/vktMeshShaderPropertyTestsEXT.cpp). CPU profile boundaries do not claim a matching
  physical device was available.
- One guest command could append more than 256 operations and discard an
  accepted prefix when scheduler admission rejected the expanded batch. Run
  257 is now refused during formation, and a valid expanded command splits a
  prefix before exhausting operation slots. The 256-run boundary still works.
- Individually bounded draws could retain excessive cumulative launch records
  before the scheduler checked total work. Builder and scheduler now share the
  checked work counters; 1, 4 and 5 authored commands verify the exact split.
- Different wave-count variants of one draw could observe different shader
  generations. A canonical read lease now spans all variant cache lookups after
  earlier writers publish, and ends before binding/publication. A deterministic
  alias writer is refused while the pin exists; after release it changes actual
  code bytes and invalidates both cached variants.
- Unused mesh side-table records could require an unrelated device feature.
  Capability admission now scans only the bounded operation references, with
  checked indices and no scan of unused records.
- Launch-record byte costs could still exceed the scheduler budget after a valid
  prefix was queued. The builder now shares checked auxiliary/scratch accounting
  with the scheduler and estimates canonical windows before write intent commits.
  An oversized command refuses after publishing its prefix; individually valid
  commands split when necessary. A following transfer is covered too. The
  predictor counts unique bindings, so 65 references reusing one binding remain
  valid. Canonical gaps, aliases and provisional write promotion are tested.

Costs and limits:

- Existing limits remain 256 operations, 64 unique bindings, 2,097,152 padded
  vertex items and 67,108,864 raster candidates per batch. Formation checks each
  increment before appending records and caps the run count before lowering.
  At most four wave-count variants compile for one code generation.
- Initialized mesh record words occupy at most 75,890,688 bytes per admitted
  builder batch, with at most one equally bounded command being formed alongside it.
  Vec capacity, compiler storage and allocation padding are separate; this is
  not a measured resident-memory limit or throughput claim.
- Byte preflight uses O(B log B + O + R) time and O(B) temporary metadata per
  attempt, at most two attempts, for B <= 64 canonical bindings, O <= 256 prior
  operations and R stage references. Recomputing bounded prefix costs can total
  O(O squared) within a batch. It avoids payload copies and extra publication
  reservations. The 1/8/64-binding oracle checks full canonical windows and
  arithmetic; repeated-reference and actual GPU split tests cover integration.
- Mesh chunk count selection is constant-time and record upload is linear in
  record words. Current work limits keep normal draws below the mandatory
  dispatch limits; artificial chunk-limit probes are not evidence of ordinary
  multi-chunk hardware execution.

Independent cross-review covered the shader corrections, Vulkan ownership and
barriers, canonical source pin, cost estimator and transactional admission.
All eleven compiled behavioral mutants were caught and restored byte-for-byte.
The initial 42-lane export fixture activated absent lanes and was replaced by
the valid full-wave control. A mutation harness encoding compile failure is
retained but excluded from behavioral-mutation results. All failed baseline
regressions are retained separately from passing acceptance results.

Native and Paired mesh fixtures pass interpreter/output and SPIR-V validation.
All 13 embedded SPIR-V files also validate for Vulkan 1.3.
Actual mesh rendering uses Paired on an RTX 5090, driver 617.42, with implicit
layers disabled and Khronos core/synchronization validation retained. Native
wave64 mesh execution and other GPU vendors remain unverified in this review.
No title was launched and no private input was used.

The first complete debug GPU run exited with native access violation 0xc0000005
in the existing fused-multiply-add oracle, after its unit and draw executables
passed. An isolated run passed 140,288 triples each for wave32 and wave64, and the
complete debug/release hardware acceptance below was run afterward. Source review
found no changed mesh, scheduler or budget path reachable from that compute test;
the native failure's cause remains unproven. Its failed log is retained separately
and is not counted as a passing suite. Rerun success is not a claim that the cause
was diagnosed or fixed.

The frozen source passed formatting, check/build, Clippy with and without the
GPU feature, synthetic replay and CLI status. The pinned Rust version and build
settings described above apply. Optional exclusions are not counted as passes.

| Check | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: |
| Mesh fixtures and SPIR-V, explicitly included | 11 | 0 | 0 |
| Windows workspace debug | 1636 | 0 | 162 |
| Windows workspace release | 1636 | 0 | 162 |
| Host/memory fault injection | 110 | 0 | 4 |
| GPU services debug, explicitly included | 31 | 0 | 0 |
| GPU services release, explicitly included | 31 | 0 | 0 |
| Vulkan/replay debug, explicitly included | 275 | 0 | 0 |
| Vulkan/replay release, explicitly included | 275 | 0 | 0 |

The fresh 100-repetition sweep passed 1,400 tests in 300 sequential
processes, with zero failures and zero ignored. Each repetition runs concurrent
draw publication, the mesh execution/admission cases and submission binding/pin
regressions. Source revision and both executable hashes remained unchanged.
This is correctness evidence, not a performance benchmark.

Both exact-source Windows/Ubuntu runs passed: [pull_request CI](https://github.com/wololo-wololo/Neonwake/actions/runs/47376669225) and [push CI](https://github.com/wololo-wololo/Neonwake/actions/runs/47376661800).
The subsequent evidence commit changes only documentation; its newly triggered
CI is separate. Raw logs and independent review/mutation records remain in ignored
`local/`. Prior acceptance above is historical and not substituted for this source.

## PR #210: startup, display and saved-data integration

The second umbrella PR, #210 at `75ab7f93658b3e82e26fb990529790a4ab158e5c`,
was integrated with merge commit `4452bd0e28d45217e04e8322612b6a5d50cf0a09`.
It preserves the author histories of #187, #188, #189, #190, #191, #192, #193,
#194, #196, #202, #204, #206 and #208. Its service additions coexist with the
previous umbrella's services and two-word family masks. The initialized startup
adapter uses the existing authored/CRT entry API and retains caller-profile and
cleanup checks.

Eight review corrections have regression tests that failed before the fixes:

- Copies across disjoint guest addresses can still overlap canonical backing
  bytes. Large copies now prove their direction from the frozen canonical ranges;
  small copies snapshot their entire source. Opposite backing orders are checked
  at 1, 65,537 and 131,089 bytes. Complex conflicting overlaps above 64 KiB refuse
  before writes; a small split-alias swap succeeds.
- Runtime object declarations are captured once, then the same checked sizes,
  alignments and initializers drive layout, binding, relocation limits and storage.
  A changing safe resolver can no longer enlarge one object into its neighbor.
- Ordinary Machines no longer reserve `ImportId(u32::MAX)` as an implicit trap.
  Only an explicitly configured deferred-import cutoff enables trapping.
- Parameter envelopes retain their exact mapping identity. A replacement mapping
  at the same guest address invalidates the old envelope before and during a
  coordinator epoch. Admission reads the size and typed prefix under one lease.
- Cleanup of an unfinished evidence file requests deletion through its retained
  Windows handle, never by looking up its old pathname. A refused deletion leaves
  it in place. Renaming it and placing another file at that path preserves the
  replacement. Successful write/sync commits retention.
- An exhausted entry budget after successful initializers no longer claims that
  entry execution started. Progress distinguishes pre-fetch stops from measured
  guest execution.
- The internal startup worker refuses before parsing inputs unless its immediate
  Windows Job has the single-process, kill-on-close and committed-memory limits.
  The public parent still verifies its owned Job and enforces the outer timeout.
  This is a containment-policy check, not authentication of the caller or proof
  of an external supervisor's deadline.
- A screen retains its actual validation choice so the getter remains usable
  after normal GPU teardown instead of accessing the destroyed context.

Independent review covered correctness, ownership, unsafe Windows calls and
bounded costs. The new copy proof borrows the existing frozen address table:
O(log M) with no metadata allocation for two single-mapping ranges, otherwise
O(log M + S log S) time and O(S) metadata for S touched spans, plus O(n) byte
work and at most 64 KiB of payload scratch. Model and checked-canonical ports cap
mapping counts at 1,024 and 4,096 respectively. Custom ports without a canonical
copy proof refuse multi-chunk copies. Object snapshot/binding costs are O(J + R)
plus initializer bytes, with J <= 64 and checked workspace accounting before
allocation; the object byte limit is 64 KiB. Parameter reads use O(log M) lookup
plus the requested bytes. Worker and file-lifecycle checks use constant-size
OS structures; evidence text is bounded by the fixed protocol.

Fail-first logs distinguish real behavioral failures from the initial copy
fixture's attempt to map after an epoch started, its earlier offset type error,
and a run invalidated by concurrent test-file edits. The corrected frozen-source
copy test demonstrated the actual corruption. Compatibility compile errors from
combining the two independent entry APIs and an old internal test caller were
fixed separately. None of those compile/setup failures count as regression proof.

The save provider assumes one exclusive host profile owner. Its low-level
SaveStore replacement primitive requires the caller to validate an existing
slot; provider setup refuses damaged containers. Hostile concurrent filesystem
replacement is outside that profile contract.

The Windows boundary review used the documented [handle-bound file disposition](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-setfileinformationbyhandle),
[immediate Job query](https://learn.microsoft.com/en-us/windows/win32/api/jobapi2/nf-jobapi2-queryinformationjobobject)
and [presentation-fence lifetime contract](https://docs.vulkan.org/refpages/latest/refpages/source/VkSwapchainPresentFenceInfoKHR.html).


Final source: `836887831983f1918630f549d21d1a62eaac1e60`. Independent runtime review and eleven caught/restored
mutants apply to `53af0c7add89e6b95c656209b58f6fec1abd8247`; only save-contract
comments/documentation differ in the final source. One initial cancellation
mutation command selected zero tests and is excluded; its corrected fully
qualified selection caught the fault. All acceptance below uses the final source.

| Check | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: |
| Mesh fixtures and SPIR-V, explicitly included | 11 | 0 | 0 |
| Windows workspace debug | 1814 | 0 | 168 |
| Windows workspace release | 1814 | 0 | 168 |
| Host/memory fault injection | 113 | 0 | 5 |
| GPU services debug, explicitly included | 31 | 0 | 0 |
| GPU services release, explicitly included | 31 | 0 | 0 |
| Vulkan/replay debug, explicitly included | 291 | 0 | 0 |
| Vulkan/replay release, explicitly included | 291 | 0 | 0 |

The frozen source also passed formatting, check/build, both Clippy configurations,
synthetic replay and CLI status. The 100-round sweep passed 10,400 tests
in 800 sequential test-runner invocations with zero failed or ignored, covering support/save
services, startup ownership and CLI execution, maximum import ID, delegated
preinit ownership, display cancellation/capture and screen lifetime. It retained
source and executable hashes, including the launched CLI binary. This is
correctness repetition, not a performance benchmark.

Exact-source pull-request CI passed on Windows and Ubuntu: [pull-request CI](https://github.com/wololo-wololo/Neonwake/actions/runs/47384933928). The duplicate
push Windows job ([push CI](https://github.com/wololo-wololo/Neonwake/actions/runs/47384947769)) hit the 15-minute job timeout after both debug
and release tests passed, while native-failure checks were starting. The job
limit is raised to 30 minutes so the expanded suite can complete reliably; no
check is skipped or weakened.
Hardware acceptance used the same RTX 5090 / driver 617.42 configuration described
above, including synchronization validation. Native wave64 mesh and other vendors
remain unverified. No title was executed or private input used. The earlier
unexplained native FMA crash at the prior source remains documented above; these
passes do not diagnose that failure. Raw failures, regression logs, mutation records
and independent reviews remain under ignored local directories. The following
evidence commit changes this document and the CI timeout only; runtime/test
source is unchanged and its CI is separate.
