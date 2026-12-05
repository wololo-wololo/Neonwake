# Explicit GPU output launch profiles (#218)

`cargo build -p neonwake --features gpu --release --locked` enables composition
of the existing GPU submission/display provider. The default build and default
`startup-run` invocation remain CPU-only. GPU calls without an installed
provider stop with `unsupported-profile`.

Select offscreen capture explicitly:

```text
neonwake startup-run --deferred-stops --gpu-capture 0:rgba8-srgb:0xa0a0000000000001 --providers authored.manifest authored-input
```

The example word is authored, not a retail ABI constant. The selector consists
of a decimal device ordinal, `rgba8-srgb` or `bgra8-srgb`, and one nonzero
hexadecimal guest format word qualified by the caller. There is no automatic
device or format fallback. Unknown encodings, malformed selectors and duplicate
options are rejected; an unavailable feature or device refuses execution. The
profile is constructed inside the existing 60-second, 8-GiB contained worker.
Device startup, synchronous submissions and teardown are all inside that bound.
The guest run retains its 30-second limit; scheduler per-flush bounds do not
replace the enclosing worker deadline.

The launcher creates Scheduler (eight slots, 64 MiB retained byte budget),
Executor and Provider over the StartupOwner's canonical Memory. The dispatcher
continues checking canonical memory identity at each GPU service call, including
foreign-memory rejection. The installed binding contains only the explicit word.
Scheduler device creation requires Khronos core and synchronization validation;
it does not silently disable validation when unavailable.

## Output and ownership

Select visible Windows presentation with `--gpu-present` and the same selector
syntax. It is mutually exclusive with `--gpu-capture`; CPU mode remains the
default. The worker creates a validation-enabled WindowScreen on the session's
calling thread. No window handle or Vulkan presentation resource moves to a
guest worker, and no `Send` implementation is added. Only one guest display may
be open in presentation mode. The service's accepted-flip status remains distinct
from the host's measured retirement count; vblank timing is not implemented.

Direct and built flips copy their canonical bytes at the common ordered flip
point, then admit the owned snapshot to Display's existing Ready/Shown/Done
queue. The four-entry limit is checked before copying; full queues refuse, never
drop an accepted frame. Each frame is capped at 64 MiB. Captured vectors are
dropped after handoff instead of accumulating an unused spare pool. The screen
retains at most two staging slots; its existing swapchain/resource limits apply.
Queue metadata work is O(P squared), P <= 4, plus O(frame bytes) copying. The existing capture-copy
growth tests and queue depths 1 through 4 exercise these bounds.

The session polls the owning window at most 10 ms between waits, subject to
existing provider/device operation bounds. It touches only owned snapshots
outside canonical epochs. Closing the window requests session cancellation;
the HWND remains alive until presentation resources retire or are quarantined.
Teardown attempts both scheduler and screen finish, including after guest failure.
The five-second presentation retry deadline is checked between individually
bounded Screen operations; the enclosing worker deadline bounds the total.

Public `queued_frames`, `presented_frames` and `hidden_frames` distinguish
accepted snapshots, retired presentations and minimized-window completions.
Queued presentation alone never increments `presented_frames`. Presentation
reports zero offscreen captures; capture mode reports zero presentations.
The checked `NWRUN005` record is 512 bytes and rejects counters belonging to
another mode, completion totals above queued totals and overflow. This plumbing
does not establish that an actual game reached rendering, that its format word
is qualified, or that input and interactive cold starts work.

Win32 close handling uses an integer in the class-owned, initially zero
GWLP_USERDATA slot, not a pointer ([SetWindowLongPtrW](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowlongptrw),
[GetWindowLongPtrW](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getwindowlongptrw)).
Window ownership and destruction remain on its creation thread.

The capture profile captures completed guest buffers; it creates no window and
reports zero presented frames. Interactive-launch acceptance remains separate
(#146). Guest draws and submissions still run through the
existing decoder, executor and Vulkan scheduler; no host demonstration replaces
guest work.

Provider's common flip point serves direct calls and flips inside built command
buffers. Capture reuses the display module's canonical lease/copy path. A retained
read lease pins the registered mapping, backing and version while pixels are
copied, before later commands can overwrite them. Capture failure preserves the
previous frame and accepted flip count. Blank flips clear the last frame and have
their own counter, preserving the historical nonblank capture count.

Only linear RGBA8/BGRA8 sRGB buffers are admitted in capture mode. Bytes are kept
unchanged, with no color conversion. Attribute limits and the 64-MiB frame cap
are checked before registration/allocation. One latest frame is retained; while
replacing it transactionally, at most two frame vectors (128 MiB total) coexist.
Copy and private fingerprint cost are O(frame bytes), with no history growth.
Canonical read work is O(k log M + bytes), k <= 64 mapping pieces (the provider
currently requires a single registered mapping). Status reads copy no pixels.

Dispatcher shutdown attempts GPU finish even if another cleanup failed. Provider
Drop also attempts it when admission rejects a dispatcher before session startup.
The first finish result is sticky: a failed/unknown finish cannot become success
on Drop. Existing scheduler quarantine retains resources whose completion cannot
be proven. Capture handles retain plain copied pixels, never memory leases or
Vulkan resources.

Public output reports selected mode/encoding, device ordinal (not hardware IDs),
installed state, submission/capture/blank counts, and `gpu_cleanup` (`null` before
finish, true on success, false on failure). Guest failure and GPU cleanup are
reported independently. Private `--evidence` carries the selected word, last
frame size/version and non-cryptographic pixel fingerprint. No pixel provenance,
raw bytes or target identifiers are copied to public output. A completed protocol
still reports startup untested, including for the authored successful fixture.

## Verification

- Authored x86 guest invokes real display attribute/registration/flip and GPU
  submission services in the contained launcher. It verifies capture before a
  later CPU overwrite, normal return, guest failure and cleanup.
- Dispatcher tests verify a built flip between two writes captures the middle
  publication, exact pixels, rejected-index preservation, blank accounting,
  pre-session Drop and cleanup after guest failure.
- Provider tests compare exact backing/version/pixels at 16, 256 and 4096 bytes,
  reject busy capture and incompatible/oversized registration transactionally,
  and inject unknown native completion to prove sticky cleanup failure.
- Existing foreign-memory, accepted-prefix failure, built-flip ordering and
  display lifecycle GPU tests remain required with synchronization validation.
- Default and feature-enabled builds, debug/release suites, Clippy, mutation
  checks and repeated ordering/cleanup fixtures gate the integration.
