//! Guest display buffers and flips, and their hand-over to a host screen (#144).
//!
//! The guest registers groups of linear color buffers in canonical memory and
//! queues flips. A flip either shows the buffer's current published bytes, or
//! the bytes that one scheduler submission publishes. The scheduler's observer
//! captures those at the publication itself, so neither later guest writes nor
//! later submissions can change a queued frame. Flips complete in order, only
//! after the screen retires their presentation, and a buffer stays in use
//! until a later flip has replaced it on screen.
//!
//! This module only models the guest contract and ordering. Decoding the
//! guest's display calls and arguments belongs to the service layer (#141),
//! and turning guest command buffers into scheduler submissions to #142.
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nw_memory::{BackingId, ByteRange, CpuLease, GuestVa, Memory};

use crate::schedule::{self, CancellationObserver, Observer, Published, Status, Token};

#[cfg(test)]
mod tests;

/// Buffer slots shared by all groups.
pub const MAX_BUFFERS: usize = 16;
/// Attribute groups that can be registered at once.
pub const MAX_GROUPS: usize = 4;
/// Flips submitted but not yet completed. The console's own depth is not
/// known; a full queue is refused, never waited on.
pub const MAX_PENDING: usize = 4;
pub const MAX_EXTENT: u32 = 8192;
/// Bytes of one buffer, `pitch * height * 4`.
pub const MAX_FRAME_BYTES: usize = 64 << 20;
/// Completion events kept until taken; older ones are dropped and counted.
pub const MAX_EVENTS: usize = 64;
/// Mappings one capture reads a buffer through. A buffer whose bytes are
/// reached through more is refused with [`Error::Capacity`].
pub const MAX_PIECES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Zero or oversized extent, or a pitch smaller than the width.
    InvalidAttributes,
    /// Only linear buffers are supported; tiled layouts are refused.
    UnsupportedTiling,
    /// A buffer is larger than `MAX_FRAME_BYTES`.
    Capacity,
    /// The slot is outside `MAX_BUFFERS` or not registered.
    InvalidIndex,
    SlotOccupied,
    /// All `MAX_GROUPS` groups are registered.
    NoGroup,
    UnknownGroup,
    /// Two registered buffers share canonical bytes.
    Overlap,
    /// A buffer of the group is queued or on screen.
    Busy,
    QueueFull,
    /// The producer submission had already published when the flip was
    /// queued, or published while the display's observer was not installed,
    /// so the bytes it produced were not captured.
    MissedPublication,
    /// The buffer's address no longer names its registered canonical bytes,
    /// or names bytes that are not one contiguous range of one backing, or
    /// holds a version older than the one its producer published.
    Stale,
    Memory(nw_memory::Error),
    /// The producer submission failed. Terminal.
    Producer(schedule::Error),
    /// The producer submission's walk found no leaf
    /// ([`schedule::Error::NoHit`]) or stopped at its step or stack cap
    /// ([`schedule::Error::TraversalLimit`],
    /// [`schedule::Error::TraversalDepth`]), so it was cancelled without
    /// publishing. Only its flip is skipped. Every other producer failure,
    /// including a guest status or group count the scheduler also cancels,
    /// is [`Error::Producer`]: it stops the display for flips already
    /// waiting on it, and refuses a flip queued afterwards.
    ProducerCancelled(schedule::Error),
    Screen(crate::Error),
    /// The screen reported an unknown or out-of-order retirement.
    InvalidRetirement,
    /// Flips remain pending; call again after progress.
    Timeout,
    Shutdown,
}

/// Whether a producer failure skips only its flip. A walk's own result
/// (no leaf, step or stack cap) is guest behaviour the frame can survive.
/// A nonzero guest status or an oversized group count means the guest did
/// not run as required, so it stops the display like any other failure,
/// although the scheduler cancels those submissions in the same way.
fn skips_flip(error: schedule::Error) -> bool {
    matches!(
        error,
        schedule::Error::NoHit | schedule::Error::TraversalLimit | schedule::Error::TraversalDepth
    )
}

impl From<nw_memory::Error> for Error {
    fn from(value: nw_memory::Error) -> Self {
        Self::Memory(value)
    }
}

