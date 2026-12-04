# Retained startup ownership: research and plan (#143)

Research dated 4 December 2026 on main `cc79ac10`. This plan precedes the
runtime change. It does not execute guest instructions; actual bounded target
startup is #145. Private measurements stay in ignored `local/`.

## How ownership flows today

1. `SparseProcessPlan::link_diagnostic_with_services` consumes a fresh plan and
   returns a `DiagnosticLinkedImage`. It owns the canonical `Memory`, every
   final LOAD/RELRO view (`MaterializedSegment`), the retained TLS adapter
   (`linking::StaticTls`, which owns the exact `StaticTlsPlan` and the minted
   module identities), the relocated TLS templates, and the service catalog
   (`catalog::Catalog`, which owns its `Registry` and issues generation-checked
   tokens). The image deliberately has no conversion to an execution capability.
2. A session (`run_machine_session` and its initialized variant) borrows a
   `Machine`, a fresh `Coordinator`, a `ThreadPool` and a `Dispatcher`. Every one
   of them is built independently by the caller:
   - `ThreadPool::new` takes a caller `StaticTlsPlan` by value and caller
     template slices in plan order. `StaticTlsPlan` is not `Clone`, and its
     generation is written into every thread's DTV. A pool built from a second
     plan therefore uses a different generation from the relocated TLS words.
     Nothing connects the linker's plan or templates to a pool.
   - `Dispatcher::new` takes a `Registry`, preflight bindings and
     `(ProviderKey, Service)` pairs. The linker's catalog and its tokens are
     not consulted: the dispatcher's import table is a reconstruction.
   - `Machine::from_ranges` accepts arbitrary caller ranges, writable or not, and
     `Machine::new` accepts only the authored fixture loader's program.
     Executable admission is therefore not derived from final linked views.
   - The session receives a caller-chosen import address table, so service entry
     addresses and the dispatcher's import IDs are not tied to the same tokens.
3. Process parameters are inspected only before relocation
   (`ProgramPayloads::inspect_parameters`) and only by tests. The result is a
   raw, non-owning snapshot with no load bias, no relocated words and no link to
   canonical storage or final permissions.
4. `startup-check` closes every diagnostic image before reporting the
   execution-policy gate. Its real three-input run stops earlier, at
   `missing-dependency`, so no admission evidence exists today.

Ownership is therefore dropped at the link/session boundary and rebuilt from
caller inputs. The generation that relocation wrote into TLS words, the catalog
that selected each service entry, and the storage whose final permissions were
sealed are not the ones the session can prove it uses.

## Why the 64 MiB executable bound fails

`Machine::MAX_IMAGE_BYTES` caps the aggregate of declared executable ranges at
64 MiB. That figure was chosen for authored inputs and is not derived from any
requirement of a linked process. Any fixed aggregate constant would be a number
without a derivation; private read-only measurements (plan inspection only, no
storage built, input fingerprints unchanged) stay in ignored `local/` and are
used only to check the explicit bound below.

The Machine's admission cost does not depend on code bytes. It sorts at most
`MAX_CODE_RANGES` (4,096) ranges, resolves one mapping and takes one read lease
per range, and decodes at most 15 bytes per executed instruction on demand.
No admission step reads, copies, indexes or translates the code bytes. The
bytes themselves are already canonical storage, accounted and bounded by the
sparse plan's logical limit (512 MiB by default) before linking. The aggregate
byte cap therefore bounds nothing that admission allocates.

#63's planned analysis and translation (O(B + K log K) for B admitted bytes and
K patch records) will scale with code bytes. It needs its own explicit work and
output caps when it exists. Those caps belong to that analysis, not to
interpreter admission, and must be checked before that work starts.

## Design

### One retained startup owner

Add `nw_exec::startup::StartupOwner`, built only by an explicit
`StartupOwner::admit(image, profile)` that consumes a
`DiagnosticLinkedImage<StaticTls, Catalog>`. The owner retains the image (and
with it the canonical `Memory`, catalog, registry and TLS adapter) for its whole
life. It builds, from that image only:

- the `Machine`, from final executable views (below);
- the `ThreadPool`, from the exact `StaticTlsPlan` moved out of the linker's
  adapter, with templates ordered by the adapter's own minted identities;
