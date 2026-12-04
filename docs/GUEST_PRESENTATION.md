# Guest presentation (#144)

This turns completed guest color buffers into presented frames. A flip ordered
after a GPU submission shows the exact bytes that submission published, and
holds them until the flip retires. The research and plan are in
[GUEST_PRESENTATION_PLAN.md](GUEST_PRESENTATION_PLAN.md).

This is the presentation side of the display path. It does not decode guest
display calls (#141) or guest command buffers (#142), and it has not presented
a frame of the target title. All evidence here comes from authored work.

## Handing over a completed buffer

`Scheduler::set_observer` installs one observer. Every path that publishes calls
it: `poll`, `cpu_readmission` and `finish`. It is called once for each
submission whose outputs were published, in submission order, after that
publication and before any later one. It receives a `Published` value:

- the submission's token;
- each output backing with the canonical version this publication created
  (the admission version plus one, because a version-checked publication
  advances its backing exactly once);
- the bytes it wrote, as maximal contiguous runs, each a canonical backing
  offset and its bytes. A range written through several overlapping or adjacent
  bindings is one run, so a buffer the submission wrote completely is always
  covered by a single run.

The written bytes are exactly the backing's bytes at that version, whatever a
CPU writer does afterwards. Backing versions count every write to any part of a
backing, so a version alone cannot tell whether a frame's own bytes changed.

`Scheduler::set_cancellation_observer` installs a second observer. It is called
once for each submission cancelled without publishing because of its walk or
guest outcome, with the token and the error, in retirement order with the
publications. `status` keeps only the last 1024 cancelled outcomes and then
answers `StaleToken`. The cancellation observer reports every cancellation
that retires while it is installed, however late the display looks; install it
before any flip waits for a producer, as for the publication observer.

## Display model

`nw_vulkan::display::Display` has no unsafe code and is cross-platform. One
caller owns it through `&mut self`, and it shares a small locked inbox with its
observer. The model itself never waits.

- **Registration.** There are 16 slots and 4 attribute groups. A group's
  `Attributes` give the byte order (`Bgra8Srgb` is packed A8R8G8B8, and
  `Rgba8Srgb` is packed A8B8G8R8), the tiling, the width, the height and the pitch
  in pixels. Each buffer is `pitch * height * 4` bytes of one canonical
  backing at contiguous offsets. Its backing and offset are recorded at
  registration. Each capture resolves the address again, piece by piece: each
  piece is the mapping that holds the next byte, and it must name that backing
  at the offset that continues the previous piece. So edits of other pages do
  not affect a buffer, and neither does a protection change inside it, which
  splits it across mappings of the same bytes. If part of the address is
  unmapped (`Memory(OutOfBounds)`), names other bytes (`Stale`) or cannot be
  read (`Memory(Permission)`), the flip is refused or skipped. Each piece is
  leased before its backing is compared, so a piece of another backing that a
  publication or CPU writer holds reads as `Memory(Busy)` until it is released,
  and as `Stale` after. A buffer reached
  through more than `MAX_PIECES` (64) mappings is refused with `Capacity`.
- **Refusals at registration.** Tiled layouts, a pitch below the width, extents
  above 8192, buffers over 64 MiB, occupied slots and a full group table are
  refused. So are buffers that share canonical bytes with another registered
  buffer, including through another mapping of the same backing. While a
  publication or a CPU writer owns a buffer's backing, registration is refused
  with `Memory(Busy)` and changes nothing.
- **Changing groups.** `change_attributes` applies to flips queued after it. It
  checks overlap again, including between the group's own buffers.
  `unregister` refuses a group whose buffers are queued or on screen.
- **Flips.** A `FlipRequest` names a slot, or `None` for a blank frame, an
  opaque argument and a source:
  - `FlipSource::Current` reads the buffer once, under a read lease, when the
    flip is queued. While a scheduler publication owns the buffer's backing,
    including one that writes other bytes of it, the read returns
    `Memory(Busy)` and the flip is refused unchanged. The caller can queue it
    again after the next scheduler poll.
  - `FlipSource::After(token)` waits for that submission. The observer captures
    the frame at its publication. A buffer that one written range covers is
    copied from the written bytes, at the version they created. Any other
    buffer, for example one the submission did not write, is read under a lease
    at that moment. Every earlier submission has published by then and no later
    one has, so the read shows the buffer as of that submission, plus any CPU
    writes since, as a console's scanout would.
  - A flip after a submission that has already published is refused with
    `MissedPublication`, because its bytes were not captured. A waiting flip
    whose submission published while the observer was not installed fails the
    display with `MissedPublication`.
  - `display.cancellation_observer()` records each waiting flip whose
    submission is cancelled, when the scheduler cancels it. Without it, the
    display learns about a cancellation from `status` when it pumps, which
    fails the display with `Producer(StaleToken)` once the scheduler has
    forgotten the outcome.
- **Skipped flips.** If a frame cannot be captured, the flip completes as
  `Outcome::Skipped` with the reason, and nothing is presented for it. This
  happens when a buffer that no written range covers is held by a CPU writer at
  the publication. Only that flip is affected; later flips continue.
  `FlipStatus::skipped` counts these.
- **Queue.** At most 4 flips are pending. A full queue is refused, never waited
  on. The console's real depth is not known.
- **Showing frames.** `pump` passes captured frames to the screen in queue order.
  A flip that still waits for its producer holds back every later flip. Later
  guest writes cannot change a captured frame. A screen that answers "not now"
  is offered the same frame on a later `pump`.
- **Completion.** A flip completes only after the screen retires its
  presentation, or reports it hidden, or it is skipped, and only after all
  earlier flips have completed. Completing a flip updates the status: the
  completed count, the presented, hidden and skipped counts, the current slot
  and the last argument. It then records an event; 64 events are kept and older
  ones are counted as dropped. The slot that was on screen before becomes free
  at that point.
- **Buffer use.** `in_use(slot)` is true while a flip of the slot is pending or
  the slot is on screen. This is the guest's "safe for rendering" condition.
- **Failures.** A failure of the producer, the screen or the observer contract
  is kept and ends admission. Flips that have not completed never report
  completion. `finish` times out while flips are pending. After any failure it
  still asks the screen to finish what it queued; a screen whose state is
  unknown refuses and keeps its resources.

## Window screen

`nw_vulkan::screen::WindowScreen` implements `Screen` on Windows. It opens its own
window and its own device, which needs `VK_EXT_swapchain_maintenance1` present
fences. Validation is an explicit choice: `WindowScreen::new` enables the
Khronos validation layer, as tests and diagnostics need, and
`WindowScreen::with_validation` takes `Validation::Enabled` or
`Validation::Disabled`, so a host without the layer can present.
`WindowScreen::validation` reports the choice the instance was created with;
without validation no message can be reported. It presents with FIFO and UNORM
swapchain images in the sRGB color space. The guest's sRGB-encoded bytes are
copied unchanged, so they reach the display as encoded.

- **Slots.** Two frames can be in flight. Each slot has a reusable staging
  buffer, a staging image that exists only for scaled frames, an acquire
  semaphore, a render semaphore and a present fence. A slot, and its flip,
  retires only when the timeline has reached its submission and its present
  fence has signaled. Retirement is checked in show order and never waits.
- **Acquiring.** Images are acquired with a zero timeout. If none is free, the
  screen answers "not now" and nothing changes; the frame's staging copy is
  kept, so offering it again does not copy it again.
- **Copying.** A frame of the window's size and the swapchain's byte order is
  copied straight into the swapchain image, with the buffer row length set to
  the pitch. Any other frame is copied to the staging image and then blitted.
  The blit is centered and keeps the aspect ratio, with black borders.
  Converting between byte orders through the blit is not claimed to be
  byte-exact.
- **Swapchain format.** The swapchain takes the first frame's byte order when
  the surface supports it. It follows a different byte order only when it is
  replaced anyway, or after 8 consecutive frames in that order. Frames that
  alternate between byte orders are converted by the blit and never replace it.
- **Replacing the swapchain.** It is replaced when the window size changes,
  after an out-of-date or suboptimal result, or for the byte order as above.
  Before that, every slot waits for its submission and its present fence, so the
  old swapchain is never destroyed while it is in use. An out-of-date
  presentation still runs its semaphore wait and fence. The slot waits for both,
  is freed without reporting the flip, and the frame is tried again, up to four
  times. After that the screen answers "not now", and the frame is tried again
  on a later `pump`.
- **Waiting.** `show` waits for the GPU only while replacing the swapchain or
  recovering from an out-of-date presentation, each bounded by the device
  timeout. Nothing else in the screen waits.
- **Minimized window.** A window with no area completes flips as `Hidden`
  without presenting anything.
- **Dropping.** Dropping the screen first retires presentations in show order,
  without waiting, while each one's timeline value has been reached and its
  present fence has signaled; it stops at the first that has not. It then
  releases everything if no presentation remains and the device timeline has
  reached its last submission, and otherwise keeps every object until the
  process exits. Readback images of frames retired this way are not
  downloaded.
- **New swapchain images.** A swapchain is stale until its image query
  succeeds, so a failed query is followed by another replacement, never by a
  frame on a swapchain without images. This matters to callers that drive the
  screen directly: through `Display`, any failed `show` already stops the
  display.
- **Failures.** Any failure whose completion is unknown marks the device as
  uncertain. The device, surface and window are then kept until the process
  exits. Other failures, such as an unsupported frame size, leave the screen
  sound, and `finish` releases it.
- **Readback.** With `readback`, each presented image is also copied back and
  kept for `take_captures`, up to 16 images. This is for diagnostics only.

`Gpu::enqueue_with` adds binary semaphore waits and signals to the existing
timeline submission. `Gpu::wait` waits for a timeline value with the
standard timeout.

## Interfaces for #141 and #142

| Guest operation | Presentation call |
| --- | --- |
| Register buffers or change attributes | `register_buffers` or `change_attributes`, after #141 maps the guest format code to `PixelFormat`; unknown codes, tiling and compression metadata are refused there. `Memory(Busy)` means retry after a scheduler poll |
| CPU flip | `submit_flip` with `FlipSource::Current`. #141 maps `QueueFull`, `InvalidIndex` and `Memory(Busy)` to guest errors or retries |
| GPU-ordered flip | #142 installs `display.observer()` once with `Scheduler::set_observer`, and `display.cancellation_observer()` with `Scheduler::set_cancellation_observer`. For each flip packet it submits the work before the packet, then calls `submit_flip` with `FlipSource::After(token)` before the scheduler can publish that token. A flip queued after its submission was cancelled is refused with `ProducerCancelled`; one queued before is skipped |
| Scheduler progress | Any scheduler poll, then `Display::pump` |
| Flip status and events | `status()` and `take_events()`; `Outcome::Skipped` reports a flip that showed nothing |
| Wait until safe to render | Wait while `in_use(slot)` |

Not modeled here: flip rate, flip master, latency controls, vertical-blank
status, HDR, compression metadata and tiled layouts. #141 must implement or
refuse these.

## Fidelity limits

- A flip completes when its presentation's fence signals. That means the
  presentation engine has taken the image, not that it is on screen. Flips can
  complete up to the swapchain's depth ahead of the display. Frames are copied,
  so this is never a data hazard.
- Hidden flips complete at once, so a minimized window does not pace the guest.
- A skipped flip shows nothing new; the guest still sees it complete.
- A flip whose producer was cancelled without publishing, because its walk
  found no leaf or stopped at a cap, is skipped with
  `Error::ProducerCancelled`. Later flips continue. A flip queued after the
  cancellation is refused with the same error, or with
  `Producer(StaleToken)` once the scheduler has forgotten it. Every other
  producer failure,
  including a nonzero guest status or group count that the scheduler also
  cancels, stops the display for the flips already waiting on it; a flip
  queued after such a failure is refused with `Error::Producer`.

## Costs

For a frame of B bytes, on P <= 4 pending flips and W <= 4 waiting flips:

- **Capture.** One copy of B bytes, from the written range or under leases.
  A capture under leases resolves k <= 64 mapping pieces in O(k log M) for M
  mappings, and holds one small vector of k leases while it copies. Pixel
  vectors of shown frames are reused, and at most 4 are kept.
- **Cancellation observer.** O(W) per cancelled submission for W waiting
  flips, and nothing when it is not installed.
- **Observer.** O(W * (O + R)) per publication (where W <= 4) for W waiting flips,
  O output backings and R written ranges, plus one copy per captured frame. The
  scheduler builds the written-range list only when an observer is installed.
- **Queue work.** `submit_flip` takes O(1) plus the capture, and `pump` takes
  O(P) per retired, captured or shown flip.
- **Registration.** O(S^2) overlap checks, where S <= 16 slots, and the read
  leases of each buffer's mapping pieces, released at once.
- **Presenting.** One host copy of B bytes into staging, and one GPU copy, or one
  copy and one blit.
- **Allocations.** A slot's staging buffer is replaced when its frame size
  changes, and its staging image when the scaled size or format changes. The
  replaced ones are freed at once, because the slot is idle. Frames that
  alternate between sizes therefore reallocate staging on each change, but the
  number of live objects stays bounded. Each presentation allocates one command
  buffer, which is freed when its slot retires. With readback, it also
  allocates one buffer of the window's size.
- **Memory.** Live memory is at most 4 captured frames and 4 reusable pixel
  vectors, so 8B (512 MiB at the 64 MiB limit), plus 2 staging buffers and 2
  staging images.

Measuring frame-time costs, and a zero-copy path from a GPU-resident
representation, are performance work (#13/#15).

## Validation

Measured on source revision `d4d73a8f`. It contains main `cc79ac10`, #189
(`5391fa4b`), #191 (`97eedaad`) and the fixes in
[DISPLAY_GAPS_PLAN.md](DISPLAY_GAPS_PLAN.md). That plan also records the
earlier per-revision runs. Windows 11, RTX 5090, driver 617.42, Vulkan SDK
1.4.363.1, implicit layers disabled (`VK_LOADER_LAYERS_DISABLE=~implicit~`),
and `VK_LAYER_PATH` set to the SDK's layer manifests. Khronos validation and
synchronization validation are on, and every hardware test asserts zero
messages.

- **Formatting and lints.** `cargo fmt --check` passes. Clippy with
  `-D warnings` passes for all targets on Windows and on
  `x86_64-unknown-linux-gnu`.
- **Workspace tests.** `cargo test --workspace --locked`, debug and release:
  each 1501 passed, 0 failed, 115 ignored by default. Main has 1485 passed.
- **Explicit GPU suites.** `cargo test -p nw-vulkan -p nw-replay -- --include-ignored --test-threads=1`:
  239 passed and 0 ignored, in debug and in release. That includes 15 window
  screen tests, 8 presentation-check tests and every display test.
- **Replay and status.** `neonwake replay fixtures/synthetic/compute-alias.nwfix`
  and `neonwake --status` pass.
- **Mutations.** 14 compiled mutations of the gap fixes are caught by their
  tests: 5 for cancellation reports, 6 for split buffers, and 1 each for the
  recording order, the screen drop and the stale swapchain. The restored tree
  passes. Mutations of the earlier fixes are recorded in this page's history
  and in AUDIT_175_FIXES.md.
- **Stress.** 100 fresh processes per profile ran the 9 new tests, including
  the two hardware screen tests: 900 passes in debug and 900 in release, with
  no failures. Source and executable hashes were unchanged.
- **Excluded runs.**
  - One debug GPU-suite run at the earlier revision `25e3ef30` ended with an
    access violation in `nw-vulkan --test guest`, during
    `partial_waves_match_independent_expectations`. That binary does not
    contain this branch's changes: its fault point is compiled only into the
    library's own unit tests. Five single runs and three full runs of the same
    executable passed, and so did both final GPU suites. The cause is unknown;
    the log is kept with the local evidence.
  - One release workspace run stopped because the drive that holds `TEMP` was
    full (OS error 112). It was rerun with `TEMP` on another drive.
- **Independent review.** A separate review approved the four fixes. Its
  findings were fixed in later commits: the piece limit is now tested exactly,
  a cancellation is recorded before its observer runs, a dropped screen
  skips readback downloads, and the documentation was corrected.

## Not yet shown

- An actual target-title frame. That needs #142 and the title's startup. The
  issue's second acceptance item stays open.
- Hardware out-of-date, suboptimal and not-ready results. The local runs did not
  produce them; only the code paths and the resize recreation were exercised.
- A second GPU vendor, other window systems, exclusive fullscreen and HDR.
- Byte-exact output when converting between byte orders.
