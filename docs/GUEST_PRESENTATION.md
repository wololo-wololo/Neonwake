# Guest presentation (#144)

This turns completed guest color buffers into presented frames. It holds the
exact canonical version a flip names until the flip retires. The research and
plan are in [GUEST_PRESENTATION_PLAN.md](GUEST_PRESENTATION_PLAN.md).

This is the presentation side of the display path. It does not decode guest
display calls (#141) or guest command buffers (#142), and it has not presented
a frame of the target title. All evidence here comes from authored work.

## Handing over a completed buffer

`Scheduler::poll_observed` calls an observer once for each submission whose
outputs it published. It passes the submission's token and, for each output
backing, the canonical version that this publication created. The version is the
admission version plus one, because a version-checked publication advances its
backing exactly once. The observer runs after that publication and before any
later one, so a lease taken inside it reads exactly that version, unless a CPU
writer has changed the backing in between. `poll` is `poll_observed` with an
observer that does nothing.

## Display model

`nw_vulkan::display::Display` has no unsafe code and is cross-platform. One
caller owns it through `&mut self`. Nothing in it waits or blocks.

- **Registration.** There are 16 slots and 4 attribute groups. A group's
  `Attributes` give the byte order (`Bgra8Srgb` is packed A8R8G8B8, and
  `Rgba8Srgb` is packed A8B8G8R8), the tiling, the width, the height and the pitch
  in pixels. Each buffer is `pitch * height * 4` bytes and must lie inside one
  live mapping.
- **Refusals at registration.** Tiled layouts, a pitch below the width, extents
  above 8192, buffers over 64 MiB, occupied slots, a full group table and
  overlapping buffers are refused.
- **Changing groups.** `change_attributes` applies to flips queued after it.
  `unregister` refuses a group whose buffers are queued or on screen.
- **Flips.** A `FlipRequest` names a slot, or `None` for a blank frame, an
  opaque argument and a source:
  - `FlipSource::Current` reads the buffer once, under a read lease, when the
    flip is queued. While a scheduler publication owns the backing, the read
    returns `Memory(Busy)` and the flip is refused unchanged. The caller can
    queue it again after the next scheduler poll.
  - `FlipSource::After(token)` waits for that submission. `Display::observe`,
    called from the scheduler's observer, reads the buffer at the version that
    submission published. It refuses the frame in three cases: the backing is
    not one of the submission's outputs (`NotProduced`), the version differs
    (`Stale`), or the submission had already published or published without
    being observed (`MissedPublication`).
- **Queue.** At most 4 flips are pending. A full queue is refused, never waited
  on. The console's real depth is not known.
- **Showing frames.** `pump` passes captured frames to the screen in queue order.
  A flip that still waits for its producer holds back every later flip. Later
  guest writes cannot change a captured frame.
- **Completion.** A flip completes only after the screen retires its
  presentation, or reports it hidden, and only after all earlier flips have
  completed. Completing a flip updates the status: the completed count, the
  presented and hidden counts, the current slot and the last argument. It then
  records an event; 64 events are kept and older ones are counted as dropped.
  The slot that was on screen before becomes free at that point.
- **Buffer use.** `in_use(slot)` is true while a flip of the slot is pending or
  the slot is on screen. This is the guest's "safe for rendering" condition.
- **Failures.** A failure of the producer, the capture or the screen is kept and
  ends admission. Flips that have not completed never report completion.
  `finish` times out while flips are pending. After a failure that did not come
  from the screen, it still waits for what the screen already queued.

## Window screen

`nw_vulkan::screen::WindowScreen` implements `Screen` on Windows. It opens its own
window and its own validated device, which needs `VK_EXT_swapchain_maintenance1`
present fences. It presents with FIFO and UNORM swapchain images in the sRGB
color space. The guest's sRGB-encoded bytes are copied unchanged, so they reach
the display as encoded.

- **Slots.** Two frames can be in flight. Each slot has a reusable staging
  buffer, a staging image that exists only for scaled frames, an acquire
  semaphore, a render semaphore and a present fence. A slot, and its flip,
  retires only when the timeline has reached its submission and its present
  fence has signaled. Retirement is checked in show order and never waits.
- **Copying.** A frame of the window's size and the swapchain's byte order is
  copied straight into the swapchain image, with the buffer row length set to
  the pitch. Any other frame is copied to the staging image and then blitted.
  The blit is centered and keeps the aspect ratio, with black borders.
  Converting between byte orders through the blit is not claimed to be
  byte-exact.
- **Swapchain format.** The swapchain uses the frame's byte order when the
  surface supports it.
- **Replacing the swapchain.** It is replaced when the window size or byte order
  changes, or after an out-of-date or suboptimal result. Before that, every slot
  waits for its submission and its present fence, so the old swapchain is never
  destroyed while it is in use. An out-of-date presentation still runs its
  semaphore wait and fence. The slot waits for both, is freed without reporting
  the flip, and the frame is tried again from its staging copy, up to four
  times.
- **Minimized window.** A window with no area completes flips as `Hidden`
  without presenting anything.
- **Failures.** Any failure whose completion is unknown marks the device as
  uncertain. The device, surface and window are then kept until the process
  exits.
- **Readback.** With `readback`, each presented image is also copied back and
  kept for `take_captures`, up to 16 images. This is for diagnostics only.

`Gpu::enqueue_with` adds binary semaphore waits and signals to the existing
timeline submission. `Gpu::wait_value` waits for a timeline value with the
standard timeout.

## Interfaces for #141 and #142

| Guest operation | Presentation call |
| --- | --- |
| Register buffers or change attributes | `register_buffers` or `change_attributes`, after #141 maps the guest format code to `PixelFormat`; unknown codes, tiling and compression metadata are refused there |
| CPU flip | `submit_flip` with `FlipSource::Current`. #141 maps `QueueFull`, `InvalidIndex` and `Busy` to guest errors |
| GPU-ordered flip | #142 submits the work before the flip packet, then calls `submit_flip` with `FlipSource::After(token)` before polling |
| Scheduler progress | `poll_observed` with an observer that calls `Display::observe`, then `Display::pump` |
| Flip status and events | `status()` and `take_events()` |
| Wait until safe to render | Wait while `in_use(slot)` |

Not modeled here: flip rate, flip master, latency controls, vertical-blank
status, HDR, compression metadata and tiled layouts. #141 must implement or
refuse these.

## Costs

For a frame of B bytes, on P <= 4 pending flips:

- **Capture.** One read of B bytes. The pixel vectors of shown frames are reused,
  and at most 4 are kept.
- **Queue work.** `submit_flip` and `observe` take O(P), and `pump` takes O(P)
  per retired or shown flip.
- **Registration.** O(S^2) overlap checks, where S <= 16 slots.
- **Presenting.** One host copy of B bytes into staging, and one GPU copy, or one
  copy and one blit.
- **Allocations.** The staging buffer and image are allocated only when a
  slot's frame size or format changes. The replaced ones are freed at once,
  because the slot is idle. Each presentation allocates one
  command buffer, which is freed when its slot retires. With readback, it also
  allocates one buffer of the window's size.
- **Memory.** Live memory is at most 4 captured frames, plus 2 staging buffers
  and 2 staging images.

Measuring frame-time costs, and a zero-copy path from a GPU-resident
representation, are performance work (#13/#15).

## Validation

<!-- validation-results -->

## Not yet shown

- An actual target-title frame. That needs #142 and the title's startup. The
  issue's second acceptance item stays open.
- Hardware out-of-date and suboptimal presentations. The local runs did not
  produce them; only the code path and the resize recreation were exercised.
- A second GPU vendor, other window systems, exclusive fullscreen and HDR.
- Byte-exact output when converting between byte orders.