- the import table and the dispatcher's service table, from the image's bound
  service entries and their catalog tokens, so the Machine's import IDs and the
  dispatcher's services come from one list;
- a fresh checked-translated `Coordinator` over the same `Memory`;
- typed parameter ranges (below).

Sessions run through `StartupOwner::run` and `run_initialized`, which borrow
those owned parts. The owner outlives every guest worker, callback and the
dispatcher's shutdown, so memory and registry authority stays live through
cleanup. `close` releases the Machine's leases, the coordinator and the pool
before closing private storage. Pool and storage cleanup failures stay distinct
and typed. A failed admission performs the same ordered cleanup and reports the
primary cause and any cleanup failure separately, like linking does.

### Executable extents from final views

For each final view the linker retained, look up its LOAD's declared flags in
the retained plan and read the view's actual protection from canonical memory
(new `Memory::protection`, an O(log M) read of the existing mapping table).
A view is code only if its LOAD declares PF_X. Its admitted range is the view
intersected with the LOAD's initialized prefix; a zero-filled tail is not code.

- A LOAD declaring both PF_W and PF_X refuses admission (writable code and
  self-modifying code are unsupported, see `NATIVE_EXECUTION.md`). (Planning
  already refuses it; see "Changes during implementation".)
- An executable view whose actual protection is not `Read` refuses. Final
  permissions come from the mapping table, not from declarations.
- Service entries, pool stacks and TLS blocks, headroom allocations and
  writable data views are never code. Only linked LOAD views are considered.

Each admitted view stays one range (segmentation by final mapping). Admission
is bounded by an explicit `CodeLimits { ranges, bytes }`. The defaults are
`MAX_CODE_RANGES` and the sparse plan's default logical limit, the same bound
that admitted the storage. A caller can only lower them, and admission also
refuses more code bytes than the image's memory capacity. The Machine gains a
crate-private constructor that takes the explicit limit. `Machine::new` and
`from_ranges` keep the old 64 MiB authored-input cap unchanged.

An execute-only LOAD (PF_X without PF_R) is materialized with `Read` storage
protection. The interpreter does not distinguish instruction fetch from data
reads, so guest data reads of such code are not refused. This is a recorded
fidelity limit, not an admitted console permission model.

### Bounded code, stack, TLS and workspace accounting

`Accounting` reports separately: admitted code ranges and bytes, pool stack
bytes, pool TLS block bytes, owner workspace bytes and the image's remaining
headroom. Stack and TLS come from one pool footprint calculation shared with
`ThreadPool::new`. Before any allocation, admission checks:

