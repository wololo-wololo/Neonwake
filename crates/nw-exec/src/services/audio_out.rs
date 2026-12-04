//! Audio output ports: the device-submission half of #137.
//!
//! A port is a guest handle to one opened host [`Stream`]. The guest submits
//! whole granules (a fixed number of sample frames in the port's format); each
//! is copied at the call, so the guest owns its buffer again once the call
//! returns. A port holds at most `depth` granules that the device has not yet
//! played. A submission into a full port blocks its caller until the device
//! reports progress through [`Stream::played`]. There is no clock here:
//! completion comes only from the device, never from elapsed time.
//!
//! Media decode is a separate contract and has no provider in this module.
//! The format subset is the repository's own admitted subset (see
//! docs/AUDIO_OUTPUT.md); binding a console import to these services is the
//! private requirement matrix's decision.
use super::audio_context::Context;
use super::errno::Errno;
use crate::Error;
use crate::coordinator::{
    Coordinator, MAX_PARTICIPANTS, MemoryPort, Notifier, Reply, Sealed, WaitToken,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The only admitted sample rate, in frames per second.
pub const RATE: u32 = 48_000;
/// Granule sizes are multiples of this many frames.
pub const GRANULE_STEP: u32 = 256;
/// The largest admitted granule, in frames.
pub const GRANULE_MAX: u32 = 2048;
/// The largest granule in bytes: 2048 frames x 8 channels x 4 bytes.
pub const GRANULE_BYTES_MAX: usize = (GRANULE_MAX * 8 * 4) as usize;
/// The most ports open at once.
pub const MAX_PORTS: usize = 32;
/// The most unplayed granules one port may hold.
pub const MAX_DEPTH: u32 = 8;
/// The largest handle: handles are answered in a 32-bit signed result, so
/// a larger one would read as a negative error. A negative handle argument
/// (a refused open's answer), sign-extended to u64, is above it and so
/// names no port: EBADF, never another port.
pub const MAX_HANDLE: u64 = i32::MAX as u64;

/// One sample's encoding. Little-endian, interleaved by frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sample {
    /// Signed 16-bit PCM.
    S16,
    /// IEEE-754 binary32 PCM.
    F32,
}
impl Sample {
    fn bytes(self) -> u32 {
        match self {
            Self::S16 => 2,
            Self::F32 => 4,
        }
    }
}

/// A validated port format. The only constructor is [`Format::new`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    channels: u32,
    sample: Sample,
    granule: u32,
    rate: u32,
}
impl Format {
    /// Admits 1, 2 or 8 channels, a granule of 256 to 2048 frames in steps
    /// of 256, and 48 kHz. Anything else is EINVAL, never rounded. O(1).
    pub fn new(channels: u32, sample: Sample, granule: u32, rate: u32) -> Result<Self, Errno> {
        let granule_ok =
            (GRANULE_STEP..=GRANULE_MAX).contains(&granule) && granule.is_multiple_of(GRANULE_STEP);
        if !matches!(channels, 1 | 2 | 8) || !granule_ok || rate != RATE {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            channels,
            sample,
            granule,
            rate,
        })
    }
    pub fn channels(self) -> u32 {
        self.channels
    }
    pub fn sample(self) -> Sample {
        self.sample
    }
    /// Frames per granule.
    pub fn granule(self) -> u32 {
        self.granule
    }
    pub fn rate(self) -> u32 {
        self.rate
    }
    /// Bytes in one granule: at most 2048 * 8 * 4 = 64 KiB (`MAX_COPY`).
    pub fn granule_bytes(self) -> usize {
        (self.granule * self.channels * self.sample.bytes()) as usize
    }
    /// The format an open call's data-format word `param` names, with
    /// `granule` frames at `rate`. The word's admitted values are 0 to 5:
    /// mono, stereo and 8 channels, each as S16 (0 to 2) then F32 (3 to
    /// 5). Every other word is EINVAL, like any value outside
    /// [`Format::new`]'s subset. O(1).
    pub fn from_param(param: u32, granule: u32, rate: u32) -> Result<Self, Errno> {
        let sample = match param {
            0..=2 => Sample::S16,
            3..=5 => Sample::F32,
            _ => return Err(Errno::EINVAL),
        };
        let channels = [1, 2, 8][(param % 3) as usize];
        Self::new(channels, sample, granule, rate)
    }
}

