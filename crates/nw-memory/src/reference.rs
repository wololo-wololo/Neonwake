//! CPU-only canonical backing model. No guest pointers or GPU mappings are exposed.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

static NEXT_BACKING: AtomicU64 = AtomicU64::new(1);
static NEXT_MAPPING: AtomicU64 = AtomicU64::new(1);

fn fresh(counter: &AtomicU64) -> Result<u64, Error> {
    counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .map_err(|_| Error::Overflow)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GuestVa(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BackingId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappingGeneration(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteRange {
    start: GuestVa,
    end: GuestVa,
}

impl ByteRange {
    pub fn new(start: GuestVa, size: u64) -> Result<Self, Error> {
        if size == 0 {
            return Err(Error::EmptyRange);
        }
        let end = start.0.checked_add(size).ok_or(Error::Overflow)?;
        Ok(Self {
            start,
            end: GuestVa(end),
        })
    }

    pub fn start(self) -> GuestVa {
        self.start
    }
    pub fn len(self) -> u64 {
        self.end.0 - self.start.0
    }
    pub fn is_empty(self) -> bool {
        false
    }

    fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }

    fn contains(self, other: Self) -> bool {
        self.start <= other.start && other.end <= self.end
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protection {
    None,
    Read,
    ReadWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapping {
    range: ByteRange,
    generation: MappingGeneration,
}

impl Mapping {
    pub fn range(self) -> ByteRange {
        self.range
    }
    pub fn generation(self) -> MappingGeneration {
        self.generation
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    EmptyRange,
    Overflow,
    Capacity,
    UnknownBacking,
    BackingInUse,
    Overlap,
    StaleMapping,
    OutOfBounds,
    Permission,
    Poisoned,
}

struct Backing {
    bytes: Vec<u8>,
    content_generation: u64,
}
struct View {
    mapping: Mapping,
    backing: BackingId,
    offset: usize,
    protection: Protection,
}
struct State {
    backings: BTreeMap<BackingId, Backing>,
    views: BTreeMap<GuestVa, View>,
    allocated: usize,
}

/// Serializes all CPU access and mapping mutation. Callers must not reenter this
/// service while holding a lease. Host/GPU access will require a separate protocol.
pub struct Memory {
    state: Mutex<State>,
    limit: usize,
}

impl Memory {
    pub fn new(limit: usize) -> Self {
        Self {
            state: Mutex::new(State {
                backings: BTreeMap::new(),
                views: BTreeMap::new(),
                allocated: 0,
            }),
            limit,
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>, Error> {
        self.state.lock().map_err(|_| Error::Poisoned)
    }

    pub fn allocate(&self, size: usize) -> Result<BackingId, Error> {
        if size == 0 {
            return Err(Error::EmptyRange);
        }
        let mut state = self.lock()?;
        let total = state.allocated.checked_add(size).ok_or(Error::Overflow)?;
        if total > self.limit {
            return Err(Error::Capacity);
        }
        let id = BackingId(fresh(&NEXT_BACKING)?);
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(|_| Error::Capacity)?;
        bytes.resize(size, 0);
        state.backings.insert(
            id,
            Backing {
                bytes,
                content_generation: 0,
            },
        );
        state.allocated = total;
        Ok(id)
    }

    pub fn free(&self, id: BackingId) -> Result<(), Error> {
        let mut state = self.lock()?;
        if state.views.values().any(|v| v.backing == id) {
            return Err(Error::BackingInUse);
        }
        let backing = state.backings.remove(&id).ok_or(Error::UnknownBacking)?;
        state.allocated -= backing.bytes.len();
        Ok(())
    }

    pub fn map(
        &self,
        range: ByteRange,
        id: BackingId,
        offset: u64,
        protection: Protection,
    ) -> Result<Mapping, Error> {
        let mut state = self.lock()?;
        let backing = state.backings.get(&id).ok_or(Error::UnknownBacking)?;
        let end = offset.checked_add(range.len()).ok_or(Error::Overflow)?;
        if end > backing.bytes.len() as u64 {
            return Err(Error::OutOfBounds);
        }
        if state
            .views
            .values()
            .any(|v| v.mapping.range.overlaps(range))
        {
            return Err(Error::Overlap);
        }
        let generation = MappingGeneration(fresh(&NEXT_MAPPING)?);
        let mapping = Mapping { range, generation };
        state.views.insert(
            range.start,
            View {
                mapping,
                backing: id,
                offset: usize::try_from(offset).map_err(|_| Error::Overflow)?,
                protection,
            },
        );
        Ok(mapping)
    }

    pub fn unmap(&self, mapping: Mapping) -> Result<(), Error> {
        let mut state = self.lock()?;
        Self::view(&state, mapping)?;
        state.views.remove(&mapping.range.start);
        Ok(())
    }

    pub fn protect(&self, mapping: Mapping, protection: Protection) -> Result<(), Error> {
        let mut state = self.lock()?;
        Self::view(&state, mapping)?;
        state
            .views
            .get_mut(&mapping.range.start)
            .ok_or(Error::StaleMapping)?
            .protection = protection;
        Ok(())
    }

    fn view(state: &State, mapping: Mapping) -> Result<&View, Error> {
        state
            .views
            .get(&mapping.range.start)
            .filter(|v| v.mapping == mapping)
            .ok_or(Error::StaleMapping)
    }

    pub fn lease(&self, mapping: Mapping) -> Result<CpuLease<'_>, Error> {
        let state = self.lock()?;
        Self::view(&state, mapping)?;
        Ok(CpuLease { state, mapping })
    }
}

/// Exclusive CPU transaction. Copies only: no references escape into guest storage.
/// The lock prevents protect/unmap/free or alias access until this value is dropped.
pub struct CpuLease<'a> {
    state: MutexGuard<'a, State>,
    mapping: Mapping,
}

impl CpuLease<'_> {
    fn resolve(
        &self,
        address: GuestVa,
        size: usize,
        write: bool,
    ) -> Result<(BackingId, usize), Error> {
        let range = ByteRange::new(address, u64::try_from(size).map_err(|_| Error::Overflow)?)?;
        let view = Memory::view(&self.state, self.mapping)?;
        if !view.mapping.range.contains(range) {
            return Err(Error::OutOfBounds);
        }
        if view.protection == Protection::None
            || (write && view.protection != Protection::ReadWrite)
        {
            return Err(Error::Permission);
        }
        let delta =
            usize::try_from(address.0 - view.mapping.range.start.0).map_err(|_| Error::Overflow)?;
        Ok((
            view.backing,
            view.offset.checked_add(delta).ok_or(Error::Overflow)?,
        ))
    }

    pub fn read(&self, address: GuestVa, output: &mut [u8]) -> Result<(), Error> {
        let (id, offset) = self.resolve(address, output.len(), false)?;
        let backing = self.state.backings.get(&id).ok_or(Error::UnknownBacking)?;
        output.copy_from_slice(&backing.bytes[offset..offset + output.len()]);
        Ok(())
    }

    pub fn write(&mut self, address: GuestVa, input: &[u8]) -> Result<(), Error> {
        let (id, offset) = self.resolve(address, input.len(), true)?;
        let backing = self
            .state
            .backings
            .get_mut(&id)
            .ok_or(Error::UnknownBacking)?;
        let next = backing
            .content_generation
            .checked_add(1)
            .ok_or(Error::Overflow)?;
        backing.bytes[offset..offset + input.len()].copy_from_slice(input);
        backing.content_generation = next;
        Ok(())
    }

    pub fn backing_version(&self) -> Result<(BackingId, u64), Error> {
        let id = Memory::view(&self.state, self.mapping)?.backing;
        Ok((
            id,
            self.state
                .backings
                .get(&id)
                .ok_or(Error::UnknownBacking)?
                .content_generation,
        ))
    }
}
