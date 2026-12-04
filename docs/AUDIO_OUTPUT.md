# Audio output ports (#137)

`nw_exec::services::audio_out` is the device-submission half of #137: a
port table over a host audio device. It does not decode media and has no
media provider. Two families of abstract services expose it: the
port-style family (see Services below) and the context family (see
Context library). Binding a console import to them is the private
requirement matrix's decision.

## Contract

- **Format.** `Format::new(channels, sample, granule, rate)` admits 1, 2 or
  8 interleaved channels, signed 16-bit or binary32 little-endian samples, a
  granule of 256 to 2048 frames in steps of 256, and 48 kHz. Everything else
  is EINVAL, never rounded. One granule is at most 2048 x 8 x 4 = 64 KiB, so
  the guest buffer fits one `MAX_COPY` checked copy.
- **Open.** `Ports::open` opens a device `Stream` through the `Sink` and
  returns a handle. Handles start at 1 and are never reused. A device that
  cannot play the format is EOPNOTSUPP (no silent conversion or downmix), a
  failed device is EIO, and more than `MAX_PORTS` (32) open ports is EAGAIN.
  A refused open creates no handle and keeps no stream.
- **Output.** `Ports::output(handle, Some(granule), block)` takes exactly
  `granule_bytes()` bytes (else EINVAL). The granule is copied at the call,
  so the guest owns its buffer again when the call returns. A port holds at
  most `depth` (1 to 8) granules the device has not played. Below that the
  granule is queued and the call is done; at it, the caller blocks with its
  copied granule. `None` is a drain: done once every queued granule has
  played. A second caller on a port that already has a blocked caller is
  EBUSY. A bad or closed handle is EBADF.
- **Completion.** `Ports::progress` answers blocked callers from the
  device's `Stream::played` count only. The module has no clock: no amount
  of polling or elapsed time completes a call without device progress. A
  stream calls the `Wake` it was opened with after `played` grows, so the
  driver can seal an epoch (the coordinator `Notifier`).
- **Failure.** A device error from `queue` or `played`, or a `played` count
  above the number queued, fails the port permanently: the blocked caller
  and every later output are EIO. Nothing is dropped silently.
- **Close.** `Ports::close` drops the stream, which stops the device and
  discards unplayed granules, and returns the blocked caller's token for the
  driver to answer ECANCELED, as a closed event's waiters are. `drain`
  removes every blocked token for session cancellation and keeps the ports.

## Services

`Service::AudioOutOpen`, `AudioOutOutput`, `AudioOutClose`,
`AudioOutSetVolume` and `AudioOutSetSpeakerMix` form one catalog family,
shaped as the port-style library's declared calls. They and the context
family (led by `AudioCtxInitialize`, see Context library) run over the
sink a driver installs with `Dispatcher::install_audio(sink, depth)`.
Without a sink, a call to any of them stops the session
(`UnsupportedProfile`), never a guest success.

| Service | Arguments | Result |
| --- | --- | --- |
| `AudioOutOpen` | user (i32), port type (i32), index (i32), granule frames (u32), rate (u32), data format word (u32) | handle (int, 1 to `i32::MAX`), or a negated errno |
| `AudioOutOutput` | handle (i32), granule address (u64; 0 flushes) | 0 (int), or a negated errno |
| `AudioOutClose` | handle (i32) | 0 (int), or a negated errno |
| `AudioOutSetVolume` | handle (i32), channel mask (i32), volume array address (u64) | EBADF, or a session stop |
| `AudioOutSetSpeakerMix` | handle (i32), level (i32) | EBADF, or a session stop |

- Open, by port type and index:
  - type 4 (controller speaker), any index: ENODEV. No format is read and
    no stream is opened.
  - type 0 (main), index 0: the data format word names the layout (0 to 2:
    mono, stereo, 8 channels as S16; 3 to 5: the same as F32; else
    EINVAL), then `Format::new` and `Ports::open` as above. The user is
    not checked: a main port plays on the host device whoever opens it.
  - any other type or index: the session stops (`UnsupportedProfile`).