/// Why a host device refused or stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceError {
    /// The device cannot play this format. It is never converted silently.
    Unsupported,
    /// The device failed or disappeared.
    Lost,
}
impl DeviceError {
    fn errno(self) -> Errno {
        match self {
            Self::Unsupported => Errno::EOPNOTSUPP,
            Self::Lost => Errno::EIO,
        }
    }
}

/// Wakes the driver when a stream's `played` count may have moved. Called
/// from any host thread, without locks the driver holds.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// A host audio device that opens streams.
pub trait Sink {
    /// Opens a stream for `format` that buffers at least `depth` granules.
    /// The stream calls `wake` after its `played` count increases.
    fn open(
        &mut self,
        format: Format,
        depth: u32,
        wake: Wake,
    ) -> Result<Box<dyn Stream>, DeviceError>;
}

/// One opened device stream. Dropping it stops the device and discards
/// granules it has not played.
pub trait Stream: Send {
    /// Takes a copy of one granule of exactly `granule_bytes()` bytes. Only
    /// called while fewer than `depth` granules are unplayed.
    fn queue(&mut self, granule: &[u8]) -> Result<(), DeviceError>;
    /// How many queued granules the device has finished playing since the
    /// stream opened. Monotonic and never above the number queued.
    fn played(&self) -> Result<u64, DeviceError>;
}

/// A blocked caller and what it waits for.
enum Pending<T> {
    /// A granule copied at the call into the port's `copy`, queued once
    /// there is room.
    Granule(T),
    /// A drain: done once every queued granule has played.
    Drain(T),
}

struct Port<T> {
    format: Format,
    stream: Box<dyn Stream>,
    queued: u64,
    /// Set by the first device failure; every later output is EIO.
    failed: bool,
    pending: Option<Pending<T>>,
    /// The blocked granule's bytes. Its capacity is kept, so only a port's
    /// first block allocates.
    copy: Vec<u8>,
}
impl<T> Port<T> {
    /// Unplayed granules, or EIO (marking the port failed) if the device
    /// failed or broke its monotonic contract.
    fn unplayed(&mut self) -> Result<u64, Errno> {
        if self.failed {
            return Err(Errno::EIO);
        }
        match self.stream.played() {
            Ok(played) if played <= self.queued => Ok(self.queued - played),
            _ => {
                self.failed = true;
                Err(Errno::EIO)
            }
        }
    }
    fn queue(&mut self, bytes: &[u8]) -> Result<(), Errno> {
        if let Err(e) = self.stream.queue(bytes) {
            self.failed = true;
            return Err(e.errno());
        }
        self.queued += 1;
        Ok(())
    }
}

/// The result of an output call that did not fail.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Queued (or drained) within the call.
    Done,
    /// The caller blocked; [`Ports::progress`] answers it later.
    Blocked,
}

