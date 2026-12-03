//! Guest display buffers and flips, and their hand-over to a host screen (#144).
//!
//! The guest registers groups of linear color buffers in canonical memory and
//! queues flips. A flip either shows the buffer's current published bytes, or
//! the exact canonical version that one scheduler submission publishes. Bytes
//! are captured under a read lease at that version, so later guest writes to
//! the same buffer cannot change a queued frame. Flips complete in order, only
//! after the screen retires their presentation, and a buffer stays in use
//! until a later flip has replaced it on screen.
//!
//! This module only models the guest contract and ordering. Decoding the
//! guest's display calls and arguments belongs to the service layer (#141),
//! and turning guest command buffers into scheduler submissions to #142.
#![forbid(unsafe_code)]

use std::collections::VecDeque;

use nw_memory::{BackingId, ByteRange, GuestVa, Mapping, Memory};

use crate::schedule::{self, Published, Status, Token};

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
    /// Two registered buffers share guest addresses.
    Overlap,
    /// A buffer of the group is queued or on screen.
    Busy,
    QueueFull,
    /// The producer submission had already published when the flip was
    /// queued, or published without being observed, so its exact version
    /// cannot be proven.
    MissedPublication,
    /// The producer submission did not write the buffer's backing.
    NotProduced,
    /// The buffer's canonical version differs from the one to be shown.
    Stale,
    Memory(nw_memory::Error),
    Producer(schedule::Error),
    Screen(crate::Error),
    /// The screen reported an unknown or out-of-order retirement.
    InvalidRetirement,
    /// Flips remain pending; call again after progress.
    Timeout,
    Shutdown,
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
    /// The exact version that this not-yet-published submission writes. The
    /// flip waits for it, and it must be passed to [`Display::observe`].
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
    /// The canonical backing and version the pixels were read at.
    pub version: Option<(BackingId, u64)>,
}

/// How a flip completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    /// Its presentation was queued and has retired.
    Presented,
    /// The window had no area, so nothing was presented.
    Hidden,
}

/// The host presentation target.
pub trait Screen {
    /// Whether `show` can take another frame now, without waiting.
    fn ready(&mut self) -> Result<bool, crate::Error>;
    /// Copies `frame` and queues its presentation. `Hidden` means nothing was
    /// queued. `frame` is not used after this returns.
    fn show(&mut self, id: FlipId, frame: &Frame) -> Result<Shown, crate::Error>;
    /// Appends, in `show` order, each presented flip whose presentation has
    /// retired since the last call.
    fn retire(&mut self, done: &mut Vec<FlipId>) -> Result<(), crate::Error>;
    /// Waits for every presentation and releases the screen.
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
    /// The slot on screen after the last completed flip; `None` before any
    /// flip and after a blank one.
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
    pub shown: Shown,
    pub version: Option<(BackingId, u64)>,
}

#[derive(Clone, Copy)]
struct Group {
    attributes: Attributes,
    first: usize,
    count: usize,
}

#[derive(Clone, Copy)]
struct Slot {
    group: usize,
    address: GuestVa,
    mapping: Mapping,
}

enum State {
    Waiting(Token),
    Ready(Frame),
    /// Queued on the screen; completes when it retires.
    Shown(Option<(BackingId, u64)>),
    Done(Shown, Option<(BackingId, u64)>),
}

struct Entry {
    id: FlipId,
    index: Option<usize>,
    argument: i64,
    attributes: Option<Attributes>,
    target: Option<(Mapping, ByteRange)>,
    state: State,
}

