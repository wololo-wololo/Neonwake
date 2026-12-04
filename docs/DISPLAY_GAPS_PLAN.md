# Remaining #144 display gaps: research and plan

The first acceptance item of #144 asks for authored changing-buffer and
queued-flip tests that verify version selection and lifetime, with clean
validation on the admitted host. A post-merge audit of main `cc79ac10` found
defects that kept the item open. This page records what each one is now, what
the intended contract is, and the plan for what is left. It was written before
any runtime change in this branch. Everything here is authored and synthetic:
it does not show that the target title presents a frame or plays.

## Starting point

Two open pull requests already fix most audit findings. This branch merges both
heads unchanged and builds on them, so they should be reviewed first:

| Finding | Where it is fixed |
| --- | --- |
| Single-range capture broken by tail splitting: a buffer written through overlapping bindings showed CPU bytes or was skipped | #189 (`5391fa4b`): published writes are maximal contiguous runs |
| A walk with no hit ended presentation | #191 (`97eedaad`): only that flip is skipped (`ProducerCancelled`) |
| Memory edits left display registrations stale | #191: buffers keep their canonical backing and offset; the mapping is resolved at each capture |
| `WindowScreen` required the validation layer | #191: `WindowScreen::with_validation` takes an explicit choice |
| Contended memory edits ended the session as a coordinator failure | #191, partly: a typed `Busy` stop with no canonical change |
| Repeated `finish`, window naming, stale wait call in the docs | #191 |