/// The audio output port table. `T` is the token of a blocked caller.
pub struct Ports<T> {
    sink: Box<dyn Sink>,
    wake: Wake,
    depth: u32,
    ports: BTreeMap<u64, Port<T>>,
    /// Handles start at 1 and are never reused.
    next: u64,
    /// Ports with a blocked caller, so `has_pending` is O(1).
    blocked: usize,
}
impl<T> Ports<T> {
    /// `depth` is 1 to MAX_DEPTH unplayed granules per port.
    pub fn new(sink: Box<dyn Sink>, depth: u32, wake: Wake) -> Option<Self> {
        (1..=MAX_DEPTH).contains(&depth).then(|| Self {
            sink,
            wake,
            depth,
            ports: BTreeMap::new(),
            next: 1,
            blocked: 0,
        })
    }
    /// Opens a device stream and returns a new handle. EAGAIN at
    /// MAX_PORTS or once MAX_HANDLE handles were issued, EOPNOTSUPP if the
    /// device refuses the format, EIO if it fails. A refused open creates
    /// no handle. O(log P).
    pub fn open(&mut self, format: Format) -> Result<u64, Errno> {
        if self.ports.len() >= MAX_PORTS || self.next > MAX_HANDLE {
            return Err(Errno::EAGAIN);
        }
        let stream = self
            .sink
            .open(format, self.depth, Arc::clone(&self.wake))
            .map_err(DeviceError::errno)?;
        let handle = self.next;
        self.next += 1;
        self.ports.insert(
            handle,
            Port {
                format,
                stream,
                queued: 0,
                failed: false,
                pending: None,
                copy: Vec::new(),
            },
        );
        Ok(handle)
    }
    /// Whether `handle` names an open port. O(log P).
    pub fn is_open(&self, handle: u64) -> bool {
        self.ports.contains_key(&handle)
    }
    /// The bytes one output on `handle` copies from the guest. EBADF for an
    /// unknown or closed handle. O(log P).
    pub fn granule_bytes(&self, handle: u64) -> Result<usize, Errno> {
        self.ports
            .get(&handle)
            .map(|p| p.format.granule_bytes())
            .ok_or(Errno::EBADF)
    }
    /// Submits one granule (`Some`, exactly `granule_bytes` long, else
    /// EINVAL) or drains (`None`: done once everything queued has played).
    /// A full port or an unfinished drain calls `block` and keeps the
    /// caller's token (and a copy of its granule) until `progress`. EBADF
    /// for a bad handle, EBUSY while another caller is blocked on the
    /// port, EIO after a device failure, ENOMEM if the copy cannot be
    /// allocated. O(log P + B) for B granule bytes; only a port's first
    /// block allocates (its copy buffer is reused).
    pub fn output<E>(
        &mut self,
        handle: u64,
        granule: Option<&[u8]>,
        block: impl FnOnce() -> Result<T, E>,
    ) -> Result<Result<Step, Errno>, E> {
        let depth = u64::from(self.depth);
        let Some(port) = self.ports.get_mut(&handle) else {
            return Ok(Err(Errno::EBADF));
        };
        if granule.is_some_and(|g| g.len() != port.format.granule_bytes()) {
            return Ok(Err(Errno::EINVAL));
        }
        if port.pending.is_some() {
            return Ok(Err(Errno::EBUSY));
        }
        let unplayed = match port.unplayed() {
            Ok(n) => n,
            Err(e) => return Ok(Err(e)),
        };
        match granule {
            None if unplayed == 0 => return Ok(Ok(Step::Done)),
            Some(bytes) if unplayed < depth => return Ok(port.queue(bytes).map(|()| Step::Done)),
            None => {}
            Some(bytes) => {
                port.copy.clear();
                if port.copy.try_reserve_exact(bytes.len()).is_err() {
                    return Ok(Err(Errno::ENOMEM));
                }
                port.copy.extend_from_slice(bytes);
            }
        }
        let token = block()?;
        port.pending = Some(match granule {
            Some(_) => Pending::Granule(token),
            None => Pending::Drain(token),
        });
        self.blocked += 1;
        Ok(Ok(Step::Blocked))
    }
    /// Closes a port and drops its stream. Returns the blocked caller's
    /// token, if any, for the driver to answer ECANCELED. EBADF for a bad
    /// handle. O(log P).
    pub fn close(&mut self, handle: u64) -> Result<Option<T>, Errno> {
        let port = self.ports.remove(&handle).ok_or(Errno::EBADF)?;
        let token = port.pending.map(Pending::token);
        self.blocked -= usize::from(token.is_some());
        Ok(token)
    }
    /// Whether any caller is blocked. O(1).
    pub fn has_pending(&self) -> bool {
        self.blocked != 0
    }
    /// Answers every blocked caller the device has made room for: a
    /// granule is queued then and answered `Ok`, a drain is answered `Ok`
    /// once nothing is unplayed, and a device failure answers EIO. O(P)
    /// for P <= MAX_PORTS open ports.
    pub fn progress(&mut self, mut answer: impl FnMut(T, Result<(), Errno>)) {
        let depth = u64::from(self.depth);
        for port in self.ports.values_mut() {
            let drain = match &port.pending {
                None => continue,
                Some(pending) => matches!(pending, Pending::Drain(_)),
            };
            let ready = match port.unplayed() {
                Err(e) => Err(e),
                Ok(0) => Ok(()),
                Ok(n) if !drain && n < depth => Ok(()),
                Ok(_) => continue,
            };
            let result = match port.pending.take() {
                Some(Pending::Granule(token)) => {
                    // Taking the buffer moves it without allocating; it is
                    // put back so its capacity serves the next block.
                    let bytes = std::mem::take(&mut port.copy);
                    let queued = ready.and_then(|()| port.queue(&bytes));
                    port.copy = bytes;
                    (token, queued)
                }
                Some(Pending::Drain(token)) => (token, ready),
                None => continue,
            };
            self.blocked -= 1;
            answer(result.0, result.1);
        }
    }
    /// Removes every blocked caller and returns their tokens, for session
    /// cancellation. Ports stay open. O(P).
    pub fn drain(&mut self) -> Vec<T> {
        self.blocked = 0;
        self.ports
            .values_mut()
            .filter_map(|p| p.pending.take().map(Pending::token))
            .collect()
    }
    /// Open ports.
    pub fn open_ports(&self) -> usize {
        self.ports.len()
    }
}
impl<T> Pending<T> {
    fn token(self) -> T {
        match self {
            Self::Granule(token) | Self::Drain(token) => token,
        }
    }
}