/// Byte order of one 32-bit pixel in guest memory. Both are sRGB-encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// Packed A8R8G8B8: bytes B, G, R, A.
    Bgra8Srgb,
    /// Packed A8B8G8R8: bytes R, G, B, A.
    Rgba8Srgb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tiling {
    Tiled,
    Linear,
}

/// One group's buffer layout. `pitch` is in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attributes {
    pub format: PixelFormat,
    pub tiling: Tiling,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
}

impl Attributes {
    /// Bytes of one buffer: `pitch * height * 4`.
    pub fn bytes(&self) -> Result<usize, Error> {
        if self.tiling != Tiling::Linear {
            return Err(Error::UnsupportedTiling);
        }
        if self.width == 0
            || self.height == 0
            || self.width > MAX_EXTENT
            || self.height > MAX_EXTENT
            || self.pitch < self.width
            || self.pitch > MAX_EXTENT
        {
            return Err(Error::InvalidAttributes);
        }
        // At most 8192 * 8192 * 4, which fits any usize of 32 bits or more.
        let bytes = self.pitch as usize * self.height as usize * 4;
        if bytes > MAX_FRAME_BYTES {
            return Err(Error::Capacity);
        }
        Ok(bytes)
    }
}

/// What a flip shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlipSource {
    /// The buffer's bytes when the flip is queued, as published so far.
    Current,
    /// The buffer's bytes when this not-yet-published submission publishes.
    /// The flip waits for it; the display's observer must be installed on
    /// the scheduler (see [`Display::observer`]).
    After(Token),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlipRequest {
    /// A registered slot, or `None` for a blank (black) frame.
    pub index: Option<usize>,
    pub source: FlipSource,
    /// Opaque guest value reported back on completion.
    pub argument: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FlipId(pub u64);

/// A captured frame, handed to the screen.
#[derive(Debug)]
pub struct Frame {
    /// `None` for a blank frame.
    pub attributes: Option<Attributes>,
    /// `attributes.bytes()` bytes, row pitch `attributes.pitch` pixels.
    pub pixels: Vec<u8>,
    /// The canonical backing and the version these pixels belong to.
    pub version: Option<(BackingId, u64)>,
}

impl Frame {
    /// Capture one already-registered mapping through the display's canonical
    /// lease/copy path. Retain the identity lease across the copy so pixels and
    /// version cannot come from different publications. No presentation occurs.
    pub(crate) fn capture_registered(
        memory: &Memory,
        mapping: nw_memory::Mapping,
        range: ByteRange,
        attributes: Attributes,
    ) -> Result<Self, Error> {
        if attributes.bytes()? as u64 != range.len() {
            return Err(Error::InvalidAttributes);
        }
        if memory.resolve(range)? != mapping {
            return Err(Error::Stale);
        }
        let lease = memory.try_lease_read(mapping)?;
        let (backing, _) = lease.backing_version()?;
        let offset = lease
            .backing_offset()
            .checked_add((range.start().0 - mapping.range().start().0) as usize)
            .ok_or(Error::Capacity)?;
        read_current(
            memory,
            &mut Vec::new(),
            Target {
                range,
                backing,
                offset,
            },
            attributes,
        )
    }
}

/// What a screen did with a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    /// Its presentation was queued.
    Presented,
    /// The window had no area, so nothing was presented.
    Hidden,
}

/// How a flip completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Its presentation was queued and has retired.
    Presented,
    /// The window had no area, so nothing was presented.
    Hidden,
    /// Its frame could not be captured, so nothing was presented and the
    /// previous frame stays on screen. The guest still sees the flip complete.
    Skipped(Error),
}

/// The host presentation target.
pub trait Screen {
    /// Whether `show` can take another frame now.
    fn ready(&mut self) -> Result<bool, crate::Error>;
    /// Copies `frame` and queues its presentation. `Hidden` means nothing was
    /// queued; `None` means not now, so the display offers the frame again
    /// later. `frame` is not used after this returns.
    fn show(&mut self, id: FlipId, frame: &Frame) -> Result<Option<Shown>, crate::Error>;
    /// Appends, in `show` order, each presented flip whose presentation has
    /// retired since the last call.
    fn retire(&mut self, done: &mut Vec<FlipId>) -> Result<(), crate::Error>;
    /// Waits for every presentation and releases the screen. A screen whose
    /// state is unknown refuses, and keeps its resources.
    fn finish(&mut self) -> Result<(), crate::Error>;
}