- A handle argument is 32 bits. A negative one names no port (EBADF), so
  a refused open's answer passed back to output, close or a setter is
  EBADF and never reaches another port. `Ports` issues handles up to
  `i32::MAX` and then answers EAGAIN, so a handle is never read as an
  error.
- Output with address 0 is the flush (the drain above): done once every
  queued granule played. Flush, then close, ends a port with nothing
  unplayed dropped.
- Output checks the handle first (EBADF). It then checks the whole granule
  for read permission (EFAULT if any byte is unmapped or unreadable;
  read-only memory is a valid source), and copies it in one checked read
  into a 64 KiB scratch buffer that is reused by every call.
- A full port blocks the caller (`Coordinator::block`). A stream's wake sets
  a flag and notifies the driver. While a caller is blocked, `has_ready`
  then seals an epoch; a wake with no blocked caller is kept but seals
  nothing, so a playing stream does not quiesce the guest once per granule
  (`device_progress_without_a_blocked_caller_seals_no_epoch`). In the epoch,
  `complete_ready` collects device progress and answers ready callers with
  the output result. A caller that blocked in the current epoch is answered
  in the next one, because the coordinator does not complete a wait in the
  epoch it began (`room_within_the_blocking_epoch_is_answered_in_the_next`).
- Close answers a caller blocked on the port with ECANCELED in the next
  completion, and `drain` returns every blocked or ready audio token for
  session cancellation.

Decision: an install method instead of a new `Dispatcher::new` parameter,
because only drivers that admit audio need a sink. A missing sink is a
first-stop host failure, enforced by
`a_call_without_an_installed_sink_stops_the_session`.

## Costs