A trial merge of the two is clean (`schedule.rs` is touched only by #189).

## Intended contract

From docs/GPU_SCHEDULING.md, docs/FIRST_ACCESS.md, docs/INTEGRATION_COHERENCE.md
and docs/GUEST_PRESENTATION.md:

- **One canonical identity.** A display buffer is canonical bytes: one backing
  and an offset range in it. Guest addresses, mapping handles and host copies
  are views of those bytes, never owners.
- **Ordered publication.** Submissions retire in token order. Each either
  publishes once, advancing every output backing by one version, or is
  cancelled without publishing. The observer sees each publication before any
  later one.
- **Version selection.** A flip after a submission shows the buffer's bytes at
  that submission's publication: copied from the published bytes when they
  cover the buffer, otherwise read under a lease at that moment. A flip never
  shows bytes newer than the version it reports, and never shows bytes that
  are not the buffer's canonical bytes.
- **Lifetime.** A flip completes only after the screen retires its
  presentation, in order. A host object is destroyed only after every use of
  it is known to have finished; unknown completion keeps everything.
- **No fabricated success.** An outcome the display cannot establish is a typed
  refusal or skip, never a frame of other bytes.

## Remaining gaps, reproduced

Each gap has an authored test that fails on the merged tree (before this
branch's runtime changes) for the stated reason.

### G1: a cancelled producer that the scheduler forgot stopped the display

The scheduler keeps the outcome of at most `MAX_WALK_OUTCOMES` (1024)
cancelled submissions. After that, `status` answers `StaleToken` for older
tokens, because it can no longer tell whether they published. The display
learns about a cancellation only through `status`, when it pumps. So if more
than 1024 walks miss between a flip's producer and the display's next pump,
the waiting flip's producer reads as `StaleToken`, and the display fails with
`Producer(StaleToken)` for the rest of the session. That is the permanent
failure #191 removed for the ordinary case. The same loss turns a cancellation
the display must stop for (`GuestStatus`, `GuestGroups`) into the wrong error.

- `display::tests::gaps::a_cancelled_producer_is_skipped_after_the_scheduler_forgets_its_outcome`
  fails with `Producer(StaleToken)`.
- `display::tests::gaps::a_cancellation_the_display_must_stop_for_is_kept_after_it_is_forgotten`
  fails with `Producer(StaleToken)` instead of `Producer(GuestStatus(1))`.

**Fix.** The scheduler tells the observer side about cancellations as they
happen, in retirement order, so the display's knowledge does not depend on how
long the scheduler keeps outcomes. A separate cancellation observer
(`Scheduler::set_cancellation_observer`) is added, so the existing publication
observer and its callers keep their meaning. `Display::cancellation_observer`
records the outcome for each waiting flip of that token: a walk outcome skips
the flip, any other cancellation stops the display with that error. The
`status` check stays as the fallback when the cancellation observer is not
installed, and `StaleToken` stays terminal there. Cost: O(W) per cancellation
for W <= 4 waiting flips, only when the observer is installed.

### G2: a buffer reached through several mappings was refused

#191 resolves a buffer's address to one mapping at each capture. A protection
change of a page inside the buffer splits its area into pieces with the same
backing and contiguous offsets, so no single mapping covers the buffer: a
`Current` flip is refused with `Memory(OutOfBounds)` and an `After` flip is
skipped, although the canonical bytes are unchanged. #191 documents this as a
limit.

- `display::tests::gaps::a_buffer_split_across_mappings_of_its_own_bytes_is_still_captured`
  fails with `Memory(OutOfBounds)`.
- `display::tests::gaps::split_buffers_refuse_holes_other_bytes_and_too_many_pieces`
  fails because a piece of the same backing at another offset is reported as
  `OutOfBounds` instead of `Stale`.

**Fix.** Resolve the buffer's range piece by piece: each piece is the mapping
that holds the next byte, leased for reading without waiting. Every piece must
name the registered backing at the offset that continues the previous piece.
Read leases of one backing coexist and exclude writers, so all pieces read one
version. A hole stays `OutOfBounds`, other bytes stay `Stale`, and a piece the
CPU cannot read is refused with `Permission`, never read around. At most
`MAX_PIECES` (64) mappings per capture; more is `Capacity`. Cost: O(k log M)
for k <= 64 pieces and M mappings, plus one small vector of leases per capture.
Registration resolves the same way, so a buffer can also be registered while
split.

### G3: dropping a screen after finished presentations leaked everything

`WindowScreen::drop` keeps the window, surface and device when the GPU is not
known to be idle. It decides that from a flag that only `retire`, `wait` and
`finish` refresh. A screen dropped after its presentations finished, but before
anyone called `retire` or `finish`, is treated as busy, and every object is
leaked until the process exits.

- `screen::tests::dropping_after_finished_presentations_releases_the_device`
  (hardware) fails: the drop leaks.

**Fix.** Before deciding, `Drop` retires what has finished, with the same
non-waiting checks as `retire`: the timeline value has been reached and the
present fence has signaled. Anything still unknown is kept, as before. No
wait is added to `Drop`.

### G4: a failed swapchain image query left a swapchain without images

`recreate` stores a new swapchain before querying its images, so teardown
destroys it if the query fails. It clears `stale` only after the query, but
`stale` can already be false, for a replacement made only to change the byte
order. The next frame then skips replacement, acquires an image, finds no image
for it and quarantines the device.

- `screen::tests::a_failed_image_query_replaces_the_swapchain_at_the_next_frame`
  (hardware, with an injected failure of the image query) fails: the second
  frame quarantines the screen.

**Fix.** Mark the swapchain stale before the query, so a failed query is
followed by a replacement. A test-only fault point is added for the query.

## Findings not changed here

- **A skipped flip updates the current slot.** This is the guest contract, not
  a defect. The guest's flip completed, so its buffer is the guest's current
  buffer and the previous one is free to render into. The host shows a copy of
  the previous frame, so freeing that slot is no hazard. docs/GUEST_PRESENTATION.md
  already says a skipped flip shows nothing new while the guest sees it
  complete.
- **Memory edits while the GPU holds a snapshot.** No current or proposed path
  reaches this. The coordinator runs GPU work in exclusive phases that publish
  and drain before services run. The GPU services in draft #201 (#141/#142)
  execute each submission synchronously inside the service call and complete
  it before returning. The required behaviour (versioned mapping tables and
  deferred backing release) changes the memory contract and belongs to #131
  and #142. #191's ignored open-limit test keeps stating it.
- **Hardware out-of-date retry.** It depends on the present fence still
  signaling after `VK_ERROR_OUT_OF_DATE_KHR`, as `VK_EXT_swapchain_maintenance1`
  specifies. No local run has produced out-of-date. A missing signal reaches
  the bounded wait and quarantines, which is safe.
- **Two display models.** The GPU services in draft #201 keep their own flip
  record in `nw_vulkan::provider`. It is synchronous, never presents, and still
  keys buffers by mapping identity, so an unrelated protect or unmap of the
  same mapping makes a flip `StaleBuffer`. Connecting provider flips to
  `Display` and `WindowScreen` is the next integration step for #141/#142/#144.
  It is not done here, because #201 is an unmerged draft.

## Validation plan

- `cargo fmt --check`; Clippy with `-D warnings` for all targets on Windows and
  `x86_64-unknown-linux-gnu`.
- Windows workspace tests in debug and release.
- Explicit hardware suites (`nw-vulkan`, `nw-replay`, `--include-ignored`,
  one thread) on the RTX 5090 with `VK_LOADER_LAYERS_DISABLE=~implicit~`,
  `VK_LAYER_PATH` set to the SDK's layer manifests and Khronos synchronization
  validation on; every hardware test asserts zero messages. A run that fails
  setup because the layer is missing does not count.
- Compiled mutations of each fix, each caught by its test.
- 100 fresh processes of the new tests per profile.
- Independent source, cost and unsafe review; findings fixed in new commits.

## Outcome

All four gaps are fixed, and each reproduction now passes for the stated
reason. Review fixes:

- a cancellation is recorded before the observer is called;
- the exact `MAX_PIECES` boundary is tested;
- a dropped readback screen does not download frames it discards.

The evidence is in the Validation section of
[GUEST_PRESENTATION.md](GUEST_PRESENTATION.md). The second acceptance item of
#144, an actual title-owned frame, stays open. It needs #141/#142 to drive
`Display` and the title's startup (L3).