/// The default Windows output device through `nw_host::audio`. Mono and
/// stereo only: 8-channel speaker order is not established, so it is
/// refused (EOPNOTSUPP) rather than played in a guessed order.
#[cfg(all(windows, target_arch = "x86_64"))]
pub struct HostSink;
#[cfg(all(windows, target_arch = "x86_64"))]
struct HostStream(nw_host::audio::WaveOut);
#[cfg(all(windows, target_arch = "x86_64"))]
fn host_error(e: nw_host::audio::AudioError) -> DeviceError {
    match e {
        nw_host::audio::AudioError::Unsupported => DeviceError::Unsupported,
        nw_host::audio::AudioError::Lost => DeviceError::Lost,
    }
}
#[cfg(all(windows, target_arch = "x86_64"))]
impl Sink for HostSink {
    fn open(
        &mut self,
        format: Format,
        depth: u32,
        wake: Wake,
    ) -> Result<Box<dyn Stream>, DeviceError> {
        use nw_host::audio::{Encoding, WaveOut};
        let channels = match format.channels() {
            1 => 1,
            2 => 2,
            _ => return Err(DeviceError::Unsupported),
        };
        let encoding = match format.sample() {
            Sample::S16 => Encoding::S16,
            Sample::F32 => Encoding::F32,
        };
        WaveOut::open(
            channels,
            encoding,
            format.rate(),
            format.granule_bytes(),
            depth as usize,
            wake,
        )
        .map(|out| Box::new(HostStream(out)) as Box<dyn Stream>)
        .map_err(host_error)
    }
}
#[cfg(all(windows, target_arch = "x86_64"))]
impl Stream for HostStream {
    fn queue(&mut self, granule: &[u8]) -> Result<(), DeviceError> {
        self.0.write(granule).map_err(host_error)
    }
    fn played(&self) -> Result<u64, DeviceError> {
        Ok(self.0.played())
    }
}
/// A blocked audio caller: its token, and whether it is a context push,
/// whose only answers are 0 or a session stop (no status of that library
/// is established).
pub(super) struct Waiter {
    pub(super) token: WaitToken,
    pub(super) push: bool,
}