pub struct Display<S: Screen> {
    memory: Memory,
    screen: S,
    groups: [Option<Group>; MAX_GROUPS],
    slots: [Option<Slot>; MAX_BUFFERS],
    entries: VecDeque<Entry>,
    status: FlipStatus,
    events: VecDeque<Completed>,
    /// Pixel vectors of shown frames, reused for later captures.
    spare: Vec<Vec<u8>>,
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
            spare: Vec::new(),
            failure: None,
            closing: false,
        }
    }

    pub fn screen(&self) -> &S {
        &self.screen
    }

    pub fn screen_mut(&mut self) -> &mut S {
        &mut self.screen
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

    /// Resolves the one live mapping that holds a buffer of `bytes` at `address`.
    fn resolve(&self, address: GuestVa, bytes: usize) -> Result<(Mapping, ByteRange), Error> {
        let range = ByteRange::new(address, bytes as u64)?;
        Ok((self.memory.resolve(range)?, range))
    }

    /// Registers `addresses` in slots `first..first + addresses.len()` with
    /// one set of attributes. O(B^2) for B <= `MAX_BUFFERS` registered slots.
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
            let (mapping, range) = self.resolve(address, bytes)?;
            new.push((address, mapping, range));
        }
        let existing = self.slots.iter().flatten().map(|slot| {
            let bytes = self.groups[slot.group].map_or(0, |g| g.attributes.bytes().unwrap_or(0));
            (slot.address.0, bytes as u64)
        });
        let mut intervals: Vec<(u64, u64)> = existing.collect();
        intervals.extend(new.iter().map(|(a, _, r)| (a.0, r.len())));
        for (i, &(a, a_len)) in intervals.iter().enumerate() {
            for &(b, b_len) in &intervals[i + 1..] {
                if a < b + b_len && b < a + a_len {
                    return Err(Error::Overlap);
                }
            }
        }
        for (slot, (address, mapping, _)) in self.slots[first..end].iter_mut().zip(new) {
            *slot = Some(Slot {
                group,
                address,
                mapping,
            });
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
    /// keep the attributes they were queued with.
    pub fn change_attributes(&mut self, group: usize, attributes: Attributes) -> Result<(), Error> {
        self.check()?;
        let found = self.group(group)?;
        let bytes = attributes.bytes()?;
        let mut resolved = Vec::with_capacity(found.count);
        for index in found.first..found.first + found.count {
            let slot = self.slots[index].ok_or(Error::InvalidIndex)?;
            resolved.push(self.resolve(slot.address, bytes)?.0);
        }
        let others = self.slots.iter().enumerate().filter_map(|(index, slot)| {
            let slot = (*slot)?;
            (slot.group != group).then(|| {
                let bytes =
                    self.groups[slot.group].map_or(0, |g| g.attributes.bytes().unwrap_or(0));
                (index, slot.address.0, bytes as u64)
            })
        });
        for (_, other, other_len) in others {
            for index in found.first..found.first + found.count {
                let start = self.slots[index].ok_or(Error::InvalidIndex)?.address.0;
                if start < other + other_len && other < start + bytes as u64 {
                    return Err(Error::Overlap);
                }
            }
        }
        for (index, mapping) in (found.first..).zip(resolved) {
            if let Some(slot) = &mut self.slots[index] {
                slot.mapping = mapping;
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

    /// Reads a queued flip's buffer under a read lease. With `outputs`, the
    /// backing must be one of them, at exactly the version listed.
    fn capture(
        memory: &Memory,
        spare: &mut Vec<Vec<u8>>,
        target: Option<(Mapping, ByteRange)>,
        attributes: Option<Attributes>,
        outputs: Option<&[(BackingId, u64)]>,
    ) -> Result<Frame, Error> {
        let (Some((mapping, range)), Some(attributes)) = (target, attributes) else {
            return Ok(Frame {
                attributes: None,
                pixels: Vec::new(),
                version: None,
            });
        };
        let lease = memory.try_lease_read(mapping)?;
        let (backing, version) = lease.backing_version()?;
        if let Some(outputs) = outputs {
            match outputs.iter().find(|output| output.0 == backing) {
                None => return Err(Error::NotProduced),
                Some(&(_, expected)) if expected != version => return Err(Error::Stale),
                Some(_) => {}
            }
        }
        let mut pixels = spare.pop().unwrap_or_default();
        pixels.resize(range.len() as usize, 0);
        lease.read(range.start(), &mut pixels)?;
        Ok(Frame {
            attributes: Some(attributes),
            pixels,
            version: Some((backing, version)),
        })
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
        let (attributes, target) = match request.index {
            None => (None, None),
            Some(index) => {
                let slot = self
                    .slots
                    .get(index)
                    .copied()
                    .flatten()
                    .ok_or(Error::InvalidIndex)?;
                let attributes = self.group(slot.group)?.attributes;
                let range = ByteRange::new(slot.address, attributes.bytes()? as u64)?;
                (Some(attributes), Some((slot.mapping, range)))
            }
        };
        let id = FlipId(self.status.submitted + 1);
        let state = match request.source {
            FlipSource::Current => State::Ready(Self::capture(
                &self.memory,
                &mut self.spare,
                target,
                attributes,
                None,
            )?),
            FlipSource::After(token) => match producers.status(token) {
                Ok(Status::Submitted | Status::GpuComplete) => State::Waiting(token),
                Ok(Status::CpuVisible) => return Err(Error::MissedPublication),
                Err(e) => return Err(Error::Producer(e)),
            },
        };
        self.entries.push_back(Entry {
            id,
            index: request.index,
            argument: request.argument,
            attributes,
            target,
            state,
        });
        self.status.submitted = id.0;
        self.status.pending = self.entries.len();
        Ok(id)
    }

    /// Captures every flip waiting for `published`, at the version it
    /// created. Call it from the scheduler's publication observer. A failure
    /// is kept and reported by the next call.
    pub fn observe(&mut self, published: Published<'_>) {
        if self.failure.is_some() {
            return;
        }
        let mut failure = None;
        for entry in &mut self.entries {
            if !matches!(entry.state, State::Waiting(token) if token == published.token) {
                continue;
            }
            let outputs = Some(published.outputs);
            match Self::capture(
                &self.memory,
                &mut self.spare,
                entry.target,
                entry.attributes,
                outputs,
            ) {
                Ok(frame) => entry.state = State::Ready(frame),
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = failure {
            self.fail(e);
        }
    }

    fn complete(&mut self, entry: Entry, shown: Shown, version: Option<(BackingId, u64)>) {
        self.status.completed += 1;
        match shown {
            Shown::Presented => self.status.presented += 1,
            Shown::Hidden => self.status.hidden += 1,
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
            shown,
            version,
        });
    }

    fn complete_prefix(&mut self) {
        while let Some(State::Done(shown, version)) = self.entries.front().map(|e| &e.state) {
            let (shown, version) = (*shown, *version);
            if let Some(entry) = self.entries.pop_front() {
                self.complete(entry, shown, version);
            }
        }
        self.status.pending = self.entries.len();
    }

    /// Retires presented flips, completes them in order and shows captured
    /// flips while the screen has room. Never waits. O(P) per flip for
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
                    entry.state = State::Done(Shown::Presented, version);
                }
                _ => return Err(self.fail(Error::InvalidRetirement)),
            }
        }
        self.complete_prefix();
        for entry in &self.entries {
            if let State::Waiting(token) = entry.state {
                match producers.status(token) {
                    Ok(Status::Submitted | Status::GpuComplete) => {}
                    Ok(Status::CpuVisible) => return Err(self.fail(Error::MissedPublication)),
                    Err(e) => return Err(self.fail(Error::Producer(e))),
                }
            }
        }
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
            self.entries[i].state = match shown {
                Shown::Presented => State::Shown(frame.version),
                Shown::Hidden => State::Done(Shown::Hidden, frame.version),
            };
            if self.spare.len() < MAX_PENDING && frame.pixels.capacity() > 0 {
                self.spare.push(frame.pixels);
            }
        }
        self.complete_prefix();
        Ok(self.status)
    }

    pub fn status(&self) -> FlipStatus {
        self.status
    }

    /// Takes the completion events recorded since the last call.
    pub fn take_events(&mut self) -> Vec<Completed> {
        self.events.drain(..).collect()
    }

    /// Stops admission. Times out while flips are pending; call again after
    /// progress. After a failure, waits for what the screen already queued
    /// and returns the failure.
    pub fn finish(&mut self, producers: &impl Producers) -> Result<(), Error> {
        self.closing = true;
        if let Some(e) = self.failure {
            if !matches!(e, Error::Screen(_) | Error::InvalidRetirement) {
                self.screen.finish().map_err(Error::Screen)?;
            }
            return Err(e);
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