For P <= 32 open ports and B <= 64 KiB granule bytes: `open`, `close`,
`granule_bytes`, `is_open` and both level setters are O(log P); `output` is O(log P + B), and only a port's
first block makes a fallible B-byte allocation (the port keeps that copy
buffer for later blocks); `progress` and `drain` are O(P) and `has_pending`
is O(1). Retained memory is at most one granule per port
(2 MiB at the caps) plus what the device buffers (`depth` granules).
Every context-library call is O(1) (fixed-size records and one sequence
stage), except port create (`open`, O(log P)) and push (`output` of a
static 1 KiB silent granule, O(log P + B): no fill, one 1 KiB copy per
block, and only the port's first block allocates).

## Decisions

- Decision: copy the granule at the call, because the caller's buffer is
  then never read after the call returns, whether it blocked or not (enforced
  by `granules_are_copied_in_order_and_block_at_depth`).
- Decision: completion comes only from the device's played count, because
  a timer would report audio as played that no device played (enforced by
  the same test's repeated `progress` with no device progress, and by
  `device_thread_progress_wakes_driver`, run 100 times).
- Decision: one blocked caller per port, EBUSY for a second, because an
  unbounded per-port queue would let the guest grow host memory and its
  order would be unspecified (enforced by the EBUSY assertions).
- Decision: a device failure is permanent EIO for the port, because a lost
  device's later reports cannot be trusted to account for granules it
  dropped (enforced by `device_loss_is_eio_for_blocked_and_later_callers`
  and `a_device_that_breaks_monotonicity_fails_the_port`).
- Decision: only the format subset above, because those are the values the
  public declaration leads describe; they are leads, not target evidence, so
  every other value is refused rather than approximated
  (`format_admits_exact_subset_only` covers every boundary).

## Host output (Windows)

`HostSink` opens the default output device through `nw_host::audio::WaveOut`,
the Windows waveform-audio API over the already-pinned `windows-sys` (feature
review in docs/DEPENDENCIES.md). A stream owns a ring of `depth` prepared
buffers of one granule each. `write` copies a granule into the next free buffer
and submits it. It refuses a wrong length or a full ring rather than
overwriting a queued buffer. A completion thread waits on the device's
completion event. It advances `played` only over buffers the device has
marked done, in submission order, and then calls the wake hook. Dropping the
stream resets the device (which returns every buffer), joins the thread, and
unprepares the buffers before closing, so no buffer is freed while the
device holds it. The device refuses to close while it still holds a
buffer; if the reset did not return them all (a failed device), the ring and
the event are leaked rather than freed (checked by
`dropping_with_queued_buffers_closes_the_device`, which also shows a normal
reset returns every buffer).

The host sink admits only mono and stereo, because the format itself fixes
their speaker positions. 8-channel output is EOPNOTSUPP until its channel
order is established; it is never played in a guessed order. The system
mapper may resample to the device rate. That conversion is host-side and
not guest-visible.

- Decision: waveform-audio rather than WASAPI, because it needs no COM
  vtables (which `windows-sys` does not provide) and no new crate, and its
  per-buffer done flag gives exact device-returned completion. Enforced by
  `default_device_counts_returned_granules`: nothing counts before a write,
  a full ring refuses a write, and every buffer is counted once.
- Decision: refuse 8 channels in the host sink, because the guest's speaker
  order is not established. Enforced by
  `host_sink_refuses_unestablished_channel_order`.

Device tests are ignored by default because CI has no audio device. Each
was run 100 times on a Windows 11 desktop with its default output device,
playing silence.

Costs: `open` allocates `depth` headers and `depth x granule` bytes once
(at most 8 x 64 KiB) and starts one thread. `write` is O(B) and `played`
is O(1). The completion thread does O(k) work per event for k returned
buffers.

## Limits

- A device removed during playback stops returning buffers. The blocked
  caller then stays blocked, because no completion is invented. Session
  cancellation drains it. Detecting removal needs a device-notification
  source that the waveform API does not offer.
- The guest return values, handle encoding and error codes of the console
  imports, the channel order of 8-channel output and whether output is
  reached before the first screen are not established. They need private
  target evidence and stay open in #137.
## Qualification against the target

The private requirement matrix lists two console audio output surfaces: a
port-style library (open, output, close and two level setters) and a newer
context library (initialization, contexts, ports attached to a context,
per-user outputs, submission by push and advance, and spatial setup). It
lists no initialization import for the port-style library.

- Decision: no initialization service in this family, and an open is valid
  as the first audio call of a session, because the target imports no
  port-style initialization at all, so it cannot call one before opening
  (enforced by `the_first_call_of_a_session_opens_a_port_without_an_init`).

Private call-site evidence for both surfaces is kept with the requirement
matrix. Only the contract each decision needs is stated here.

### Port-style library

- Decision: the services take the declared argument shapes (open with
  user, type, index, granule, rate and data format; 32-bit handles; flush
  as an output of no buffer; the two level setters), because the private
  evidence matches them. Results keep this repository's own convention
  (negated errno, handle from 1), because no library status value is
  established, and a negated errno is negative in the declared 32-bit
  result as a status would be (enforced by
  `a_controller_speaker_open_is_enodev_and_its_answer_names_no_port`,
  which checks the answer is negative in both widths, and by
  `guest_errors_are_typed_and_touch_no_device`).
- Decision: a controller-speaker open answers ENODEV, a documented "no
  such device" negative answer, because the host has no controller
  speaker, and the alternative (accept the port and discard its granules)
  is a fake handle whose outputs would complete with no device progress,
  which the issue's acceptance rules out (enforced by `a_controller_speaker_open_is_enodev_and_its_answer_names_no_port`:
  every later call on that answer is EBADF, the session continues, and no
  stream opens).
- Decision: a port type other than main or controller speaker, or a main
  port at a non-zero index, stops the session, because their behaviour on
  the host is not established; a guest error there could silently drop
  audio a target relies on (enforced by
  `an_unestablished_port_type_or_index_stops_the_session`).
- Decision: data format words 0 to 5 only; the 8-channel words with a
  standard channel order and every flag bit are EINVAL, consistent with
  the format decision above (enforced by
  `format_word_names_exactly_six_layouts`).
- Decision: the two level setters apply no level. On an open port they
  stop the session; elsewhere (a controller-speaker open's answer
  included) they are EBADF. A success would claim a level no stream
  honours (enforced by
  `a_level_setter_on_an_open_port_stops_the_session` and the ENODEV test).
