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

`Service::AudioOutOpen`, `AudioOutOutput` and `AudioOutClose` form one
catalog family. They run over the sink a driver installs with
`Dispatcher::install_audio(sink, depth)`. Without a sink, a call to any of
them stops the session (`UnsupportedProfile`), never a guest success.

| Service | Arguments | Result |
| --- | --- | --- |
| `AudioOutOpen` | channels (u32), sample (u32: 0 S16, 1 F32, else EINVAL), granule frames (u32), rate (u32) | handle (i64), or a negated errno |
| `AudioOutOutput` | handle (u64), granule address (u64; 0 drains) | 0 (int), or a negated errno |
| `AudioOutClose` | handle (u64) | 0 (int), or a negated errno |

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

For P <= 32 open ports and B <= 64 KiB granule bytes: `open`, `close` and
`granule_bytes` are O(log P); `output` is O(log P + B), and only a port's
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
- Decision: the three services keep this repository's own conventions
  (negated errno, handle from 1) and bind no console import yet, because the
  console argument order, format encoding, handle encoding and error
  convention are not established from call sites. Neither is whether either
  surface is reached before the first frame. The SCE kernel status
  convention (#132) is not adopted here: no audio call site has been decoded
  yet, and the kernel's status table only covers the kernel facility, so it
  cannot stand in for another library's statuses unless a call site shows
  that it does.
- Decision: the context library stays refused, and its first-frame subset
  (context create, port create, push and advance, destroy) is the next
  qualification step. It must run on this port model (one `Ports` table,
  device-driven completion), never on a second implementation, because two
  tables would let the same device be driven by two completion rules.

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
- The guest return values, handle encoding and error codes of the console
  imports, the channel order of 8-channel output and whether output is
  reached before the first screen are not established. They need private
  target evidence and stay open in #137.
- Media decode (compressed audio and video) has no provider and its imports
  stay unsupported. Its contract is above; it keeps #137 open.