- `stack + tls <= image headroom` (the explicit later-allocation capacity of
  #121; no second `Memory` stands in for it);
- the pool window lies entirely inside one link-time reserved region of the
  service layout (so the linker already proved no service entry is there) and
  does not intersect any module's owned pages;
- owner metadata (code ranges, import tables, parameter records, the pool's
  shared block image) fits `Profile::workspace`.

After the pool is built, the canonical allocated bytes must equal the LOAD
bytes plus exactly the accounted stack and TLS bytes.

### Typed relocated parameter ranges

For each module descriptor of the process (`0x61000001`) or module
(`0x61000002`) parameter kind, admission builds a `ParameterRange` after
relocation and sealing:

- address = load bias + declared address; size = the first word, read from
  canonical memory; 24 <= size <= 64 KiB and size <= the descriptor's memory size;
- the envelope lies inside one final view of the same module and inside its
  LOAD's initialized bytes; the view's actual protection and backing identity
  and offset are retained;
- relocation targets inside the envelope are recorded as (offset, kind), from
  the module's own relocation records. A relocation that overlaps the 24-byte
  prefix, or straddles the envelope end, refuses: the size, magic, revision and
  SDK words must be static to be typed;
- a process envelope is admitted only in the main module; a companion's
  process envelope refuses. Module envelopes are retained per module, so the
  main/companion distinction is explicit.

Every other byte stays opaque. Typed accessors cover only the raw prefix and
the relocated-field list. `StartupOwner::read_parameter` reads live canonical
bytes and refuses a range issued by another owner (owner generation). A future
process-parameter getter returns `range().start()` and needs no copy. Getter
qualification itself belongs to the CRT provider work (#140, PR #170); this
change only delivers the typed interface.

### Startup-check evidence

The real run cannot link yet, so `startup-check` adds a pre-link admission
preview computed from the same extent and parameter rules over the plan and the
raw sources: executable LOADs, initialized executable bytes, process-parameter
bytes, relocated parameter fields and a preview gate. (The implemented gate
codes are listed in STARTUP_ATTEMPT.md.) It is a
projection of declared layout, not the final-view admission, which still
requires a successful link. The record grows from `NWSTART3` to `NWSTART4`.
PRs #190 and #192 also extend this record; whichever merges later must
reconcile the field order and version.

## Coordination

- #129 (on main): attribute and weak gates are unchanged; refused links never
  reach admission.
- #130 (PR #190): object-import storage would be another accounted owner in the
  same `Memory`. Its storage is writable and never code. This change does not
  consume it.
- #140 / PR #170 and #133 / PR #169: they extend `machine.rs`, `session.rs` and
  the dispatcher. This change keeps the Machine edit to one private constructor
  and adds a separate dispatcher constructor, so the textual overlap is small.
  The typed parameter range is the interface the CRT parameter getter needs.
- #66: caller evidence and the initial TCB stay with #140; the owner passes the
  caller's `EntryRequest` and lifecycle through unchanged.

## Acceptance fixtures (authored)

Independently authored containers, linked with a TLS adapter and a catalog:
relocated parameter fields at a nonzero load bias; final permissions (RELRO
read-only parameters, a post-link writable code view refused, PF_W|PF_X
refused); alias bytes (parameter bytes equal the relocated values, and backing
identity equals the containing view's); exact TLS generation in a started
thread's DTV and in the pool plan; a catalog service called by guest code through
its relocated slot; stale/foreign owners (a dispatcher or parameter range from
another owner, a TLS identity from another link); headroom, reservation and
workspace refusals; code-range and byte limits including a single range above
64 MiB on the model backend; cleanup failure with an outstanding memory clone.

## Costs

For V final views, M modules, R relocation records, S service slots, I bound
imports, P parameter records and K code ranges: admission is
O(V log M + V log V) for views and protection lookups, O(R) to scan relocation
targets of the modules that declare parameter envelopes, O(S) to read the
service table, O(K log K + I log I) for Machine construction, plus the pool's
existing O(T + image) setup for T slots. Retained memory is O(K + I + P·64 KiB)
plus the pool's block image. No step is proportional to code bytes.

## Validation plan

Pinned Rust 1.98.1: format, Clippy for Windows and the Linux target, Windows
debug/release workspace tests, native fault-boundary suites, replay and status.
Compiled mutations of every new gate. A 100-process repetition sweep of the new
tests. Independent source/cost/unsafe review. A private real `startup-check`
run before and after, with input fingerprints checked. No title instructions
run; admission and preview results are not startup or playability evidence.

## Changes during implementation

- Planning already refuses a LOAD declaring PF_W with PF_X, so admission has no
  separate writable-code gate and the preview has no `writable-code` code.
  Final-permission refusal is tested with a code view made writable after
  linking, which the live mapping table reports.
- A started coordinator's CPU epoch owns every frozen mapping, so plain storage
  copies are `Busy` while it lives. Lifecycle planning reads init arrays with
  plain copies. The owner therefore starts the coordinator when it builds the
  session's dispatcher, not at admission. Before that, the caller plans the
  lifecycle against the owner (`StartupOwner::lifecycle`); afterwards owner reads
  go through one checked participant.
- `NoCode` is unreachable from authored inputs because planning refuses a main
  entry outside executable LOADs. It stays as a defensive refusal.
- The preview is computed right after planning, so it is reported for every
  later refusal, including the real run's `missing-dependency`.
- Independent review found that the linker splits any LOAD a RELRO interval
  touches, executable ones included, and that an instruction crossing such a
  split fails because the Machine decodes within one range. Admission refuses
  a split executable LOAD (`SplitCode`) and the preview mirrors it.
- Review also moved the pool capacity check to the live remainder of the
  image's capacity, tied the dispatcher to the owner that built it, and
  reports pool cleanup failures on every refusal path.

The implemented contract is [STARTUP_OWNERSHIP.md](STARTUP_OWNERSHIP.md).