- Decision: handles stop at `i32::MAX` (then EAGAIN), because the result
  is a 32-bit signed int and a larger handle would read as an error
  (enforced by `handles_stop_at_the_largest_positive_int`).

### Context library

The declared context lifecycle is: initialization, a context parameter
reset, a memory-size query, context creation in caller-supplied memory,
context attributes, users, ports attached to a context, and per tick a
push, an advance and port attribute updates. The private call-site
evidence records the argument values one caller passes; module
`audio_context` admits exactly those and nothing else.

| Service | Arguments | Admitted | Answer |
| --- | --- | --- | --- |
| `AudioCtxInitialize` | none | first context call, once | 0 |
| `AudioCtxResetParam` | record (24 bytes, writable) | after initialize, once | 0; writes nothing |
| `AudioCtxQueryMemory` | record, size out (u64) | after the reset, once; the recorded record | 0; size `MEMORY` |
| `AudioCtxCreate` | record, memory, size, context out (u32) | after the query, once; the recorded record; size `MEMORY`; memory writable | 0; context handle |
| `AudioCtxSetAttributes` | context, records (2 x 24 bytes), count | after create; count 2; the recorded ids, value sizes and value bytes | 0; nothing applied |
| `AudioCtxUserCreate` | kind, user out (u32) | after the attributes; the recorded kind (the system user) | 0; user handle |
| | | any other kind, any stage | EOPNOTSUPP; nothing written |
| `AudioCtxPortCreate` | context, record (64 bytes), port out (u32) | after the user; the recorded record naming the user handle | 0; port handle, port opened |
| | | after the port; the context; a recorded non-main record (any user) | EOPNOTSUPP; nothing written, no port |
| `AudioCtxPortGetState` | port, record address | after the port; the port handle | EOPNOTSUPP |
| `AudioCtxPortSetAttributes` | port, entries (count x 24 bytes), count | after the port; the port handle; count 1 or 3; the recorded ids and value sizes; every value and the buffer readable | 0; buffer and words stored |
| `AudioCtxPortDestroy` | port | never: an issued handle stops the session | — |
| port state, attributes and destroy | port, then as above | a handle never issued, any stage | EBADF; nothing read or stored |
| `AudioCtxAdvance` | context | after the port | 0 |
| `AudioCtxPush` | context, 1 | after the port; one pusher at a time; the named buffer readable | 0, once a granule is queued |

A handle is issued from its create on: the context from context create,
the user from user create, the port from port create. Every other 32-bit
value (zero, the -1 the recorded caller stores for a refused create, the
port handle before the port exists) is never issued.

The recorded non-main port records have the main record's layout (four
32-bit words, the user handle at +0x10, zero from +0x18) with the first
four words exactly one of `audio_context::DECLINED_HEADS`: one per-slot
record and two per-user records.

The port attribute entries have the context attribute layout: a 32-bit
id, 4 bytes of padding, a 64-bit value address and a 64-bit value size.
The admitted lists are exactly:

1. id 0, size 8: the value is the 64-bit guest address of the port's PCM
   buffer, one granule (1 KiB) long;
2. optionally after it, id 8 then id 4, each size 4: a 32-bit word.

Anything else stops the session (`UnsupportedProfile`): another value,
another order, a call repeated where the sequence admits it once, a
handle of the wrong kind, a guest fault on any record or output, and a
push while another caller's push is blocked. A host device that cannot
open or keep the port stops it as `UnsupportedHost` (enforced by
`a_push_on_a_failed_device_stops_the_session` and
`a_lost_device_under_a_push_stops_the_session`; the second pusher by
`a_second_pusher_while_one_is_blocked_stops_the_session`). So every guest-visible answer of the family is 0,
except the port-state answer and the three declined calls below.

