# GPU submission and display providers (#141)

`nw_vulkan::provider::Provider` holds the backend handlers the GPU
submission and display providers call. They run on the
[ordered executor](GPU_SCHEDULING.md#ordered-guest-submissions-142). The
handlers perform the work. Eleven abstract guest services marshal guest
arguments and records into them ([Guest services](#guest-services)). Their
shapes come from the decoded call sites of the target's display and driver
imports; binding the imports to them is the private requirement matrix's
decision ([Binding](#binding)).

## What is implemented

| Handler | Work done |
| --- | --- |
| `open_display`, `close_display`, `is_open` | Handles 1–4 (`MAX_DISPLAYS`). A closed handle stays invalid until a later open returns it. |
| `register_buffer(display, index, address, attributes)` | Checks the attributes: one of the [pixel formats](#pixel-formats), 1–8192 pixels, pitch at least the width, and a format the device can present (`supports`, else `UnsupportedFormat`). The range is pitch × height × the format's bytes per pixel. Resolves the whole range to one mapping and takes a nonblocking read lease, released at once, so the range is readable now; no lease is held while registered. Records the mapping identity. Indices 0–15 (`MAX_BUFFERS`); an occupied index is `BufferInUse`. |
| `unregister_buffer`, `attributes` | Checked against the display and index |
| `submit(queue, commands, dwords)` | Decodes the commands from canonical memory and executes them in order (`Executor::execute`). Every earlier submission has published, so this is their fetch point. Returns the submission number and its report: dispatches, transfers and interrupting releases. |
| `completed(id)` | True for every submission number returned. A submission is complete before `submit` returns. A provider-side query: no guest service exposes it, since no decoded call site asks. |
| `flip(display, index, argument)` | Accepted only for a registered buffer whose range still resolves to the mapping it was registered with: unmap or remap makes it `StaleBuffer`. A buffer a CPU writer's lease holds is `InvalidRange(Busy)`, not stale. Records the argument, the submission count before the flip and the buffer shown with its canonical backing version, which includes every earlier submission's writes. |
| `blank(display, argument)` | A flip that shows no buffer, recorded like any other flip. |
| `flip_status(display)` | Flip count and the last flip |

Errors are typed (`provider::Error`). Malformed commands fail with the
decoder's reason. Execution refusals carry the refused command's index.

### Pixel formats

Each `PixelFormat` is a little-endian memory layout, named by its channels
from the lowest address or bit, and maps to the Vulkan format that reads
the same bytes:

| `PixelFormat` | Layout | Bytes per pixel | Vulkan format |
| --- | --- | --- | --- |
| `Rgba8` | 8-bit R, G, B, A in byte order | 4 | `R8G8B8A8_UNORM` |
| `Bgra8` | 8-bit B, G, R, A in byte order | 4 | `B8G8R8A8_UNORM` |
| `Rgb10A2` | one 32-bit word: 10-bit unsigned normalized R in bits 0–9, G 10–19, B 20–29, 2-bit A 30–31 | 4 | `A2B10G10R10_UNORM_PACK32` |
| `Rgba16f` | IEEE half-float R, G, B, A in that order | 8 | `R16G16B16A16_SFLOAT` |

Vulkan names a packed format's components from the most significant bit,
so the 10:10:10:2 layout with R in the low bits is `A2B10G10R10`, not
`A2R10G10B10` (which would swap R and B). Byte-order formats are named
from the lowest address, as `PixelFormat` is.

A device can present a format when its optimal-tiling features include
`DISPLAY_FEATURES`: transfer destination (the buffer's bytes are copied
into an image of the format), blit source (that image is blitted, with
conversion, into the presentation image's 8-bit format) and transfer
source (the usage a blit source image needs). The scheduler queries each
format once, when it creates the device; `Provider::supports` reads the
answer. Vulkan requires all four formats to have these features, so a
conforming device supports every one, and the refusal is a guard.

## Guest services

`nw_exec::services::Service` has eleven GPU services. Ten call the provider
that `Dispatcher::install_gpu` installs (`gpu` feature); the debug
registration needs none. They form two catalog families, each admitted
only complete in one module/library scope: the display family, led by
`DisplayOpen`, and the submission family, led by `GpuSubmitDraw`.

`install_gpu(provider, formats)` also takes the binding's pixel-format
words: each 64-bit guest format word the attribute service accepts and the
provider format (`PixelFormat`) a buffer with it has. At most `MAX_FORMATS`
(4) distinct non-zero words; the words belong to the private binding, so
no format word or import identity is in the repository, and tests use
authored words. The call shapes themselves (argument values such as the
user, bus types, option and queue words, and record offsets) are in the
code, since the services implement them.

| Service | Signature | Work |
| --- | --- | --- |
| `DisplayOpen` | `(i32 user, i32 bus type, i32 index, u64 parameter) -> handle` | `open_display` for the system user's (0xff) main output (bus type 0), index 0, null parameter |
| `DisplayClose` | `(i32 display) -> 0` | `close_display` |
| `DisplayOutputStatus` | `(i32 display, u64 record) -> EOPNOTSUPP` | Checks the handle; never touches the record |
| `DisplaySetBufferAttribute` | `(record out, u64 format, u32 tiling, u32 width, u32 height, u32 option, u32 0, u32 0) -> 0` | Fills the attribute record |
| `DisplayRegisterBuffers` | `(i32 display, i32 set, i32 start, u64 entries, i32 count, record, u32 0, u32 0) -> 0` | `register_buffer` for each entry, all or none |
| `DisplayUnregisterBuffers` | `(i32 display, i32 set) -> 0` | `unregister_buffer` for each registered index |
| `DisplaySubmitFlip` | `(i32 display, i32 buffer or -1, i32 mode, i64 argument) -> 0` | `flip`, or `blank` for -1 |
| `DisplayFlipStatus` | `(i32 display, record out) -> 0` | `flip_status` |
| `GpuSubmitDraw` | `(submission record) -> 0` | `submit` on the graphics queue |
| `GpuSubmitCompute` | `(u32 queue, submission record) -> 0` | `submit` on the compute queue |
| `GpuDebugRegister` | `(...) -> 0` | Nothing; reads no argument |

The seventh and eighth arguments are stack slots. A `u32` argument is its
low 32 bits; the System V ABI leaves the rest undefined.

Records are little-endian and checked by the marshalling layer before the
provider runs: a null, unmapped or (for output) read-only record is
`EFAULT` for a display service, answered before the handle is checked, as
every marshalling fault is. A record of any other length than declared
is a marshalling bug and stops the session (`Host`).

- Attribute record, `ATTRIBUTE_LEN` (24) bytes, written by the attribute
  service and read by registration: the format word (`u64` at 0), then
  tiling, width, height and option (`u32` at 8, 12, 16, 20). The guest
  passes it on unread, so the layout is the repository's. The attribute
  service refuses (`EINVAL`, record unchanged) an unbound format word, a
  non-zero tiling or trailing argument, an option other than 0 or 0x20,
  and an extent outside 1–8192. The option is carried, not interpreted.
  Registration refuses a record the attribute service would not write
  (`EINVAL`), so a zeroed record registers nothing. The row pitch is the
  width: no call names a pitch.
- Registration entries, `BUFFER_ENTRY_LEN` (0x20) bytes each: the buffer's
  address (`u64`) leads the entry, and the rest is not read. Only set 0
  exists. `count` is at least 1 and `start + count` at most `MAX_BUFFERS`,
  checked before the entries are read, so at most 16 entries (512 bytes)
  are copied. An entry that fails to register drops the ones this call
  registered.
- Flip status record, `FLIP_STATUS_LEN` (0x40) bytes, written whole: the
  flip count (`u64` at 0), the last flip's argument (`i64` at 0x18, -1
  before the first), pending flips (`i32` at 0x34, always 0: a flip is
  accepted at once) and the buffer shown (`i32` at 0x38, -1 before the
  first flip and after a blank one). Timestamps (at 8, 0x10, 0x20) and the
  queue number (at 0x30) are 0: no time is modelled, and nothing is
  invented. The record has `u64` fields and an `i32` at 0x38, so the
  guest's record is at least 0x40 bytes.
- Submission record, `SUBMISSION_LEN` (16) bytes: the commands' address
  (`u64`), their length in dwords (`u32`) and a flags byte, which must be
  0; the rest is padding. The commands are not marshalled: the provider
  decodes them from canonical memory at their fetch point.

The compute queue word is `0x20 + 8n` for `n` in 0–0xff. Every compute
queue runs on the provider's one compute queue in submission order, which
is a stricter order than independent queues, never a looser one.

A call decodes its arguments through checked service access, then runs the
provider while the epoch is sealed, so no guest thread runs beside it. Each
call first checks that the provider's memory is the session's canonical
memory (`Coordinator::check_memory`). An accepted submission has published
all of its work when it is answered, so the guest reads its results on
return. When a failed submission cannot prove that none of its work is
still pending (a timed-out or failed batch), the service closes canonical
memory admission before stopping the session, as a dropped GPU phase does,
so no later publication reaches guest memory.

Answers:

| Provider result | Answer |
| --- | --- |
| Invalid display handle (never opened, closed, negative) | `EBADF` |
| Another user, bus type, index or parameter; invalid index or empty slot, set, count, bad attributes or attribute record; a format the device cannot present; a negative flip index other than -1 | `EINVAL` |
| The auxiliary output (bus type 1) | `ENODEV` |
| The output status of an open display | `EOPNOTSUPP` |
| Occupied index; buffer under a CPU writer's lease | `EBUSY` |
| Buffer unmapped or remapped since registration | `ESTALE` |
| Unmapped, empty, overflowing or forbidden buffer, entries or record | `EFAULT` |
| Display capacity | `EAGAIN` |
| Any refused submission: a bad record, flags or queue, an unreadable command buffer, a decode refusal, or a command the executor does not run (draws, unsatisfied waits, unmodelled launches, GPU-detected guest faults) | the session stops: `UnsupportedProfile` |
| Scheduler failure or timeout | the session stops: `Host`, admission closed |
| Memory failure other than the above (also in decoding or a shader fetch) | the session stops: `Memory` |
| No provider installed (or no `gpu` feature) | the session stops: `UnsupportedProfile` |
| Provider over another address space | the session stops: `StaleCapability` |

Within one canonical session the address space is frozen, so a stale buffer
arises only from a remap inside a sealed epoch; the provider tests cover its
detection, and the answer is pinned by the error table test.

### Decisions

- Decision: the services have the decoded call sites' shapes (arguments,
  widths, records and offsets), because those are proven, and nothing the
  call sites do not show is added: no submission completion query, no
  single-buffer registration. Each signature is pinned written out
  (enforced by `the_gpu_signatures_are_pinned`); a console import can only
  be bound under the catalog's exact-signature gate
  (`provider_status_signature_handlers_family_and_manifest_are_separate_gates`).
- Decision: errors are negated FreeBSD codes, success is 0 or a handle,
  because the call sites test only the sign of an answer (or zero), no call
  site shows an SCE status, and the repository's one convention needs no
  invented codes. Every error is then a small negative value in the
  declared 32-bit width and in RAX, and every success non-negative
  (enforced by
  `resource_errors_are_guest_codes_and_refused_commands_stop_the_session`,
  which pins each code, the answers asserted in
  `invalid_and_stale_resources_are_guest_errors`, and
  `every_gpu_error_is_a_small_negative_answer_and_every_success_is_not`,
  which pins the sign through each service's declared result width).
- Decision: every refused submission stops the session instead of
  answering an error, because the guest ignores a submission's answer, so
  any error code would silently drop GPU work (enforced by
  `a_refused_submission_record_or_queue_stops_the_session_before_anything_runs`,
  `a_draw_the_executor_refuses_stops_the_session_after_earlier_commands`,
  `malformed_commands_stop_the_session_before_anything_runs`).
- Decision: the debug registrations (owner and resource) are one documented
  no-op that reads no argument and answers 0, because the guest checks none
  of their answers and they register names for debugging tools, which have
  no effect here; it needs no provider (enforced by
  `a_debug_registration_answers_zero_and_touches_nothing`). Residual risk:
  their arguments are not decoded, so an output parameter, if one exists,
  is left unwritten.
- Decision: the auxiliary output answers `ENODEV` rather than opening,
  because the guest tolerates a negative answer there and nothing would
  consume a second output; opening it would fabricate a device (enforced by
  `the_display_sequence_renders_flips_and_shuts_down`).
- Decision: the output status is refused (`EOPNOTSUPP`) and its record is
  never touched, because its layout is not decoded and the guest falls
  back to a fixed mode on any non-zero answer; writing fields would invent
  them (enforced by `the_display_sequence_renders_flips_and_shuts_down`,
  `invalid_and_stale_resources_are_guest_errors`).
- Decision: the pixel-format words are the binding's, installed with the
  provider, because they are console values; the attribute service accepts
  only a bound word (enforced by
  `pixel_format_words_are_bounded_distinct_and_non_zero`,
  `the_attribute_record_carries_the_call_and_reads_back_as_provider_attributes`).
- Decision: registration is all or none, because a partial set would leave
  buffers the guest does not know it holds (enforced by
  `invalid_and_stale_resources_are_guest_errors`).
- Decision: a refused attribute call leaves the record unchanged, because
  the guest passes the record on, and a half-written one would register
  attributes it never asked for (enforced by
  `invalid_and_stale_resources_are_guest_errors`).
- Decision: a flip is accepted at once and nothing is ever pending, because
  no presentation queue is modelled; a status poll waiting for pending
  flips to drain ends at once (enforced by
  `the_display_sequence_renders_flips_and_shuts_down`,
  `a_concurrent_status_reader_sees_whole_flips_in_order`).
- Decision: the flip mode is accepted whatever its value and not
  interpreted, because it requests flip timing, which is not modelled, and
  refusing a mode would refuse a flip that can be performed (enforced by
  `invalid_and_stale_resources_are_guest_errors`, which flips under two
  modes).
- Decision: two families, display and submission, each named by its first
  member, because they are separate provider groups and a scope must supply
  a family whole (enforced by
  `gpu_services_form_a_display_and_a_submission_family`,
  `every_family_is_admitted_only_complete_in_one_scope`).
- Decision: a failed submission that cannot prove its work drained closes
  memory admission, rather than entering a coordinator GPU phase, because
  the provider executes synchronously inside the sealed service epoch and a
  GPU phase would need a second epoch per call; closing admission is what a
  dropped GPU phase does with pending work, and the session stops anyway.
  This path needs a GPU timeout to reach, which no test provokes; a refused
  draw takes it with nothing pending and the session's terminal drain
  still succeeds (`a_draw_the_executor_refuses_stops_the_session_after_earlier_commands`).
- Decision: every call checks the provider's memory identity, O(1), because
  the provider binds and publishes its own memory handle and another
  address space would run over the wrong bytes (enforced by
  `a_provider_over_another_address_space_is_refused`).
- Decision: a stale buffer is `ESTALE` and a busy one `EBUSY`, because
  re-registration fixes the first and waiting fixes the second; a bad range
  is `EFAULT` like any bad guest pointer (enforced by
  `resource_errors_are_guest_codes_and_refused_commands_stop_the_session`).
- Decision: a missing provider stops the session rather than answering an
  error, because no fallback can perform the work (enforced by
  `a_call_without_a_provider_stops_the_session`, which also runs without the
  `gpu` feature, where the services stay in the catalog so a scope's
  admission does not depend on a build feature; a second install is refused
  by `a_second_provider_is_not_installed`).
- Decision: the 10:10:10:2 format is `A2B10G10R10_UNORM_PACK32`, because
  its layout puts R in the low bits and Vulkan names packed components
  from the most significant bit; `A2R10G10B10` would show R and B swapped
  (enforced by `each_format_presents_the_colors_its_layout_names`, which
  copies each format's authored guest bytes into an image of its Vulkan
  format, blits it to RGBA8 as a presentation does, and compares the
  colors the layout names on every device; swapping the components or
  reading the half floats as `UNORM` fails it).
- Decision: every buffer size is pitch × height × the format's bytes per
  pixel (4, or 8 for half floats), because the registered range must be
  the bytes a presentation reads, and nothing else in the provider or the
  services sizes a buffer (enforced by
  `a_buffer_is_pitch_times_height_times_its_formats_bytes_per_pixel`,
  `every_format_registers_at_its_own_size_renders_flips_and_reads_back`,
  which registers exactly the rows a 4 KiB mapping holds for each format
  and refuses one more, and
  `packed_and_half_float_buffers_register_at_their_size_render_and_flip`,
  where a buffer that fits at 4 bytes a pixel is `EFAULT` at 8).
- Decision: a device must have transfer destination, transfer source and
  blit source for a format with optimal tiling, because those are exactly
  the operations of the planned presentation path (copy the buffer into an
  optimal image, then blit it to the presentation image), which
  `each_format_presents_the_colors_its_layout_names` models under
  validation; sampling is not required, since that path samples nothing
  (enforced by `display_formats_need_transfer_both_ways_and_blit_source`).
  Presentation to a host window is not implemented yet; when it is,
  `DISPLAY_FEATURES` must be revisited against what it really does.
- Decision: `MAX_FORMATS` stays 4, because one word per provider format
  covers the binding's needs today; a binding that pairs several words
  (other tilings or colour spaces of one layout) with one format would
  need it raised, and the format word lookup stays O(`MAX_FORMATS`)
  (enforced by `pixel_format_words_are_bounded_distinct_and_non_zero`).
- Decision: an unsupported format is refused at registration
  (`UnsupportedFormat`, answered `EINVAL` like any refused attribute),
  not when the binding is installed or the attribute record is filled,
  because registration is the call that names the display, and so the
  device, that would hold the buffer; a refusal registers nothing
  (enforced by
  `a_format_the_device_cannot_present_is_refused_and_registers_nothing`,
  which forces one format unsupported, and
  `resource_errors_are_guest_codes_and_refused_commands_stop_the_session`).
  Support is queried once per format when the device is created, so a
  registration checks it in O(1).
- Decision: no service for tessellation ring setup, flip events, flip rate
  or buffer attribute changes, because their shapes are not decoded. This is
  an absence, not a check: `gpu_services_form_a_display_and_a_submission_family`
  pins both families' members, so adding one is a visible change.

### Binding

The services follow the decoded call sites, but the imports are bound by
the private requirement matrix: the import identities and pixel-format
words stay out of the repository. Until it binds them, a call to one of the
imports is a first-stop refusal.

A launch maps its display format words at install time: it passes
`install_gpu` one `(word, PixelFormat)` pair per word, pairing each word
with the format whose [layout](#pixel-formats) the word names. A word for
a packed 10:10:10:2 unsigned-normalized layout with R in the low bits pairs
with `Rgb10A2`; a word for four half floats, R first, pairs with
`Rgba16f`. When the binding infers a word's layout from the word's encoding
rather than from a decoded consumer of the buffer, it records the pairing
as inferred, and the first presented frame is what confirms it: a wrong
component order shows as swapped colors, not as a refusal. A word the
binding does not pair is refused by the attribute service (`EINVAL`).

The first frame also depends on work outside these services:

- Per-frame flips come from the GPU command stream: the decoded flip-submit
  call sites are at shutdown only (a blank flip). A flip packet in a draw
  command buffer is the ordered executor's to decode and run (#142/#163);
  until it does, a submission carrying one stops the session.
- Draw packets are refused by the executor (#163).
- The present loop waits on a flip event through the kernel event queue;
  flip events have no service yet.

Also not done:

- Presenting a flipped buffer in a host window (`present.rs` has the
  presentation check), vblank timing and flip-queue depth.
- Asynchronous completion and completion events.
- More than one queue of each kind.

## Costs

| Operation | Cost |
| --- | --- |
| Display and buffer lookups | O(1) |
| Format support | One device query per format at device creation; O(1) per registration |
| Opening a display | O(4) |
| Format word lookup | O(`MAX_FORMATS`) |
| Registration and flip | O(log M) for M mappings, plus one nonblocking read lease, per buffer |
| Registering `count` buffers | O(count) entries copied (at most 512 bytes) and registered |
| Unregistering a set | O(`MAX_BUFFERS`) |
| Submission | The decoder's and executor's documented costs |
| A guest service call | O(1) dispatch and identity check, plus marshalling and the call above |

Displays and buffers are fixed arrays, so nothing grows per frame.

## Tests

`crates/nw-vulkan/tests/provider.rs` runs on the GPU with validation on.

- `submissions_render_registered_buffers_that_flip_in_order`: ingests two
  authored submissions. Each shades a registered 16x8 buffer and releases a
  flag. The test checks the pixels, the completion numbers and that each
  flip comes after the submission that rendered it, with a newer backing
  version; then a blank flip shows no buffer and is counted.
- `invalid_and_stale_resources_are_refused`: invalid display handles and
  indices, bad attributes, an unmapped or too-large range, double
  registration, malformed commands, a buffer that was unmapped and then
  remapped (both stale), re-registration, a closed display (also for a
  blank flip), and display capacity.
- `every_format_registers_at_its_own_size_renders_flips_and_reads_back`:
  for each pixel format, the rows a 4 KiB mapping holds at its documented
  bytes per pixel register and one more row is refused (the
  format-specific check); then a 16x8 buffer of its size is rendered by a
  submission, read back and flipped with a newer version (format-agnostic
  steps).

`crates/nw-vulkan/src/provider_tests.rs` pins the formats:

- Without a device: `a_buffer_is_pitch_times_height_times_its_formats_bytes_per_pixel`,
  `display_formats_need_transfer_both_ways_and_blit_source` and
  `guest_bytes_take_each_formats_own_size` (the authored guest encoding).
- `each_format_presents_the_colors_its_layout_names` (GPU): every device
  reports the display features for all four formats; each format's
  authored bytes are copied into an image of its Vulkan format, blitted to
  `R8G8B8A8_UNORM` and read back as the layout's colors, within one 8-bit
  step, with no validation message.
- `a_format_the_device_cannot_present_is_refused_and_registers_nothing`
  (GPU): with one format forced unsupported, its registration is
  `UnsupportedFormat` and registers nothing; another format still
  registers.

`crates/nw-exec/src/services/dispatch_gpu_tests.rs` runs the guest
services end to end: guest threads call through a canonical coordinator
into the dispatcher and the provider, on every supported device, with
validation and synchronization validation on, and no validation message.

- `the_display_sequence_renders_flips_and_shuts_down`: the decoded order. A
  guest opens the main output (the auxiliary one is `ENODEV`, the output
  status `EOPNOTSUPP` with its record untouched), fills an attribute
  record, registers two buffers, renders one with a draw and one with a
  compute submission, reads each frame on return and flips it, then shuts
  down: a blank flip, a status poll with nothing pending, unregistration
  (twice: the second is `EINVAL`) and close. The status record is checked
  after each step.
- `invalid_and_stale_resources_are_guest_errors`: every open refusal, bad
  and closed handles on every display service, attribute refusals (the
  record stays unchanged) and registration refusals (zero, negative and
  oversized counts among them), null, unmapped and read-only records and
  entries, unmapped and oversized buffers, all-or-none registration,
  double registration, bad flip indices, flips under two modes, another
  set, and display capacity.
- `packed_and_half_float_buffers_register_at_their_size_render_and_flip`:
  authored 10:10:10:2 and half-float words bound like the 8-bit ones; a
  buffer of each is registered, rendered by a compute submission, read
  back and flipped, and a buffer 512 bytes before its mapping's end
  registers at 4 bytes a pixel and is `EFAULT` at 8.
- `a_refused_submission_record_or_queue_stops_the_session_before_anything_runs`:
  a bad compute queue, non-zero flags, a null or unmapped record and an
  unmapped command buffer each stop the session with nothing published.
- `a_draw_the_executor_refuses_stops_the_session_after_earlier_commands`,
  `malformed_commands_stop_the_session_before_anything_runs`: the session
  stops; a write before the draw is published, and nothing of a submission
  that fails to decode is.
- `a_provider_over_another_address_space_is_refused`,
  `a_second_provider_is_not_installed`; and without a device or feature,
  `a_call_without_a_provider_stops_the_session`,
  `a_debug_registration_answers_zero_and_touches_nothing`,
  `every_gpu_error_is_a_small_negative_answer_and_every_success_is_not` and
  `the_gpu_signatures_are_pinned`.
- `a_concurrent_status_reader_sees_whole_flips_in_order` (threaded): one
  guest renders and flips while another polls the status record through
  shared epochs; each record names the frame whose argument and buffer it
  reports, nothing is pending, and counts only grow. Calls within one
  sealed epoch are served one at a time, so a torn record cannot occur by
  construction; the test checks ordering across epochs, not tearing.

`crates/nw-exec/src/services/gpu_tests.rs` pins the records, the compute
queue words, the format table and the error table without a device.
