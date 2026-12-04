# Guest presentation plan (#144)

Research and plan for presenting completed guest color buffers. The implemented
contract and its evidence are in [GUEST_PRESENTATION.md](GUEST_PRESENTATION.md).

## What must be true

A guest flip must show the exact canonical bytes the guest asked for: either the
buffer as it is when the flip is queued, or the version that the GPU work ordered
before the flip produces. Later guest writes must not change a queued frame. A
flip may be reported complete only after its presentation has retired, and a
buffer stays in use until a later flip has replaced it on screen. Out-of-date and
suboptimal swapchains, resizing, a minimized window, a lost device and buffer reuse
must never show a stale or wrong image or retire anything early.

## Research

Sources are leads only. No code was copied; licences are noted for that reason.

- Public SDK stubs (ps5-payload-dev/sdk at `6dfb63e8`, GPL-3.0) declare only symbol
  names: display open/close, buffer attributes and registration (including newer
  "2" variants), flip submission, flip status and flip events, plus a GPU
  command-buffer flip packet in the graphics driver library.
- Two open-source emulators (GPL-2.0-or-later and MIT) and one homebrew program
  measured on hardware (LGPL-2.1-or-later) agree on these semantics:
  - 16 buffer slots and 4 attribute groups; registration refuses occupied slots,
    a full group table and a pitch smaller than the width. Pitch is in pixels.
  - Tiling 0 is the console's tiled layout and 1 is linear. The tiled layout is not
    publicly specified.
  - The two 8-bit sRGB formats, A8R8G8B8 (bytes B, G, R, A) and A8B8G8R8 (bytes R,
    G, B, A), are the first ones needed. 10-bit, FP16 and YCbCr formats exist.
  - A flip names a slot or -1 for a blank frame, and carries an opaque 64-bit
    argument that the flip status and flip event report back. A full flip queue is
    an error; the real depth is not known (sources differ: 2 or more than 16).
  - A GPU-ordered flip is queued when the command processor reaches it, after the
    earlier work in that command buffer. The guest waits for a buffer to become
    "safe for rendering" before drawing into it again.
  - Each slot's label is set while the buffer is queued or on screen and cleared
    when a later flip replaces it. A buffer is therefore free only after a later
    flip completes, not when its own flip completes.
  - The flip status holds the completed flip count, the last argument (initially
    -1), the current buffer (initially none) and pending counts. On completion the
    status changes first, then events fire, then the previous buffer is released.
- Vulkan WSI ([spec](https://docs.vulkan.org/spec/latest/chapters/VK_KHR_surface/wsi.html)):
  - Out-of-date means no image was acquired, and the swapchain must be recreated.
    Suboptimal still presents. A rejected presentation still runs its semaphore waits.
  - Without a present fence, a semaphore waited on by a presentation can only be
    reused after that image is acquired again. With `VK_EXT_swapchain_maintenance1`,
    a present fence signals, in present order, once the presentation's queue
    operations are done. After that, its wait semaphores may be reused, and once
    all of a swapchain's present fences have signaled the swapchain may be destroyed.
  - FIFO is the only mode every implementation supports, and it matches a flip
    queue that shows one frame per vertical blank.
- Existing Neonwake code: the scheduler (#22) publishes GPU output to canonical
  memory with one version increment per backing per publication, and serializes
  writers of a backing. The presentation check (#41) already handles resizing,
  minimizing, present fences and unknown completion, but only for host clears.

What remains unknown: which formats, tiling and pitch the target title registers,
the real queue depth, the flip-mode values, the compression metadata of the newer
registration call, the GPU flip packet's encoding and the timing of flip events.
These need the decoded calls (#141), guest submissions (#142) and startup (#16).

## Interface with #141 and #142

The presentation side owns the typed request and its contract, not the guest calls.

- #141 decodes the guest's display calls and maps them to `Display`: register and
  unregister buffers with typed `Attributes`, change attributes, submit flips,
  read the flip status, take completion events, and ask whether a slot is in use.
  It maps guest pixel-format codes and refuses unknown ones.
- #142 turns guest command buffers into scheduler submissions. For a GPU-ordered
  flip it queues a flip with `FlipSource::After(token)` for the submission that
  ends at the flip packet, before polling the scheduler. The display's observer,
  installed once with `Scheduler::set_observer`, captures the frame at that
  submission's publication, on every path that publishes.

## Plan

1. The scheduler reports each publication through an observer, with every output
   backing and the canonical version that publication created. It runs after the
   publication and before any later one, so the observer reads exactly that version.
2. A cross-platform model with no unsafe code holds registration, the bounded flip
   queue and in-order completion. A flip's bytes are captured once, under a read
   lease, at its exact version. A wrong backing, a different version, or a
   publication nobody observed is refused explicitly. Completion follows the
   console's order: status, then events, and the previous buffer is released.
3. A Vulkan screen presents captured frames. It reuses per-slot staging memory,
   uses one acquire and one render semaphore per frame in flight, and a present
   fence per presentation. A frame retires only when both its copy and its
   presentation fence have signaled. When the frame matches the window size and
   format, it is copied straight into the swapchain image. Otherwise it is scaled
   with a blit, keeping its aspect ratio. A window with no area completes flips as
   hidden. Device loss and unknown completion quarantine all resources.
4. Tests: model tests for version selection, ordering, buffer lifetime and
   refusals. Hardware tests drive the scheduler and the screen together, read
   back every presented image and run with validation and synchronization
   validation.

The independent review changed two parts of this plan. The observer moved into
the scheduler, because CPU readmission and shutdown publish without a caller's
poll. And the observer captures from the bytes the publication wrote, because
backing versions are per backing: a CPU write to any other bytes of the backing
would otherwise look like a stale frame.

Not in scope: tiled layouts, other pixel formats, flip rate and latency controls,
HDR output, compression metadata, decoding guest calls or packets, and presenting
an actual title frame. That last item needs #142 and the title's startup.