- Decision: admit the sequence with exactly the recorded values and
  refuse every other one, because each recorded value is all the
  evidence shows; a neighbouring value's meaning is unknown, and a guess
  there could silently drop audio a target relies on (enforced by
  `any_other_value_or_order_stops_the_session`, which flips every
  admitted record byte and every argument, and by
  `records_admit_exactly_the_recorded_values` and
  `attributes_admit_exactly_the_recorded_records`).
- Decision: an admitted call answers 0, and every other call stops the
  session, except where the private evidence shows the caller reading a
  non-zero answer and tolerating it (port state and the three declined
  calls below), because no status value of this library is established; a
  negated errno anywhere else would be a status the caller was never seen
  to read. A guest fault and a device failure under a push therefore stop
  the session too (enforced by `any_other_value_or_order_stops_the_session`
  and `a_lost_device_under_a_push_stops_the_session`).
- Decision: the reset writes nothing, because its defaults are not
  decoded; the recorded caller sets every byte the later calls read right
  after it (enforced by `sequence` in the dispatch tests, which checks the
  record is unchanged).
- Decision: the query answers `MEMORY` (4 KiB) and create requires that
  size and a writable range of it, because the size is the host's
  choice: nothing is stored there, the host keeps the context's state.
- Decision: handles are opaque, non-zero and 32 bits in guest memory, a
  distinct constant per kind (context, user, port), and a handle argument
  is checked in its 32 bits. A 4-byte write cannot overwrite a neighbour
  the evidence does not show the guest giving us, and a handle of one
  kind passed as another stops the session (enforced by the `*Context`
  and `StatePort` cases of `any_other_value_or_order_stops_the_session`).