/// The dispatcher's audio state: the port table over its blocked callers,
/// the context library's sequence, the device wake flag, and answers
/// waiting for a sealed epoch.
pub(super) struct Audio {
    ports: Ports<Waiter>,
    /// The context library's objects; its port is in `ports`.
    pub(super) context: Context,
    /// Set by a device stream when its played count grew.
    woken: Arc<AtomicBool>,
    /// Blocked callers ready to be answered (a device result, or ECANCELED
    /// after a close). Each entry is a distinct blocked participant, so it
    /// never holds more than MAX_PARTICIPANTS and never grows past `new`.
    ready: Vec<(Waiter, Result<(), Errno>)>,
    /// One granule copied from the guest, reused by every output.
    pub(super) scratch: Vec<u8>,
}
impl Audio {
    /// `None` for a depth outside 1..=MAX_DEPTH or a failed allocation.
    pub(super) fn new(sink: Box<dyn Sink>, depth: u32, notifier: Notifier) -> Option<Self> {
        let woken = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&woken);
        let wake: Wake = Arc::new(move || {
            flag.store(true, Ordering::Release);
            notifier.notify();
        });
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(GRANULE_BYTES_MAX).ok()?;
        let mut ready = Vec::new();
        ready.try_reserve_exact(MAX_PARTICIPANTS).ok()?;
        Some(Self {
            ports: Ports::new(sink, depth, wake)?,
            context: Context::default(),
            woken,
            ready,
            scratch,
        })
    }
    pub(super) fn ports(&mut self) -> &mut Ports<Waiter> {
        &mut self.ports
    }
    /// The ports and the last granule copied into the scratch buffer.
    pub(super) fn split(&mut self) -> (&mut Ports<Waiter>, &[u8]) {
        (&mut self.ports, &self.scratch)
    }
    /// A port-style call's `handle`, or `None` (EBADF to the caller) if it
    /// is the context port's, which only context calls reach. O(1).
    pub(super) fn classic(&self, handle: u64) -> Option<u64> {
        self.context.classic(handle)
    }
    /// Closes a port; its blocked caller is answered ECANCELED later.
    pub(super) fn close(&mut self, handle: u64) -> Result<u64, Errno> {
        if let Some(waiter) = self.ports.close(handle)? {
            self.ready.push((waiter, Err(Errno::ECANCELED)));
        }
        Ok(0)
    }
    /// Whether a sealed epoch has audio work: an answer, or a device wake
    /// while a caller is blocked. A wake with no blocked caller is kept
    /// (only `complete` clears it), so a playing stream does not seal an
    /// epoch per granule and a caller that blocks later still sees it. O(1).
    pub(super) fn has_ready(&self) -> bool {
        !self.ready.is_empty() || (self.ports.has_pending() && self.woken.load(Ordering::Acquire))
    }
    /// Every blocked or answerable token, for session cancellation.
    pub(super) fn drain(&mut self) -> impl Iterator<Item = WaitToken> + '_ {
        let blocked = self.ports.drain().into_iter().map(|w| w.token);
        self.ready.drain(..).map(|(w, _)| w.token).chain(blocked)
    }
    /// In a sealed epoch: collects device progress if a stream woke, then
    /// answers every ready caller not blocked in this epoch (those wait for
    /// the next one) with `reply`. Port-style outputs and context pushes
    /// share it: both answer a 32-bit status. A failed push is not answered
    /// but stops the session (`UnsupportedHost`), its token kept for
    /// `drain`. O(P + R).
    pub(super) fn complete<P: MemoryPort>(
        &mut self,
        coordinator: &Coordinator<P>,
        sealed: &mut Sealed,
        reply: impl Fn(u64) -> Reply,
    ) -> Result<usize, (usize, Error)> {
        if self.woken.swap(false, Ordering::AcqRel) {
            let ready = &mut self.ready;
            self.ports
                .progress(|token, result| ready.push((token, result)));
        }
        let fresh = sealed
            .requests()
            .fold(0u64, |set, (id, _)| set | 1 << id.index());
        let mut done = 0;
        let mut i = 0;
        while i < self.ready.len() {
            let (waiter, result) = &self.ready[i];
            let token = &waiter.token;
            if token.belongs_to(coordinator) && fresh & 1 << token.participant().index() != 0 {
                i += 1;
                continue;
            }
            if waiter.push && result.is_err() {
                return Err((done, Error::UnsupportedHost));
            }
            let (waiter, result) = self.ready.swap_remove(i);
            let rax = result.map(|()| 0).unwrap_or_else(Errno::ret);
            coordinator
                .complete(sealed, waiter.token, reply(rax))
                .map_err(|(_, error)| (done, error))?;
            done += 1;
        }
        Ok(done)
    }
}

#[cfg(test)]
#[path = "audio_out_tests.rs"]
mod tests;
