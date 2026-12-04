# Fixes for the audit of the #175 integration

An audit of main `cc79ac10` (the integration of #128, #129, #131, #138 and #144)
found the defects below. This page records, for each one, the intended behaviour
established from the existing code and contracts, and the planned fix. It is
written before the code changes. Each fix comes with a test that fails without
it. Everything here is authored and synthetic: nothing in it shows that the
target title starts, presents a frame or plays.

Three other findings are fixed in separate open pull requests and are not
touched here: the network issuer check (#188), the `VirtualQuery`
foreign-mapping test (#187), and display capture of a buffer that overlapping
write bindings published as several ranges (S1, #189).

## Loader and startup record

### A2: the absent-weak zero patch test proved nothing

**Intended behaviour.** An absent weak reference that one supplied module proves
absent is linked by writing zero to each of its relocation targets
(docs/ATTRIBUTE_WEAK_POLICY.md). The test must show that the write happened.

**Defect.** The authored fixture fills every relocation target with zero, so a
linker that skipped the write would still read zero. A mutant that skips
all-zero patch writes survives every weak test.

**Fix.** The fixture builder takes the byte that fills relocation targets. The
weak tests fill them with a nonzero sentinel, and check that every absent-weak
target reads zero after linking. The skip-zero-writes mutant must then fail.

### A3: an unlisted attribute refusal could panic the worker

**Intended behaviour.** The startup record encodes every attribute refusal
as a code. Adding a refusal kind must not compile until it has a code.

**Defect.** `AttributeGate::code` looks the refusal up in a table and panics
when it is missing. A new `attributes::Error` variant would therefore crash the
contained worker instead of producing a typed record.

**Fix.** Restore an exhaustive `match` from refusal to code, so that a new
variant does not compile without a code. A compile-time check ties the match to
the decode table, so that every table entry encodes to its own position.

## Guest presentation

### S2: a walk without a hit ended presentation

**Intended behaviour.** A submission whose walk finds no leaf, or stops at its
cap, is the answer to its query. Its batch is cancelled without publishing, and
the scheduler and memory stay usable (docs/GPU_SCHEDULING.md). A flip that waits
for it therefore has nothing new to show. Other producer failures stay terminal.

**Defect.** `Display::collect` turned every producer error into a permanent
display failure, including a cancelled walk.

**Fix.** The display has its own narrow rule: only `NoHit`, `TraversalLimit`
and `TraversalDepth` skip. It completes that flip as
`Outcome::Skipped(Error::ProducerCancelled(e))` and keeps going; a flip queued
after the cancellation is refused with the same error, while a flip queued
before it is skipped. The scheduler also cancels a nonzero guest status
(`GuestStatus`) and an oversized indirect group count (`GuestGroups`) without
publishing, but those mean the guest did not run as required, so they stop the
display as `Error::Producer`; otherwise one such failure would silently skip
every later frame. Device loss, unknown completion and other producer failures
stay terminal too. A forgotten outcome (`StaleToken`) also stays terminal,
because the scheduler can no longer say whether that token published. The
scheduler is unchanged.

### S4: an unrelated edit made registered buffers stale

**Intended behaviour.** A registered buffer names canonical bytes: a backing
and an offset in it. A topology edit keeps the backing, offset and protection
of unchanged parts of a split area (docs/DIRECT_MEMORY.md), but those parts get
new mappings, because each area is exactly one canonical mapping and a mapping
handle includes its range.

**Defect.** The display kept the mapping handle from registration and leased
it at every flip. After the guest protected or unmapped an unrelated page of
the same direct mapping, every flip of that buffer failed with
`StaleMapping`.

**Fix.** The display keeps the canonical identity, not the handle. At each
capture it resolves the buffer's address to the current mapping, and checks
that the backing and offset are the ones registered. If they are, the bytes are
the same canonical bytes. If the address is unmapped, or maps other bytes, the
flip refuses or skips as before. The memory provider keeps creating fresh
mappings for split pieces; giving them the old handle would need a mapping
identity that does not include its range.

**Limit (since lifted, see [DISPLAY_GAPS_PLAN.md](DISPLAY_GAPS_PLAN.md), G2).**
The capture needs one mapping that covers the whole buffer. A
buffer split across several mappings, for example by a protection change of a
page inside it, is refused with `Memory(OutOfBounds)` for a `Current` flip,
and an `After` flip is skipped unless one published write covers the buffer,
although the canonical bytes are unchanged. This is the same class of failure
as before (`StaleMapping`), not a regression. Accepting it would need each
covering mapping's backing and offsets to be checked as contiguous.

**Cost.** One more O(log M) resolve per capture, for M mappings.

### S6: the window screen always required the validation layer

**Intended behaviour.** Validation is a diagnostic setting. Results must not
depend on a hidden setting (CONTRIBUTING.md), so the choice must be explicit and
reported.

**Fix.** `WindowScreen::with_validation` takes an explicit `Validation`
choice, and `WindowScreen::validation` reports it. `WindowScreen::new` keeps
validation on for tests and diagnostics, so existing callers are unchanged.
With validation off, no layer or messenger is requested.

### Small fixes

- **N1.** A second `WindowScreen::finish` after a failed first one returned
  `Ok`. The screen now remembers the result of its teardown and returns it again.
- **N7.** docs/GUEST_PRESENTATION.md named `Gpu::wait_value`, which #175
  replaced with `Gpu::wait`, and gave the worker revision without saying so.
- **N8.** The guest window used the class and title of the old presentation
  check. Each now has its own.

## Direct memory

### S3: a contended topology edit ended the session as a failure

**What the existing contracts say.**

- Memory: map, unmap and protect refuse with `Busy` while any mapping table is
  pinned, or while the backing has a lease or a pending publication. They never
  wait implicitly for CPU or producer work (docs/MEMORY_CONTRACT.md).
- Coordinator: guest CPU work and GPU work are exclusive phases. A GPU phase
  returns the sealed epoch only after every token it submitted has published and
  the scheduler has proved itself drained (`GpuPhase::finish`). Services run only
  in a sealed epoch. So when the coordinator's own GPU work is used, a service
  edit can never meet a GPU publication or a GPU-held table. Retirement is
  already consumed before services run.
- Session driver: a call must be answered within the epoch that sealed it. There
  is no path that leaves a call unanswered and serves it again later.
- Guest ABI: the console reports no error for these calls when the GPU is busy.
  Inventing one, such as `EAGAIN`, would be a fabricated guest result.

The contention therefore comes only from an owner outside the coordinator's
protocol: a scheduler submitting on the session's memory without a GPU phase, or
a CPU lease or table that another host thread holds. That is what concurrent
CPU and GPU work (#142) would add.

**Defect.** `Vm::apply` met the `Busy` partway through its transaction. It
rolled back the aliases it had touched, giving them fresh mapping handles, and
returned the error. `edit_service` then treated it as a terminal coordinator
failure.

**Fix within the current architecture.**

- Before any canonical change, `Vm::apply` checks every alias it would remove
  with a non-waiting exclusive lease. If another owner holds one, it changes
  nothing, frees a flexible backing made for the change, and returns a refusal,
  `Refusal::Busy`.
- If `Busy` still arrives partway through, from a table pin or a race, and every
  alias is restored, the result is the same refusal. Memory matches the areas
  again: no canonical change, though the restored aliases carry new mapping
  handles. If a restore fails, the error stays terminal, as before.
- `edit_service` sees a clean outcome and refreezes normally, and the memory
  service returns `Error::Busy`, which already means "admission is closed for
  now; a later deliberate attempt may succeed".
- The session driver has no retry path, so it still aborts, and the coordinator
  ends failed with `Busy`. The change is a typed stop without side effects in
  place of a failed edit; it does not let play continue.
- `DirectRelease` is not affected in practice: it frees only memory with no
  mapping, and leases, imports and publications all need a mapping. Only a
  mapping outside the engine can stop it, as `BackingInUse`.

**Open limit.** Concurrent CPU topology edits while the GPU holds a frozen table
or a pending publication are not supported. The console allows them: the GPU
keeps its frozen view until it retires, and the CPU's edit applies to the guest
view at once. Supporting this needs versioned mapping tables that an edit can
replace while old snapshots stay readable, and backing release deferred until
the holder retires. Both change the memory contract. An ignored test states the
required behaviour, and fails today.

**Cost.** The check is O(k log M) for k removed aliases and M mappings, with no
allocation. Each probe lease is dropped at once.

## Validation

Measured at source revision `742498fe`; the commit that adds this section
changes only documentation. Windows 11, RTX 5090, driver 617.42, Vulkan SDK
1.4.363.1, implicit layers disabled (`VK_LOADER_LAYERS_DISABLE=~implicit~`).
Khronos validation and synchronization validation are on for the hardware tests,
and every one of them asserts zero messages.

- **Formatting and lints.** `cargo fmt --check` passes. Clippy with
  `-D warnings` passes for all targets on Windows and on
  `x86_64-unknown-linux-gnu`.
- **Workspace tests.** Debug and release each: 1492 passed, 0 failed, 113
  ignored by default. The ignored tests include the S3 open-limit test, which
  fails today as stated.
- **Hardware suites.** With ignored tests included: `screen::tests` 13,
  `present::tests` 8, `--test scheduling` 3 and `display::` 18 pass, none
  ignored.
- **Replay and status.** `neonwake --status` and
  `neonwake replay fixtures/synthetic/compute-alias.nwfix` pass.
- **Mutations.** 23 compiled mutations of these fixes are caught by their tests.
  Three first survived and were caught after a test was added: a foreign
  backing at the buffer's own offset (S4), a leaked backing on a probe refusal
  (S3), and refusing every late flip as cancelled (S2). Four more fail to build:
  two for the A3 code mapping and two for the shared refusal list (a refusal
  left out of the list, and two refusals given the same code).
- **Stress.** 100 fresh processes per profile run the display audit tests, the
  two screen hardware tests, the `Vm` tests and the session `Busy` test: 400
  processes and 2300 passes each in debug and release, no failures, with the
  open-limit test ignored 100 times. Test executables were unchanged by hash.

These are authored checks. They do not show that the target title starts,
presents a frame or plays.