- Decision: the parameter words are pinned as rate 48 kHz (the port
  record's third word), 2 channels (its fourth) and a grain of 256
  frames (the context record's fifth word), inferred from the observed
  values, not decoded. The other recorded words are compared but carry
  no meaning here. The padding after each attribute id and the 4 bytes
  after the port record's 32-bit user handle are not values and are not
  read (enforced by `padding_is_not_read`).
- Decision: the context port is one port of the shared `Ports` table
  (no second ring or table), opened at port create in S16 stereo,
  256 frames, 48 kHz, so a push submits one granule through
  `Ports::output` and blocks at `depth` exactly as an output does, and
  completes only from the device's played count (enforced by
  `the_recorded_context_sequence_reaches_the_tick_and_pushes_silence`,
  depth 2 with 6 pushes against a device thread, and
  `without_device_progress_a_push_stays_blocked`). Port-style calls
  cannot reach it: its table handle is EBADF to them (enforced by
  `port_style_calls_cannot_reach_the_context_port`).
- Decision: a push plays the PCM buffer the last port attribute call
  named, read from guest memory at the push (not at the attribute call),
  through the same `Ports::output` call and the same coordinator wait,
  because the title writes the mix into that buffer between naming it and
  pushing, and a copy taken earlier would play stale audio (enforced by
  `a_push_plays_the_named_buffer_read_at_push_time`, which overwrites the
  buffer after each attribute call, depth 2 with 7 pushes against a
  device thread). Before any buffer is named, a push plays one granule of
  silence, as before (enforced by
  `the_recorded_context_sequence_reaches_the_tick_and_pushes_silence`).
- Decision: the buffer is S16 stereo, inferred, not decoded, because its
  recorded length (`BUFFER_LEN`, 1 KiB) is 4 bytes for each of the 256
  frames of a granule, and the port record names 2 channels, so a sample
  is 16 bits, and S16 is the one admitted 16-bit encoding (enforced by
  `the_recorded_buffer_is_one_s16_stereo_granule`, which checks that the
  port's format is exactly one recorded buffer per granule).
- Decision: the buffer address persists until the next attribute call
  replaces it, so a push without a new call reads the same buffer again,
  because the call sets an attribute of the port rather than submitting
  one granule (enforced by the last push of
  `a_push_plays_the_named_buffer_read_at_push_time`).
- Decision: the buffer is checked readable for 1 KiB when it is named,
  because a bad address should stop the session at the call that names
  it (enforced by the `Buffer` cases of
  `any_other_port_attribute_call_stops_the_session`). The push reads it
  through the same checked read, so memory that stopped being readable
  would stop the session at the push rather than be read; the model
  coordinator keeps guest mappings fixed for a session, so no test
  revokes one.
- Decision: the words with ids 8 and 4 are stored as given (any value)
  and never interpreted, because their meaning is not decoded; a call
  with the buffer entry alone keeps the last words (enforced by
  `port_attribute_words_are_stored_uninterpreted` and
  `port_attributes_replace_the_buffer_and_keep_absent_words`).
- Decision: only the context port takes attributes, because the model
  has one port (the main record is admitted once) and only it has a host
  stream. An issued handle of another kind (the context or the user)
  stops the session (enforced by the `Handle` cases of
  `any_other_port_attribute_call_stops_the_session`); a handle never
  issued is EBADF (see the declined calls below).
  The context handles are their own namespace: a port-style table handle
  that happens to equal the context port handle, passed to a context
  call, reaches the context port and never the port-style one, because
  the guest passes only numbers and each family reads its own handles.
- Decision: any other list stops the session: another count (only 1 and
  3 are recorded), id, value size or order, and a fault on the entries,
  a value or the buffer, and nothing is stored before every check passes,
  so a refused call leaves an earlier call's buffer and words in place
  (enforced by `any_other_port_attribute_call_stops_the_session`, which
  flips every id and value size byte and checks the stored state after
  each stop, and by `port_attributes_admit_exactly_the_recorded_entries`,
  which flips every byte but the padding).
- Decision: the tick calls (port attributes, port state, advance, push)
  are each admitted any number of times, in any order, once the port
  exists, because the recorded advance and push run on different guest
  threads, so their interleaving is not fixed, and none of the four
  changes the sequence's stage, so no order of them can reach a stage the
  evidence does not show (enforced by
  `a_push_plays_the_named_buffer_read_at_push_time`, which repeats all
  four, and by `port_attribute_words_are_stored_uninterpreted`, which
  makes two attribute calls in a row). The attribute call changes only
  the stored buffer and words, and a push before any attribute call
  plays silence.
- Decision: advance is a no-op answering 0, because each push already
  submits its own granule, so there is nothing left for advance to move
  (enforced by the happy-path test; a wrong context stops,
  `AdvanceContext`).
- Decision: port state answers EOPNOTSUPP (non-zero) without touching
  the record, because its layout is not decoded, so 0 with a filled
  record would be invented, and the recorded caller skips the port on
  any non-zero answer; refusing it would stop a session the caller
  tolerates (enforced by the happy-path test).

#### Declined calls: per-slot and per-user ports

The private evidence shows the title, after the main port, creating
per-slot ports with the per-slot record until a create fails, and
storing -1 for the failed slot. Every tick it then names a buffer on
every slot, -1 included, without testing the answer. Two per-user
helpers destroy their old port (possibly -1), create a user for a real
(not system) user id, return early if that fails, and otherwise create a
port with a per-user record, storing -1 if that fails; port state is read
only for a port that is not -1. Each of these answers is tolerated.

- Decision: a recorded non-main port record answers EOPNOTSUPP and
  writes nothing (no handle, no port, no stream), because the host has no
  stream behind a slot or per-user port, and a handle there would be a
  fake handle whose buffers no device plays, which the issue rules out;
  the title tolerates the failure (it stores -1 and stops creating
  slots), so no audio it relies on is dropped: the main mix still plays
  through the main port (enforced by
  `a_declined_slot_and_its_attribute_calls_leave_the_main_mix_playing`,
  which checks the output is untouched, and by
  `per_user_and_stray_handle_calls_are_declined_and_write_nothing`).
- Decision: such a record is declined only after the main port exists
  and only on the context; before the port, on another handle, or with
  any other head or a non-zero tail, the session stops, because the
  evidence shows the slot creates following the main port, and an
  unrecorded record's meaning is unknown (enforced by
  `issued_handles_and_unrecorded_creates_still_stop_the_session` and
  `exactly_the_recorded_non_main_records_are_declined`). Its user handle
  is not read: nothing is created, so it names nothing, and a per-user
  record would name a user this host never creates.
- Decision: a user create for any kind but the system user answers
  EOPNOTSUPP at any stage and writes nothing, because the host has one
  output and no per-user device, the per-user helpers return early on
  any non-zero answer, and declining creates nothing, so no stage can be
  reached that the evidence does not show (enforced by
  `per_user_and_stray_handle_calls_are_declined_and_write_nothing`,
  which also checks a later admitted sequence is unaffected).
- Decision: EOPNOTSUPP for both creates, because it is this library's
  one established non-zero answer (port state), meaning "the host does
  not provide this", and the evidence shows the caller testing only for
  non-zero; a new value would add a status no caller was seen to read.
- Decision: port state, port attributes and port destroy on a handle
  never issued answer EBADF at any stage, before reading their other
  arguments, and store nothing, because the title passes the -1 it
  stored for a refused create without checking it, the answer is
  ignored or tolerated, and EBADF is the answer the port-style family
  already gives a handle that names no port (enforced by the 36 calls a
  tick on -1 in
  `a_declined_slot_and_its_attribute_calls_leave_the_main_mix_playing`,
  and by `per_user_and_stray_handle_calls_are_declined_and_write_nothing`
  with unmapped entries and an unrecorded count;
  `handles_are_issued_only_from_their_create_on` pins the issued set).
- Decision: destroying an issued handle stops the session, because no
  destroy of the context, user or main port is recorded, and the host
  has no established teardown to answer it with (enforced by the
  `destroy` cases of
  `issued_handles_and_unrecorded_creates_still_stop_the_session`).
- Still not decoded, and not needed by the admitted sequence: whether a
  push blocks for one grain or until there is room (the `Ports` depth
  rule is used), the meaning of each context attribute id, of the port
  attribute words and of each parameter word, the sample encoding (S16
  is inferred), the library's status values (the "already initialized"
  one included), and what a slot or per-user port would play.

