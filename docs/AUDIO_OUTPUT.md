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
- Media decode (compressed audio and video) has no provider and its imports
  stay unsupported. It is a separate contract and keeps #137 open.