/// Answers whether a producer submission is still pending.
pub trait Producers {
    fn status(&self, token: Token) -> Result<Status, schedule::Error>;
}

impl Producers for schedule::Scheduler {
    fn status(&self, token: Token) -> Result<Status, schedule::Error> {
        schedule::Scheduler::status(self, token)
    }
}

/// Guest-visible flip state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlipStatus {
    pub submitted: u64,
    pub completed: u64,
    pub presented: u64,
    pub hidden: u64,
    pub skipped: u64,
    /// The guest-acknowledged buffer slot after the last completed flip;
    /// `None` before any flip and after a blank one.
    pub current: Option<usize>,
    /// The last completed flip's argument, or -1 before any.
    pub argument: i64,
    /// Flips submitted and not yet completed.
    pub pending: usize,
    pub dropped_events: u64,
}

/// A completed flip, in completion order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completed {
    pub id: FlipId,
    pub index: Option<usize>,
    pub argument: i64,
    pub outcome: Outcome,
    pub version: Option<(BackingId, u64)>,
}

#[derive(Clone, Copy)]
struct Group {
    attributes: Attributes,
    first: usize,
    count: usize,
}

/// A buffer's guest range and its canonical bytes. The mapping that holds the
/// range is looked up at each capture: a topology edit of other pages of the
/// same mapping replaces its handle but keeps these bytes (docs/DIRECT_MEMORY.md).
#[derive(Clone, Copy)]
struct Target {
    range: ByteRange,
    backing: BackingId,
    offset: usize,
}

impl Target {
    fn overlaps(&self, other: &Self) -> bool {
        let (a, b) = (self.range.len() as usize, other.range.len() as usize);
        self.backing == other.backing
            && self.offset < other.offset.saturating_add(b)
            && other.offset < self.offset.saturating_add(a)
    }
}

#[derive(Clone, Copy)]
struct Slot {
    group: usize,
    target: Target,
}

enum State {
    Waiting(Token),
    Ready(Frame),
    /// Queued on the screen; completes when it retires.
    Shown(Option<(BackingId, u64)>),
    Done(Outcome, Option<(BackingId, u64)>),
}

struct Entry {
    /// Only captures made through this display borrow from its spare pool.
    recycle: bool,
    id: FlipId,
    index: Option<usize>,
    argument: i64,
    state: State,
}

/// A flip waiting for its producer's publication.
struct Waiter {
    id: FlipId,
    token: Token,
    target: Option<(Target, Attributes)>,
}

/// Shared with the scheduler's observer.
#[derive(Default)]
struct Inbox {
    waiting: Vec<Waiter>,
    captured: Vec<(FlipId, Result<Frame, Error>)>,
    /// Waiting flips whose producer was cancelled without publishing.
    cancelled: Vec<(FlipId, schedule::Error)>,
    /// Pixel vectors of shown frames, reused for later captures.
    spare: Vec<Vec<u8>>,
}

fn lock(inbox: &Mutex<Inbox>) -> MutexGuard<'_, Inbox> {
    // The inbox holds plain data that a panic cannot leave half-updated.
    inbox.lock().unwrap_or_else(PoisonError::into_inner)
}

fn blank() -> Frame {
    Frame {
        attributes: None,
        pixels: Vec::new(),
        version: None,
    }
}

/// A buffer's range leased for reading: one lease per mapping that holds a
/// piece of it, in address order, all of one backing at contiguous offsets.
struct Leased {
    pieces: Vec<(CpuLease, ByteRange)>,
    backing: BackingId,
    version: u64,
    /// Canonical offset of the range's first byte.
    offset: usize,
}