## Media decode contract (next PR)

From the private import matrix and the content containers, read statically:

- **Movies.** The movie archive holds one third-party compressed video
  format. Its decoder, including its embedded audio track decoder, is
  statically linked into the target's own executable. No host decode import
  is needed for it: it runs as guest code, so its output lands in guest
  memory for the title's own GPU and audio paths. Its needs are general CPU,
  thread, file and GPU services, not a media provider, unless a call site
  shows it handing work to the codec batch library below.
- **System player.** The target also imports the console's media player
  library (open a source, select streams, start, pause, seek, pull decoded
  audio and video). The executable names one standard container extension
  for it, but no such container is found in the top-level archives. It is
  a host decoder (no guest-supplied implementation). Until a call site shows
  it runs before the first frame, it stays a first-stop refusal; a provider
  would need a reviewed host decoder dependency (docs/DEPENDENCIES.md).
- **Game audio.** The title's own audio engine decodes through the console
  codec batch library (initialize, register a codec module, create an
  instance, batch decode and wait). Which codec it registers is an argument
  of the register call and is not established; the audio archive's entry
  table is not readable statically. A provider needs that codec identified
  from the register call site, then a decoder for that codec only.
- **DSP.** A second batch library supplies transforms and convolution
  reverb. It decodes nothing; a provider is host math over guest buffers.
- **Voice chat.** Not media decode, and not needed offline.

The next PR therefore needs no movie decoder. It needs, in this order,
call-site evidence for the codec batch library's register and decode calls,
then a provider for that one codec; the system player and DSP libraries stay
refused until a call site places them before the first frame.

## Limits

- No host device exists yet; tests use an authored manual device. A host
  `Sink` needs its own dependency review (docs/DEPENDENCIES.md).
- The library status values of the port-style calls, the channel order of
  8-channel output, the context port's sample encoding, and what the
  context library's per-slot and per-user ports would play (they are
  declined) are not established. They need private target evidence and
  stay open in #137.
- Media decode (compressed audio and video) has no provider and its imports
  stay unsupported. Its contract is above; it keeps #137 open.
