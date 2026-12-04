# Audio output ports (#137)

`nw_exec::services::audio_out` is the device-submission half of #137: a
port table over a host audio device. It does not decode media and has no
media provider. Three abstract services expose it (see Services below). Binding a console
import to them is the private requirement matrix's decision.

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
shaped as the port-style library's declared calls. They run over the sink
a driver installs with `Dispatcher::install_audio(sink, depth)`. Without
a sink, a call to any of them stops the session (`UnsupportedProfile`),
never a guest success.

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
push, an advance and port attribute updates.

- Decision: the whole library stays refused, initialization included,
  because admitting initialization alone reaches no further: every path
  past it needs the context calls, which stay refused, so the session
  would stop one call later with nothing gained. It would also make this family's first library status answer (the "already
  initialized" status) before the context calls' status convention is
  established, and a success nothing uses is a blanket success (enforced
  by `a_context_library_call_stops_the_session_before_any_port`).
- Decision: once admitted, the context port runs on this port model (one
  `Ports` table, device-driven completion): a push submits one granule
  through `Ports::output` and blocks at `depth` exactly as an output does.
  There is no second ring or table, because two would let the same device
  be driven by two completion rules.
- Decode still needed before any of it is admitted:
  1. the context parameter record: its size, which fields the reset
     writes, and which a caller then sets (grain, channel layout, queue
     depth);
  2. the memory-size query: the size and alignment it answers for those
     parameters, and that the guest memory stays owned by the context
     until destroy;
  3. the context attribute ids and their value records;
  4. user creation's argument and the user handle's width;
  5. the port parameter record: its size, its type and format fields and
     where the user handle sits;
  6. the port attribute ids and value records used per tick, and the port
     state record;
  7. push: whether it blocks until one grain of room exists (the
     `Ports::output` depth rule) or until a grain has played, and the
     grain size; and what advance does without a push;
  8. the status values each call answers, the "already initialized" one
     included.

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
  8-channel output and the whole context library (see its decode list
  above) are not established. They need private target evidence and stay
  open in #137.
- Media decode (compressed audio and video) has no provider and its imports
  stay unsupported. Its contract is above; it keeps #137 open.