/// Leases the live mappings that hold `range` for reading, without waiting.
/// Each piece is the mapping that holds the next byte; every piece must name
/// the first piece's backing at the offset that continues it, or the range is
/// `Stale`. Read leases of one backing coexist and exclude writers, so every
/// piece reads one version. A hole is `Memory(OutOfBounds)`, more than
/// [`MAX_PIECES`] mappings is `Capacity`, and a publication or CPU writer that
/// owns the backing is `Memory(Busy)`. O(k log M) for k pieces and M mappings.
fn lease_range(memory: &Memory, range: ByteRange) -> Result<Leased, Error> {
    let start = range.start().0;
    // `ByteRange::new` refused a range whose end overflows.
    let end = start + range.len();
    let mut pieces: Vec<(CpuLease, ByteRange)> = Vec::new();
    let mut first: Option<(BackingId, u64, usize)> = None;
    let mut at = start;
    while at < end {
        if pieces.len() == MAX_PIECES {
            return Err(Error::Capacity);
        }
        let mapping = memory.resolve(ByteRange::new(GuestVa(at), 1)?)?;
        let held = mapping.range();
        let piece_end = (held.start().0 + held.len()).min(end);
        let lease = memory.try_lease_read(mapping)?;
        let (backing, version) = lease.backing_version()?;
        let offset = usize::try_from(at - held.start().0)
            .ok()
            .and_then(|r| lease.backing_offset().checked_add(r))
            .ok_or(Error::Capacity)?;
        match first {
            None => first = Some((backing, version, offset)),
            Some((expected, _, base)) => {
                // `at - start` is below the range's length, which fits a
                // buffer of at most `MAX_FRAME_BYTES`.
                let continues = usize::try_from(at - start)
                    .ok()
                    .and_then(|r| base.checked_add(r));
                if backing != expected || continues != Some(offset) {
                    return Err(Error::Stale);
                }
            }
        }
        pieces.push((lease, ByteRange::new(GuestVa(at), piece_end - at)?));
        at = piece_end;
    }
    let (backing, version, offset) = first.ok_or(Error::Memory(nw_memory::Error::EmptyRange))?;
    Ok(Leased {
        pieces,
        backing,
        version,
        offset,
    })
}

/// Reads the buffer's current canonical bytes under read leases, through
/// whichever mappings hold its range now. Bytes of another backing or offset
/// are `Stale`.
fn read_current(
    memory: &Memory,
    spare: &mut Vec<Vec<u8>>,
    target: Target,
    attributes: Attributes,
) -> Result<Frame, Error> {
    let leased = lease_range(memory, target.range)?;
    if leased.backing != target.backing || leased.offset != target.offset {
        return Err(Error::Stale);
    }
    let mut pixels = spare.pop().unwrap_or_default();
    pixels.resize(target.range.len() as usize, 0);
    let start = target.range.start().0;
    for (lease, piece) in &leased.pieces {
        // Pieces lie inside the target's range, in order.
        let at = (piece.start().0 - start) as usize;
        lease.read(piece.start(), &mut pixels[at..at + piece.len() as usize])?;
    }
    Ok(Frame {
        attributes: Some(attributes),
        pixels,
        version: Some((leased.backing, leased.version)),
    })
}

/// Captures a waiting flip's frame at `published`, which is its producer's
/// publication. A buffer that one write of the publication covers is copied
/// from those bytes, at the version they created, whatever a CPU writer has
/// done since. Any other buffer is read under a lease now. Nothing later has
/// published, so that read includes every submission up to the producer, and
/// any CPU writes since, as a console's scanout would.
fn capture(
    memory: &Memory,
    spare: &mut Vec<Vec<u8>>,
    target: Option<(Target, Attributes)>,
    published: &Published<'_>,
) -> Result<Frame, Error> {
    let Some((target, attributes)) = target else {
        return Ok(blank());
    };
    let len = target.range.len() as usize;
    let output = published
        .outputs
        .iter()
        .find(|output| output.0 == target.backing)
        .map(|output| output.1);
    let written = published.writes.iter().find(|w| {
        w.backing == target.backing
            && w.offset <= target.offset
            && target
                .offset
                .checked_add(len)
                .is_some_and(|end| end <= w.offset.saturating_add(w.bytes.len()))
    });
    if let (Some(version), Some(written)) = (output, written) {
        let start = target.offset - written.offset;
        let mut pixels = spare.pop().unwrap_or_default();
        pixels.clear();
        pixels.extend_from_slice(&written.bytes[start..start + len]);
        return Ok(Frame {
            attributes: Some(attributes),
            pixels,
            version: Some((target.backing, version)),
        });
    }
    let frame = read_current(memory, spare, target, attributes)?;
    match (output, frame.version) {
        (Some(expected), Some((_, version))) if version < expected => Err(Error::Stale),
        _ => Ok(frame),
    }
}

