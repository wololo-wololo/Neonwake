# GPU submission and display providers (#141)

`nw_vulkan::provider::Provider` holds the backend handlers the GPU
submission and display providers call. They run on the
[ordered executor](GPU_SCHEDULING.md#ordered-guest-submissions-142). The
handlers perform the work. Eleven abstract guest services marshal guest
arguments and records into them ([Guest services](#guest-services)), and
three command-buffer builders append flips and events to a guest draw
command buffer ([Command-buffer builders](#command-buffer-builders)). Their
shapes come from the decoded call sites of the target's display, driver
and command-buffer imports; binding the imports to them is the private
requirement matrix's decision ([Binding](#binding)).

## What is implemented

| Handler | Work done |
| --- | --- |
| `open_display`, `close_display`, `is_open` | Handles 1–4 (`MAX_DISPLAYS`). A closed handle stays invalid until a later open returns it. |
| `register_buffer(display, index, address, attributes)` | Checks the attributes: one of the [pixel formats](#pixel-formats), 1–8192 pixels, pitch at least the width, and a format the device can present (`supports`, else `UnsupportedFormat`). The range is pitch × height × the format's bytes per pixel. Resolves the whole range to one mapping and takes a nonblocking read lease, released at once, so the range is readable now; no lease is held while registered. Records the mapping identity. Indices 0–15 (`MAX_BUFFERS`); an occupied index is `BufferInUse`. |
| `unregister_buffer`, `attributes` | Checked against the display and index |
| `submit(queue, commands, dwords)` | Decodes the commands from canonical memory and executes them in order (`Executor::execute_presenting`). Every earlier submission has published, so this is their fetch point. A flip in the commands is `show` at its place: after every earlier command published, before any later one runs. Returns the submission number and its report: dispatches, draws, transfers, interrupting releases and flips. A refused flip is `Execute(Flip { command, error })`. |
| `completed(id)` | True for every submission number returned. A submission is complete before `submit` returns. A provider-side query: no guest service exposes it, since no decoded call site asks. |
| `flip(display, index, argument)` | Accepted only for a registered buffer whose range still resolves to the mapping it was registered with: unmap or remap makes it `StaleBuffer`. A buffer a CPU writer's lease holds is `InvalidRange(Busy)`, not stale. Records the argument, the submission count before the flip and the buffer shown with its canonical backing version, which includes every earlier submission's writes. |
| `blank(display, argument)` | A flip that shows no buffer, recorded like any other flip. |
| `show(display, index, argument)` | `flip` for an index of at least 0, `blank` for -1, `InvalidBuffer` for any other index; the display is checked first. Shared by the flip service and flips in the commands. A flip in a submission's commands records that submission's number as its count; a direct flip records the count of completed submissions. |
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
`DisplayOpen`, and the submission family, led by `GpuSubmitDraw`. The
three command-buffer builders are a third family, described
[below](#command-buffer-builders).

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
| Any refused submission: a bad record, flags or queue, an unreadable command buffer, a decode refusal, or a command the executor does not run (draws, unsatisfied waits, unmodelled launches, GPU-detected guest faults, a flip the display refuses) | the session stops: `UnsupportedProfile` |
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
  `gpu_services_form_display_submission_and_command_families`,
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
  an absence, not a check: `gpu_services_form_display_submission_and_command_families`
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
  call sites are at shutdown only (a blank flip). The flip builder appends
  them to the draw command buffer and the executor performs them in order
  ([Command-buffer builders](#command-buffer-builders)); the other
  library calls have no service yet.
- Draw packets are refused by the executor (#163).
- The present loop waits on a flip event through the kernel event queue;
  flip events have no service yet.

Also not done:

- Presenting a flipped buffer in a host window (`present.rs` has the
  presentation check), vblank timing and flip-queue depth.
- Asynchronous completion and completion events.
- More than one queue of each kind.

## Command-buffer builders

The draw command buffer is built by a library whose calls are host
imports, so what a builder appends is the repository's encoding, read only
by the decoder and the executor. Where a hardware packet means what the
call asks, that packet is written. Eight builder services
(`nw_exec::services::commands`), six on the draw command buffer and two on
the compute one, form their own catalog family, led by `GpuCommandFlip`.
They write guest memory only, so they need no provider and run without the
`gpu` feature.

| Service | Signature | Work |
| --- | --- | --- |
| `GpuCommandFlip` | `(command buffer, i32 display, i32 buffer or -1, i32 mode, i64 argument) -> packet` | Appends a flip (7 dwords) |
| `GpuCommandWaitSafe` | `(command buffer, i32 display, i32 buffer) -> packet` | Appends nothing |
| `GpuCommandEvent` | `(command buffer, u32 event, u32 0) -> packet` | Appends an `EVENT_WRITE` (2 dwords): `CS_PARTIAL_FLUSH` (7), `VS_PARTIAL_FLUSH` (0xf) or `PS_PARTIAL_FLUSH` (0x10) with event index 4, or `FLUSH_AND_INV_DB_META` (0x2c) or `FLUSH_AND_INV_CB_META` (0x2e) with index 0 |
| `GpuCommandStall` | `(command buffer) -> packet` | Appends a `PFP_SYNC_ME` (2 dwords) |
| `GpuCommandNop` | `(command buffer, u32 dwords) -> packet` | Appends NOPs filling exactly `dwords` dwords (none for 0) |
| `GpuCommandSetNop` | `(u64 address, u32 dwords) -> address` | Writes NOPs filling exactly `dwords` dwords at a dword-aligned address; no command buffer |
| `GpuCommandComputeEvent` | `(compute command buffer, u32 event, u32 0) -> packet` | Appends the `EVENT_WRITE` of `CS_PARTIAL_FLUSH` (7, index 4; 2 dwords), the only event taken |
| `GpuCommandComputeAcquire` | `(compute command buffer, u32 cache actions, u64 base, u64 size, u32 poll interval) -> packet` | Appends an `ACQUIRE_MEM` (8 dwords) whose `GCR_CNTL` is the cache actions, over all of memory for base = size = 0, else over `size` bytes at `base` widened to 256-byte units |

- Command buffer: the guest allocates and initialises its own
  `COMMAND_BUFFER_LEN` (0x38) byte object, little-endian: begin (`u64` at
  0), end (`u64` at 8), cursor (`u64` at 0x10, the next dword's address),
  current chunk end (`u64` at 0x18), an out-of-space callback (a guest
  function, `u64` at 0x20), its user data (`u64` at 0x28) and a count of
  reserved dwords (`u32` at 0x30). The guest reads the cursor itself: it
  pads a chunk with `((chunk end - cursor) >> 2) - reserved` NOP dwords
  (clamped at 0) and submits from the begin with the dwords up to the
  cursor. The object is checked readable and writable by marshalling and
  read and written through service access, never staged.
- A builder reads only the cursor, the chunk end and the reserved count.
  It writes its packet at the cursor, advances the cursor by exactly the
  packet's length and answers the cursor before the call: the address of
  the packet it wrote (of an empty one for no packet). Begin, end, the
  callback, its user data and the reserved count are never written.
- A packet must end at or before the chunk end less the reserved dwords.
  When it does not, the session stops: the library would call the guest's
  out-of-space callback, and a service cannot call guest code.
- Padding (`nw_gpu::builder::nops`): NOPs of at most 0x4000 dwords, the
  one-dword NOP (`0xFFFF1000`) for a single dword. Only each NOP's header
  and first payload dword (0) are written; the rest keeps its bytes, which
  the command processor skips.
- Flip packet (`nw_gpu::builder`): a type-3 `NOP` of 7 dwords whose payload
  is the signature `NWFL` (0x4E57464C), the display, the buffer index, the
  mode and the argument (low dword first). The command processor skips a
  NOP, so it carries host data as drivers' NOP-embedded markers do. The
  decoder turns it into `Op::Flip` on the graphics queue only; a signed NOP
  of any other length is malformed.
- The executor flushes and publishes every earlier command, then calls
  `show` with the flip's display, index and argument; no later command runs
  before it. The flip mode is carried, not interpreted, as for
  `DisplaySubmitFlip`. The flip status service reports it like any other
  flip.
- Submission: `GpuSubmitDraw` reads the commands' address and dwords from
  the guest's submission record, so a built buffer is submitted unchanged.
  `GpuSubmitCompute` does the same for a compute command buffer, on the
  provider's one queue in submission order.
- Compute builders: the compute command buffer's object has the draw
  buffer's layout. The acquire's cache actions are written unchanged as
  `GCR_CNTL`
  (`nw_gpu::builder::acquire`): each accepted bit is a GFX10 `GCR_CNTL`
  field (Mesa's public `S_586_*`), and the range-only forms act on the
  call's range. Whole memory is Mesa's full coherence range
  (`WHOLE_MEMORY`); a range is widened to whole 256-byte units, the
  packet's granularity. The one poll interval accepted is 0x190, written
  unchanged.

A builder answers an address or stops the session (`UnsupportedProfile`)
with guest memory unchanged: a null, unmapped or read-only object or packet
range, a misaligned cursor or NOP address, a non-empty packet past the chunk end less
the reserved dwords (or a reserve larger than the address below the chunk
end), a packet that would overwrite its own object, an event outside the
set or a non-zero last event argument, a compute event other than
`CS_PARTIAL_FLUSH`, or an acquire with a cache action outside
`ACQUIRE_CACHE`, another poll interval, an empty range at a non-zero base,
or a range that wraps or ends past the 48-bit address space.

Not served, so a call is a first-stop refusal: the other library calls.

### Builder decisions

- Decision: builders use the guest's own 0x38-byte command-buffer object,
  because the guest allocates and initialises it and reads its cursor
  itself to pad and to size its submission; a model of our own would leave
  the guest's cursor stale. Only the cursor is written (enforced by
  `builders_append_their_packets_and_advance_the_cursor`, which compares
  the whole object, with the callback and user data set, before and after).
- Decision: a builder answers the address of the packet it wrote, because
  the guest stores builder answers; a call that writes nothing answers the
  cursor, the address of an empty packet. `GpuCommandSetNop` answers its
  address. The set-NOP answer is not decoded, only its arguments (enforced
  by `builders_append_their_packets_and_advance_the_cursor` and
  `set_nop_writes_nops_at_an_address_and_answers_it`).
- Decision: room is the chunk end less the reserved dwords, and running out
  of it stops the session, because that is the room the guest counts, and
  the library's answer to a full chunk is the guest's callback, guest code a
  service cannot call. A call that writes nothing (zero padding, a wait
  until safe) needs no room, so it is answered even when the cursor is
  inside the reserve: the guest clamps its padding at 0 and asks for none
  there (enforced by
  `builders_fill_up_to_the_reserve_and_around_their_object` and
  `builder_refusals_stop_the_session_with_nothing_written`, 44 cases on
  each memory backend).
- Decision: a builder never answers an error; every refusal stops the
  session, because the guest checks no builder answer as an error, and an
  error would drop the command from the submission unseen (enforced by
  `builder_refusals_stop_the_session_with_nothing_written`).
- Decision: padding writes real NOPs, maximal ones then the rest, the
  one-dword NOP for one dword, and writes each NOP's first payload dword,
  because the decoder already walks these exactly as the command processor
  does, and stale bytes under a NOP header could otherwise begin with the
  flip signature and turn padding into a flip. Writing only a header and
  one dword per 0x4000 keeps padding O(dwords / 0x4000) writes (enforced by
  `nops_fill_exactly_the_dwords_asked`,
  `long_padding_is_maximal_nops_then_the_rest`,
  `every_builder_packet_decodes_as_its_command` and
  `a_built_command_buffer_decodes_from_its_submission_record`, which pads
  over a stale flip).
- Decision: the parser stall is a `PFP_SYNC_ME`, the hardware packet that
  holds the prefetch parser until the micro engine catches up, which the
  decoder already skips on graphics: the executor fetches and runs commands
  in order, so it is ordering only (enforced by `the_stall_is_a_pfp_sync_me`
  and `every_builder_packet_decodes_as_its_command`).
- Decision: the event builder accepts the compute, vertex and pixel partial
  flushes (index 4) and the color and depth metadata flush-and-invalidate
  events (index 0), each with a zero last argument, and the executor runs
  them as ordering only, because an addressless event writes no guest
  memory, every operation already waits on the accesses it conflicts with
  and batches publish in order, and the host keeps no metadata cache
  (a draw writes its target through `resolve.comp` inside its batch). The
  hardware index is the one the decoder requires,
  so no other event mode can be written. Any other event stays refused
  (enforced by `only_the_listed_events_have_a_packet`,
  `addressless_flushes_require_their_engine_and_hardware_index` and
  `builder_refusals_stop_the_session_with_nothing_written`). When draws
  render to compressed targets, the metadata events must be revisited.
- Decision: the two compute builders join the builder family, because they
  are calls of the same library over the same object layout, and a binding
  that supplies the draw builders supplies them too (enforced by
  `gpu_services_form_display_submission_and_command_families`).
- Decision: the compute event takes only `CS_PARTIAL_FLUSH` with a zero
  last argument, because that is the event a compute barrier starts with
  and the only one the compute queue decodes; the vertex and pixel flushes
  and the metadata events are graphics work (enforced by
  `compute_builders_append_the_compute_barrier` and the compute cases of
  `builder_refusals_stop_the_session_with_nothing_written`).
- Decision: the acquire is a real `ACQUIRE_MEM` carrying the call's cache
  actions as `GCR_CNTL` and its range, and the executor runs it as one full
  memory barrier in command order, because on the host that barrier is a
  superset of any range or cache-action subset (the host has no GPU caches
  to flush, and every executed access is tracked and ordered by canonical
  backing, aliases included), so honouring it whole loses nothing. Writing
  the real fields keeps the packet
  meaningful to any reader. Only the actions in `ACQUIRE_CACHE` are taken:
  a discard, the unsequenced or forward order, physical addressing, the
  instruction-cache invalidation and the metadata and scalar write-backs
  would ask for something a barrier is not, or something not modelled, so
  they stop the session (enforced by
  `acquires_carry_their_cache_actions_and_range`,
  `acquire_ranges_and_cache_actions_are_a_full_barrier_or_refused`,
  `compute_builders_append_the_compute_barrier` and
  `code_written_through_an_alias_runs_after_the_barrier`).
- Decision: the executor checks code and descriptor reads against the
  batch's unpublished writes by canonical backing and offset, not by guest
  address, because a write through one alias must be seen by a read
  through another after the barrier; each binding records its canonical
  bytes when bound, and a check scans at most `MAX_BINDINGS` (64) of them
  (enforced by `code_written_through_an_alias_runs_after_the_barrier`,
  which failed with the guest-address check).
- Decision: base = size = 0 means all of memory, written as Mesa's full
  coherence range, and any other range is widened outward to 256-byte
  units and must end inside the 48-bit address space; the builder refuses
  an empty range at a non-zero base, because it names no memory and cannot
  be told apart from a bad size. The decoder accepts any empty range,
  since the barrier is whole either way (enforced by
  `acquires_carry_their_cache_actions_and_range`, the refusal cases and
  `acquire_ranges_and_cache_actions_are_a_full_barrier_or_refused`).
- Decision: the builder accepts one poll interval, 0x190, and writes it
  unchanged, because the interval only paces the command processor's
  polling; another value is unmodelled input and stops the session. The
  decoder takes any 16-bit poll interval, since none changes what memory
  is touched (enforced by the refusal cases and
  `acquire_ranges_and_cache_actions_are_a_full_barrier_or_refused`).
- Decision: compute submissions need no new wiring: `GpuSubmitCompute`
  already decodes on the compute queue and runs on the provider's one
  ordered executor, so a compute write, its barrier and a later draw
  submission's flip execute in submission and command order (enforced by
  `a_compute_write_is_seen_after_the_compute_barrier_in_command_order`).
- Decision: the flip is a signed `NOP` packet in the command buffer,
  performed by the executor in command order, because the per-frame present
  writes its flip into the draw command buffer rather than calling the flip
  service, and a NOP is skipped by any reader that does not know it, so the
  packet cannot be mistaken for hardware work. Residual risk: a guest NOP
  whose first payload dword happens to be the signature is now a flip (or
  malformed) instead of being skipped; the builders' own padding never is
  (enforced by
  `a_flip_decodes_in_command_order_between_other_commands`,
  `a_flip_is_graphics_only_and_never_shortened_or_padded`,
  `a_flip_in_the_commands_shows_the_work_before_it_and_not_after`,
  `an_in_stream_flip_records_the_version_between_the_writes_around_it` and
  `built_flips_present_each_frame_in_command_order`).
- Decision: a flip the display refuses (closed display, unregistered or
  stale buffer, a negative index other than -1, or a buffer a CPU writer
  holds, which a direct flip answers as busy) stops the session after
  every earlier command published, because the submission has no answer to
  carry it, even a transient one; a host memory failure stays one (enforced by
  `a_refused_in_stream_flip_stops_the_submission_at_the_flip`,
  `a_built_flip_the_display_refuses_stops_the_session_after_earlier_commands`
  and `resource_errors_are_guest_codes_and_refused_commands_stop_the_session`).
- Decision: a flip in a submission counts that submission (`Flip::after`),
  because its earlier commands published before it and its later ones run
  after it. A refused submission issues no number, so a flip it performed
  before the refusal counts the next submission's number; counting the
  refused submission instead would report it complete (enforced by
  `a_flip_in_the_commands_shows_the_work_before_it_and_not_after` and
  `a_refused_in_stream_flip_stops_the_submission_at_the_flip`).
- Decision: an in-stream flip's mode is carried, not interpreted, as for
  the direct flip service, because flips are accepted at once and no host
  presentation or vblank timing exists to apply it to (enforced by
  `builders_append_their_packets_and_advance_the_cursor`, which pins the
  mode written, and `built_flips_present_each_frame_in_command_order`, whose
  flips are accepted at once whatever their mode).
- Decision: `nw-gpu` is a regular `nw-exec` dependency, no longer behind
  the `gpu` feature, because the builders encode its packets and must run
  without a device; it has no Vulkan dependency (enforced by the builder
  tests, which run without the feature).
- Decision: "wait until safe for rendering" is a documented no-op that
  appends nothing, because a flip is accepted at once, nothing is ever
  pending, and nothing reads a buffer after its flip: the flip records the
  backing version it shows, so rendering into the buffer again cannot
  change what was shown (enforced by
  `builders_append_their_packets_and_advance_the_cursor`, which pins the
  unmoved cursor, and `built_flips_present_each_frame_in_command_order`,
  which renders into a flipped buffer again with pending always 0). When a
  flipped buffer is presented asynchronously (host presentation, flip
  queues), this must become an ordered wait in the stream.
- Decision: the builders are a family of their own, because their imports
  belong to the command-buffer library, not the driver or display library
  (enforced by `gpu_services_form_display_submission_and_command_families`).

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
| Submission | The decoder's and executor's documented costs; a flip in the commands adds one flush and one O(log M) flip |
| A builder call | A fixed packet performs a constant number of checks and copies. Canonical alias checks use O(log M) time and no allocation for single mappings, or O(log M + S log S) time and O(S) memory over S mapping spans. |
| Padding `n` dwords | Checks the full writable destination for canonical self-aliasing before issuing one write of at most 8 bytes per 0x4000 dwords. Appending also checks that the output and command object are disjoint in canonical memory. |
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
- `a_flip_in_the_commands_shows_the_work_before_it_and_not_after`: a
  graphics submission shades a buffer, flips it, overwrites a pixel and
  flips blank; both flips are reported at their command indices and count
  the submission. `an_in_stream_flip_records_the_version_between_the_writes_around_it`:
  the flip's backing version is newer than the bytes before the submission
  and older than the write after the flip.
- `a_refused_in_stream_flip_stops_the_submission_at_the_flip`: a closed
  display, an unregistered index and an index below -1 stop the submission
  at the flip with the write before it published and the one after it not;
  a flip performed before a refused flip stays and counts the next
  submission's number; a flip on the compute queue is refused when decoded.

`crates/nw-vulkan/tests/submission.rs` adds
`a_flip_without_a_display_is_refused_after_the_work_before_it`.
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
  `a_concurrent_status_reader_sees_built_flips_in_order` is the same with
  each flip built into the frame's command buffer.
- `built_flips_present_each_frame_in_command_order`: three frames over the
  guest's own command-buffer object, each rendered, given a
  wait-until-safe, the five events, a parser stall and a flip through the
  builders, padded as the guest pads up to two reserved dwords, and
  submitted with the size the cursor gives; every builder's answer is its
  packet's address. The status shows each frame's argument and buffer
  after its pixels, then a built blank flip.
- `a_built_flip_the_display_refuses_stops_the_session_after_earlier_commands`.
- Without a device: `builders_append_their_packets_and_advance_the_cursor`
  pins every appended word, every answer, the whole object after the calls
  and that nothing else is written (wait-until-safe and zero padding append
  nothing; a NOP's payload past its first dword keeps its bytes; the upper
  bits of 32-bit arguments are dropped).
  `builder_refusals_stop_the_session_with_nothing_written` covers 30
  refusals. `builders_fill_up_to_the_reserve_and_around_their_object` pins
  the inclusive bounds: a packet ending exactly at the reserve, just before
  its object or starting just after it, the guest's own padding, and empty
  calls answered with the cursor inside the reserve.
  `set_nop_writes_nops_at_an_address_and_answers_it` covers the raw-address
  NOPs, `long_padding_is_maximal_nops_then_the_rest` padding longer than
  one NOP through both NOP services, and `a_built_command_buffer_decodes_from_its_submission_record`
  decodes what the guest would submit, padding over a stale flip.

`crates/nw-gpu` pins the packets: `builder` unit tests (events, stall,
padding lengths) and `tests/flip.rs`
(`every_builder_packet_decodes_as_its_command`).

`crates/nw-exec/src/services/gpu_tests.rs` pins the records, the compute
queue words, the format table and the error table without a device.

The explicit launcher composition and bounded offscreen output are documented
in [GPU launch](GPU_LAUNCH.md). Capture and visible presentation are distinct.