pub struct Display<S: Screen> {
    memory: Memory,
    screen: S,
    groups: [Option<Group>; MAX_GROUPS],
    slots: [Option<Slot>; MAX_BUFFERS],
    entries: VecDeque<Entry>,
    status: FlipStatus,
    events: VecDeque<Completed>,
    inbox: Arc<Mutex<Inbox>>,
    failure: Option<Error>,
    closing: bool,
}

impl<S: Screen> Display<S> {
    pub fn new(memory: Memory, screen: S) -> Self {
        Self {
            memory,
            screen,
            groups: [None; MAX_GROUPS],
            slots: [None; MAX_BUFFERS],
            entries: VecDeque::new(),
            status: FlipStatus {
                argument: -1,
                ..FlipStatus::default()
            },
            events: VecDeque::new(),
            inbox: Arc::default(),
            failure: None,
            closing: false,
        }
    }

    /// Shared reference to the underlying presentation screen.
    pub fn screen(&self) -> &S {
        &self.screen
    }

    /// Mutable reference to the underlying presentation screen.
    pub fn screen_mut(&mut self) -> &mut S {
        &mut self.screen
    }

    /// The observer to install with `Scheduler::set_observer` before any
    /// flip waits for a producer. It captures each waiting flip's frame at its
    /// producer's publication, on every path that publishes. O(W * (O + P)) per
    /// publication for W waiting flips, O output backings, and P written ranges,
    /// plus one copy of each captured frame.
    pub fn observer(&self) -> Observer {
        let (memory, inbox) = (self.memory.clone(), self.inbox.clone());
        Box::new(move |published: Published<'_>| {
            let mut inbox = lock(&inbox);
            let Inbox {
                waiting,
                captured,
                spare,
                ..
            } = &mut *inbox;
            waiting.retain(|waiter| {
                if waiter.token != published.token {
                    return true;
                }
                let frame = capture(&memory, spare, waiter.target, &published);
                captured.push((waiter.id, frame));
                false
            });
        })
    }

    /// The observer to install with `Scheduler::set_cancellation_observer`
    /// next to [`Self::observer`]. It records each waiting flip whose producer
    /// is cancelled without publishing, when the scheduler cancels it, so the
    /// flip's outcome does not depend on how long the scheduler keeps it for
    /// `status`. O(W) per cancellation for W waiting flips.
    pub fn cancellation_observer(&self) -> CancellationObserver {
        let inbox = self.inbox.clone();
        Box::new(move |token: Token, error: schedule::Error| {
            let mut inbox = lock(&inbox);
            let Inbox {
                waiting, cancelled, ..
            } = &mut *inbox;
            waiting.retain(|waiter| {
                if waiter.token != token {
                    return true;
                }
                cancelled.push((waiter.id, error));
                false
            });
        })
    }

    fn check(&self) -> Result<(), Error> {
        match self.failure {
            Some(e) => Err(e),
            None if self.closing => Err(Error::Shutdown),
            None => Ok(()),
        }
    }

    fn fail(&mut self, error: Error) -> Error {
        self.failure.get_or_insert(error);
        self.closing = true;
        error
    }

    /// Resolves a buffer of `bytes` at `address` to its canonical bytes, held
    /// by one or more live mappings of one backing at contiguous offsets.
    /// Refused with `Memory(Busy)` while a publication or a CPU writer owns
    /// the backing.
    fn resolve(&self, address: GuestVa, bytes: usize) -> Result<Target, Error> {
        let range = ByteRange::new(address, bytes as u64)?;
        let leased = lease_range(&self.memory, range)?;
        Ok(Target {
            range,
            backing: leased.backing,
            offset: leased.offset,
        })
    }

    fn overlapping(targets: &[Target]) -> bool {
        targets
            .iter()
            .enumerate()
            .any(|(i, a)| targets[i + 1..].iter().any(|b| a.overlaps(b)))
    }

    /// Registers `addresses` in slots `first..first + addresses.len()` with
    /// one set of attributes. O(S^2) for S <= `MAX_BUFFERS` slots.
    pub fn register_buffers(
        &mut self,
        first: usize,
        addresses: &[GuestVa],
        attributes: Attributes,
    ) -> Result<usize, Error> {
        self.check()?;
        let bytes = attributes.bytes()?;
        let end = first
            .checked_add(addresses.len())
            .filter(|&end| !addresses.is_empty() && end <= MAX_BUFFERS)
            .ok_or(Error::InvalidIndex)?;
        if self.slots[first..end].iter().any(Option::is_some) {
            return Err(Error::SlotOccupied);
        }
        let group = self
            .groups
            .iter()
            .position(Option::is_none)
            .ok_or(Error::NoGroup)?;
        let mut new = Vec::with_capacity(addresses.len());
        for &address in addresses {
            new.push(self.resolve(address, bytes)?);
        }
        let mut all: Vec<Target> = self.slots.iter().flatten().map(|s| s.target).collect();
        all.extend_from_slice(&new);
        if Self::overlapping(&all) {
            return Err(Error::Overlap);
        }
        for (slot, target) in self.slots[first..end].iter_mut().zip(new) {
            *slot = Some(Slot { group, target });
        }
        self.groups[group] = Some(Group {
            attributes,
            first,
            count: end - first,
        });
        Ok(group)
    }

    fn group(&self, group: usize) -> Result<Group, Error> {
        self.groups
            .get(group)
            .copied()
            .flatten()
            .ok_or(Error::UnknownGroup)
    }

    fn group_busy(&self, group: Group) -> bool {
        (group.first..group.first + group.count).any(|index| self.in_use(index))
    }

    /// Removes a group whose buffers are neither queued nor on screen.
    pub fn unregister(&mut self, group: usize) -> Result<(), Error> {
        self.check()?;
        let found = self.group(group)?;
        if self.group_busy(found) {
            return Err(Error::Busy);
        }
        self.slots[found.first..found.first + found.count].fill(None);
        self.groups[group] = None;
        Ok(())
    }

    /// Changes a group's attributes for flips queued from now on. Queued flips
    /// keep the attributes they were queued with. O(S^2).
    pub fn change_attributes(&mut self, group: usize, attributes: Attributes) -> Result<(), Error> {
        self.check()?;
        let found = self.group(group)?;
        let bytes = attributes.bytes()?;
        let mut resolved = Vec::with_capacity(found.count);
        for index in found.first..found.first + found.count {
            let slot = self.slots[index].ok_or(Error::InvalidIndex)?;
            resolved.push(self.resolve(slot.target.range.start(), bytes)?);
        }
        let others = self.slots.iter().flatten().filter(|s| s.group != group);
        let mut all: Vec<Target> = others.map(|s| s.target).collect();
        all.extend_from_slice(&resolved);
        if Self::overlapping(&all) {
            return Err(Error::Overlap);
        }
        for (index, target) in (found.first..).zip(resolved) {
            if let Some(slot) = &mut self.slots[index] {
                slot.target = target;
            }
        }
        self.groups[group] = Some(Group {
            attributes,
            ..found
        });
        Ok(())
    }

    /// Whether the guest must not write slot `index`: a pending flip shows
    /// it, or it is on screen until a later flip completes.
    pub fn in_use(&self, index: usize) -> bool {
        self.status.current == Some(index) || self.entries.iter().any(|e| e.index == Some(index))
    }

    /// Queues a flip. A refused flip changes nothing.
    pub fn submit_flip(
        &mut self,
        request: FlipRequest,
        producers: &impl Producers,
    ) -> Result<FlipId, Error> {
        self.check()?;
        if self.entries.len() >= MAX_PENDING {
            return Err(Error::QueueFull);
        }
        let target = match request.index {
            None => None,
            Some(index) => {
                let slot = self
                    .slots
                    .get(index)
                    .copied()
                    .flatten()
                    .ok_or(Error::InvalidIndex)?;
                Some((slot.target, self.group(slot.group)?.attributes))
            }
        };
        let id = FlipId(self.status.submitted + 1);
        let state = match (request.source, target) {
            (FlipSource::Current, None) => State::Ready(blank()),
            (FlipSource::Current, Some((target, attributes))) => {
                let spare = &mut lock(&self.inbox).spare;
                State::Ready(read_current(&self.memory, spare, target, attributes)?)
            }
            // `producers` is borrowed, so nothing publishes between this
            // status and the waiter's registration.
            (FlipSource::After(token), target) => match producers.status(token) {
                Ok(Status::Submitted | Status::GpuComplete) => {
                    lock(&self.inbox).waiting.push(Waiter { id, token, target });
                    State::Waiting(token)
                }
                Ok(Status::CpuVisible) => return Err(Error::MissedPublication),
                Err(e) if skips_flip(e) => return Err(Error::ProducerCancelled(e)),
                Err(e) => return Err(Error::Producer(e)),
            },
        };
        self.entries.push_back(Entry {
            recycle: true,
            id,
            index: request.index,
            argument: request.argument,
            state,
        });
        self.status.submitted = id.0;
        self.status.pending = self.entries.len();
        Ok(id)
    }

    /// Preflight the bounded queue before the provider copies canonical bytes.
    #[cfg(any(windows, test))]
    pub(crate) fn can_submit_captured(&self) -> Result<(), Error> {
        self.check()?;
        if self.entries.len() >= MAX_PENDING {
            return Err(Error::QueueFull);
        }
        self.status
            .submitted
            .checked_add(1)
            .ok_or(Error::Capacity)?;
        Ok(())
    }

    /// Admit an owned snapshot made at the provider's ordered flip point.
    /// It needs no producer observer and never retains guest memory authority.
    #[cfg(any(windows, test))]
    pub(crate) fn submit_captured(&mut self, frame: Frame, argument: i64) -> Result<FlipId, Error> {
        self.can_submit_captured()?;
        let valid = match frame.attributes {
            Some(attributes) => {
                attributes.bytes()? == frame.pixels.len() && frame.version.is_some()
            }
            None => frame.pixels.is_empty() && frame.version.is_none(),
        };
        if !valid {
            return Err(Error::InvalidAttributes);
        }
        let id = FlipId(self.status.submitted + 1);
        self.entries.push_back(Entry {
            recycle: false,
            id,
            index: None,
            argument,
            state: State::Ready(frame),
        });
        self.status.submitted = id.0;
        self.status.pending = self.entries.len();
        Ok(id)
    }

    fn complete(&mut self, entry: Entry, outcome: Outcome, version: Option<(BackingId, u64)>) {
        self.status.completed += 1;
        match outcome {
            Outcome::Presented => self.status.presented += 1,
            Outcome::Hidden => self.status.hidden += 1,
            Outcome::Skipped(_) => self.status.skipped += 1,
        }
        self.status.current = entry.index;
        self.status.argument = entry.argument;
        if self.events.len() == MAX_EVENTS {
            self.events.pop_front();
            self.status.dropped_events += 1;
        }
        self.events.push_back(Completed {
            id: entry.id,
            index: entry.index,
            argument: entry.argument,
            outcome,
            version,
        });
    }

    fn complete_prefix(&mut self) {
        while let Some(State::Done(outcome, version)) = self.entries.front().map(|e| &e.state) {
            let (outcome, version) = (*outcome, *version);
            if let Some(entry) = self.entries.pop_front() {
                self.complete(entry, outcome, version);
            }
        }
        self.status.pending = self.entries.len();
    }

    /// Takes the frames the observer captured and the cancellations the
    /// cancellation observer recorded, then checks that no waiting flip's
    /// producer published unobserved. A flip whose producer's walk was
    /// cancelled without publishing is skipped; other producer failures are
    /// terminal. Without the cancellation observer, a cancellation is known
    /// only while the scheduler keeps its outcome for `status`.
    fn collect(&mut self, producers: &impl Producers) -> Result<(), Error> {
        let (captured, cancelled) = {
            let mut inbox = lock(&self.inbox);
            let captured = std::mem::take(&mut inbox.captured);
            (captured, std::mem::take(&mut inbox.cancelled))
        };
        for (id, frame) in captured {
            let entry = self.entries.iter_mut().find(|e| e.id == id);
            let Some(entry) = entry.filter(|e| matches!(e.state, State::Waiting(_))) else {
                continue;
            };
            entry.state = match frame {
                Ok(frame) => State::Ready(frame),
                Err(e) => State::Done(Outcome::Skipped(e), None),
            };
        }
        let mut failure = None;
        for (id, error) in cancelled {
            let entry = self.entries.iter_mut().find(|e| e.id == id);
            let Some(entry) = entry.filter(|e| matches!(e.state, State::Waiting(_))) else {
                continue;
            };
            if skips_flip(error) {
                // Nothing was published, so nothing was captured: the
                // previous frame stays on screen.
                let skipped = Outcome::Skipped(Error::ProducerCancelled(error));
                entry.state = State::Done(skipped, None);
            } else {
                failure.get_or_insert(Error::Producer(error));
            }
        }
        if let Some(error) = failure {
            return Err(self.fail(error));
        }
        for entry in &mut self.entries {
            if let State::Waiting(token) = entry.state {
                match producers.status(token) {
                    Ok(Status::Submitted | Status::GpuComplete) => {}
                    Ok(Status::CpuVisible) => {
                        failure = Some(Error::MissedPublication);
                        break;
                    }
                    Err(e) if skips_flip(e) => {
                        // Nothing was published, so the observer captured
                        // nothing: the previous frame stays on screen.
                        lock(&self.inbox).waiting.retain(|w| w.id != entry.id);
                        let skipped = Outcome::Skipped(Error::ProducerCancelled(e));
                        entry.state = State::Done(skipped, None);
                    }
                    Err(e) => {
                        failure = Some(Error::Producer(e));
                        break;
                    }
                }
            }
        }
        match failure {
            Some(error) => Err(self.fail(error)),
            None => Ok(()),
        }
    }

    /// Retires presented flips, completes them in order and shows captured
    /// flips while the screen has room. The display itself never waits; what
    /// `Screen::show` may wait for is the screen's own. O(P) per flip for
    /// P <= `MAX_PENDING`.
    pub fn pump(&mut self, producers: &impl Producers) -> Result<FlipStatus, Error> {
        if let Some(e) = self.failure {
            return Err(e);
        }
        let mut done = Vec::new();
        self.screen
            .retire(&mut done)
            .map_err(|e| self.fail(Error::Screen(e)))?;
        for id in done {
            // Retirements come in show order, so the first shown entry is next.
            let next = self
                .entries
                .iter_mut()
                .find(|e| matches!(e.state, State::Shown(_)));
            match next {
                Some(entry) if entry.id == id => {
                    let State::Shown(version) = entry.state else {
                        unreachable!("matched above");
                    };
                    entry.state = State::Done(Outcome::Presented, version);
                }
                _ => return Err(self.fail(Error::InvalidRetirement)),
            }
        }
        self.collect(producers)?;
        self.complete_prefix();
        for i in 0..self.entries.len() {
            match self.entries[i].state {
                State::Shown(_) | State::Done(..) => continue,
                State::Waiting(_) => break,
                State::Ready(_) => {}
            }
            if !self
                .screen
                .ready()
                .map_err(|e| self.fail(Error::Screen(e)))?
            {
                break;
            }
            let id = self.entries[i].id;
            let State::Ready(frame) =
                std::mem::replace(&mut self.entries[i].state, State::Shown(None))
            else {
                unreachable!("matched above");
            };
            let shown = self
                .screen
                .show(id, &frame)
                .map_err(|e| self.fail(Error::Screen(e)))?;
            match shown {
                None => {
                    self.entries[i].state = State::Ready(frame);
                    break;
                }
                Some(Shown::Presented) => {
                    self.entries[i].state = State::Shown(frame.version);
                }
                Some(Shown::Hidden) => {
                    self.entries[i].state = State::Done(Outcome::Hidden, frame.version);
                }
            }
            let spare = &mut lock(&self.inbox).spare;
            if self.entries[i].recycle && spare.len() < MAX_PENDING && frame.pixels.capacity() > 0 {
                spare.push(frame.pixels);
            }
        }
        self.complete_prefix();
        Ok(self.status)
    }

    /// Current flip queue status and counters.
    pub fn status(&self) -> FlipStatus {
        self.status
    }

    /// Takes the completion events recorded since the last call.
    pub fn take_events(&mut self) -> Vec<Completed> {
        self.events.drain(..).collect()
    }

    /// Stops admission. Times out while flips are pending; call again after
    /// progress. After a failure, the screen still finishes what it queued,
    /// unless its own state is unknown, and the failure is returned.
    pub fn finish(&mut self, producers: &impl Producers) -> Result<(), Error> {
        self.closing = true;
        if let Some(e) = self.failure {
            let finished = self.screen.finish();
            return Err(match finished {
                Err(screen) if !matches!(e, Error::Screen(_) | Error::InvalidRetirement) => {
                    Error::Screen(screen)
                }
                _ => e,
            });
        }
        self.pump(producers)?;
        if !self.entries.is_empty() {
            return Err(Error::Timeout);
        }
        self.screen
            .finish()
            .map_err(|e| self.fail(Error::Screen(e)))
    }
}
