//! Canonical guest memory. Metadata locks never cover bulk copies or host mapping.
#![forbid(unsafe_code)]
mod epoch;
mod finalize;
pub use epoch::{CpuEpoch, CpuSeal, MAX_CPU_EPOCH_MAPPINGS, NativeMappings};
pub mod native_plan;
pub use nw_host::native::Counts as NativeCounts;
mod snapshot;
mod storage;
pub use finalize::{CleanupFailure, initial_storage_cost, mapped_storage_cost};
pub use snapshot::{MappingInfo, MappingSnapshot};
#[cfg(test)]
mod tests;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Condvar, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
};
use storage::{Storage, View};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
fn fresh() -> Result<u64, Error> {
    #[cfg(test)]
    if storage::FAIL.with(|f| f.get() == "identity") {
        return Err(Error::Overflow);
    }
    NEXT_ID
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .map_err(|_| Error::Overflow)
}
fn host(e: std::io::Error) -> Error {
    match e.raw_os_error() {
        Some(code) => Error::Host(code),
        // nw-host's own protection check, not an OS failure.
        None if e.kind() == std::io::ErrorKind::PermissionDenied => Error::Permission,
        None => Error::Host(-1),
    }
}
fn lock<T>(m: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>, Error> {
    m.lock().map_err(|_| Error::Poisoned)
}
fn shared<T>(l: &RwLock<T>) -> Result<RwLockReadGuard<'_, T>, Error> {
    l.read().map_err(|_| Error::Poisoned)
}
fn exclusive<T>(l: &RwLock<T>) -> Result<RwLockWriteGuard<'_, T>, Error> {
    l.write().map_err(|_| Error::Poisoned)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GuestVa(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BackingId(u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappingGeneration(u64);
impl MappingGeneration {
    pub fn diagnostic_value(self) -> u64 {
        self.0
    }
}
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
        Ok(Self {
            start,
            end: GuestVa(start.0.checked_add(size).ok_or(Error::Overflow)?),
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
    fn contains(self, r: Self) -> bool {
        self.start <= r.start && r.end <= self.end
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Protection {
    None,
    Read,
    ReadWrite,
}
impl Protection {
    fn host(self) -> nw_host::Protection {
        match self {
            Self::None => nw_host::Protection::None,
            Self::Read => nw_host::Protection::Read,
            Self::ReadWrite => nw_host::Protection::ReadWrite,
        }
    }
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
    Busy,
    Shutdown,
    Conflict,
    InvalidOperation,
    Host(i32),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Model,
    Host,
}

#[derive(Default)]
struct Access {
    /// Threads waiting for a lease. One that was already woken still counts
    /// until it locks this again.
    waiting_readers: usize,
    waiting_writers: usize,
    /// Single wake-ups sent.
    #[cfg(test)]
    notified: usize,
    readers: usize,
    writer: bool,
    external: Option<u64>,
    editing: bool,
    version: u64,
    mappings: usize,
}
impl Access {
    /// Reads can share the backing with other reads, but nothing else.
    fn blocks_reads(&self) -> bool {
        self.writer || self.external.is_some() || self.editing
    }
    fn busy(&self) -> bool {
        self.readers != 0 || self.blocks_reads()
    }
}
struct Backing {
    id: BackingId,
    size: usize,
    storage: Storage,
    access: Mutex<Access>,
    readable: Condvar,
    writable: Condvar,
    #[cfg(test)]
    registered: Condvar,
    /// Times every waiting thread was woken.
    #[cfg(test)]
    broadcasts: AtomicU64,
}
impl Backing {
    /// Wakes at most one thread that could take a lease now. Waking them all
    /// takes quadratic time when they queue up, so a wake-up is passed on:
    ///
    /// - Each release wakes the next thread.
    /// - A reader that gets its lease wakes another reader.
    /// - A woken thread that gives up wakes the next one.
    ///
    /// Anything else that can end a wait wakes every thread.
    /// After a write, readers can only be waiting for that writer. After a
    /// read, only writers can be waiting for this backing, apart from readers
    /// that were already woken and haven't run yet.
    fn wake_next(&self, a: &mut Access) {
        // Whoever holds the backing wakes the next thread when it's released.
        let reader = a.waiting_readers != 0 && !a.writer;
        let writer = a.waiting_writers != 0 && !a.writer && a.readers == 0;
        let next = if reader {
            &self.readable
        } else if writer {
            &self.writable
        } else {
            return;
        };
        #[cfg(test)]
        {
            a.notified += 1;
        }
        next.notify_one();
    }
    fn wake_all(&self) {
        #[cfg(test)]
        self.broadcasts.fetch_add(1, Ordering::Relaxed);
        self.readable.notify_all();
        self.writable.notify_all();
    }
    /// Ends a reservation. `written` also advances the content version under
    /// the same lock. Its overflow was checked when the writer was reserved, and
    /// the reservation excludes every other version change.
    fn release(&self, read: bool, written: bool) -> Result<(), Error> {
        let Ok(mut a) = self.access.lock() else {
            self.wake_all();
            return Err(Error::Poisoned);
        };
        if written {
            a.version += 1;
        }
        if read {
            a.readers -= 1;
        } else {
            a.writer = false;
        }
        self.wake_next(&mut a);
        Ok(())
    }
    /// Checks, without waiting, that an exact copy can reserve this backing.
    fn check_copy(a: &Access, write: bool) -> Result<(), Error> {
        if a.blocks_reads() || (write && a.readers != 0) {
            return Err(Error::Busy);
        }
        if write {
            a.version.checked_add(1).ok_or(Error::Overflow)?;
        }
        Ok(())
    }
    /// Takes a reservation that `check_copy` allowed.
    fn reserve_copy(&self, a: &mut Access, write: bool) {
        if write {
            a.writer = true;
        } else {
            a.readers += 1;
            self.wake_next(a);
        }
    }
}
struct Entry {
    mapping: Mapping,
    backing: Arc<Backing>,
    offset: usize,
    // Copied from the view, so that `stats` never waits for a bulk copy.
    mapped_bytes: usize,
    /// Copies only need shared access. The backing's reservations exclude
    /// conflicting ones.
    view: RwLock<View>,
    protection: AtomicU8,
    active: AtomicBool,
}
impl Entry {
    /// Rejects an exact copy that this mapping's protection doesn't allow.
    fn permits_copy(&self, write: bool) -> Result<(), Error> {
        let protection = self.protection.load(Ordering::Acquire);
        if protection == 0 || (write && protection != Protection::ReadWrite as u8) {
            return Err(Error::Permission);
        }
        Ok(())
    }
}
enum Slot {
    Pending(Mapping),
    Ready(Arc<Entry>),
}
impl Slot {
    fn mapping(&self) -> Mapping {
        match self {
            Self::Pending(m) => *m,
            Self::Ready(e) => e.mapping,
        }
    }
}
struct Pending {
    parts: Vec<(Arc<Entry>, ByteRange)>,
    version: u64,
    submitted: bool,
}
struct Space {
    table_pins: usize,
    backings: BTreeMap<BackingId, Arc<Backing>>,
    views: BTreeMap<GuestVa, Slot>,
    operations: BTreeMap<u64, Pending>,
    allocated: usize,
    allocating: usize,
    closing: bool,
}
struct Inner {
    space: Mutex<Space>,
    limit: usize,
    backend: Backend,
    closing: AtomicBool,
    native_failure: Mutex<Option<nw_host::native::Failure>>,
}
#[derive(Clone)]
pub struct Memory(Arc<Inner>);

/// Accounting excludes OS residency/overcommit estimates, which are not portable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryStats {
    pub logical_bytes: usize,
    pub rounded_backing_bytes: usize,
    pub mapped_view_bytes: usize,
    pub backings: usize,
    pub mappings: usize,
    pub pending_allocations: usize,
    pub pending_mappings: usize,
    pub pending_publications: usize,
}

/// Reserves every backing in an exact copy until it is finished or dropped.
struct CopyPins<'a> {
    backings: &'a [Arc<Backing>],
    read: bool,
}
impl CopyPins<'_> {
    /// Releases every reservation, one lock per backing. A successful write
    /// advances each version under that lock. Returns `result`, or Poisoned if
    /// a written backing's version could not be advanced.
    fn finish(mut self, result: Result<(), Error>) -> Result<(), Error> {
        let written = !self.read && result.is_ok();
        let mut poisoned = false;
        for b in std::mem::take(&mut self.backings) {
            poisoned |= b.release(self.read, written).is_err();
        }
        if written && poisoned {
            return Err(Error::Poisoned);
        }
        result
    }
}
impl Drop for CopyPins<'_> {
    fn drop(&mut self) {
        for b in self.backings {
            let _ = b.release(self.read, false);
        }
    }
}

impl Memory {
    /// Whether both handles own the same address space. Clones compare equal;
    /// independently created memories do not, even with identical guest VAs.
    /// O(1), without taking the address-space lock.
    pub fn same_address_space(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub fn new(limit: usize) -> Self {
        Self::with_backend(limit, Backend::Host)
    }
    pub fn with_backend(limit: usize, backend: Backend) -> Self {
        Self(Arc::new(Inner {
            space: Mutex::new(Space {
                table_pins: 0,
                backings: BTreeMap::new(),
                views: BTreeMap::new(),
                operations: BTreeMap::new(),
                allocated: 0,
                allocating: 0,
                closing: false,
            }),
            limit,
            backend,
            closing: AtomicBool::new(false),
            native_failure: Mutex::new(None),
        }))
    }
    /// Retained primary and cleanup diagnostics of the first native placement or
    /// retirement failure. Taking diagnostics does not reopen a closed session.
    pub fn take_native_failure(&self) -> Option<nw_host::native::Failure> {
        self.0
            .native_failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }
    fn record_native_failure(&self, failure: nw_host::native::Failure) -> Error {
        let error = failure
            .primary
            .raw_os_error()
            .map(Error::Host)
            .unwrap_or(Error::Host(-1));
        let mut slot = self
            .0
            .native_failure
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(failure);
        }
        error
    }
    pub fn allocate(&self, size: usize) -> Result<BackingId, Error> {
        if size == 0 {
            return Err(Error::EmptyRange);
        }
        {
            let mut s = lock(&self.0.space)?;
            if s.closing {
                return Err(Error::Shutdown);
            }
            let total = s.allocated.checked_add(size).ok_or(Error::Overflow)?;
            if total > self.0.limit {
                return Err(Error::Capacity);
            }
            s.allocated = total;
            s.allocating += 1;
        }
        // Claim the fallible identity before creating an OS owner. In a private
        // space, identity exhaustion must not clean up through an unreported Drop.
        let created = fresh().and_then(|id| {
            let storage = Storage::new(size, self.0.backend)?;
            Ok(Arc::new(Backing {
                id: BackingId(id),
                size,
                storage,
                access: Mutex::new(Access::default()),
                readable: Condvar::new(),
                writable: Condvar::new(),
                #[cfg(test)]
                registered: Condvar::new(),
                #[cfg(test)]
                broadcasts: AtomicU64::new(0),
            }))
        });
        let mut s = lock(&self.0.space)?;
        s.allocating -= 1;
        match created {
            Ok(backing) if !s.closing => {
                let id = backing.id;
                s.backings.insert(id, backing);
                Ok(id)
            }
            other => {
                s.allocated -= size;
                drop(s);
                match other {
                    Err(e) => Err(e),
                    Ok(_) => Err(Error::Shutdown),
                }
            }
        }
    }
    /// The size of a live backing: `UnknownBacking` once it was freed, so an
    /// owner can check a backing it records before mapping it. Grants no
    /// byte access. O(log B) for B backings.
    pub fn backing_size(&self, id: BackingId) -> Result<usize, Error> {
        let s = lock(&self.0.space)?;
        if s.closing {
            return Err(Error::Shutdown);
        }
        s.backings
            .get(&id)
            .map(|b| b.size)
            .ok_or(Error::UnknownBacking)
    }
    pub fn free(&self, id: BackingId) -> Result<(), Error> {
        let mut s = lock(&self.0.space)?;
        let b = s.backings.get(&id).ok_or(Error::UnknownBacking)?;
        {
            let a = lock(&b.access)?;
            if a.mappings != 0 {
                return Err(Error::BackingInUse);
            }
            if a.busy() {
                return Err(Error::Busy);
            }
        }
        let b = s.backings.remove(&id).ok_or(Error::UnknownBacking)?;
        s.allocated -= b.size;
        drop(s);
        drop(b);
        Ok(())
    }
    pub fn map(
        &self,
        range: ByteRange,
        id: BackingId,
        offset: u64,
        protection: Protection,
    ) -> Result<Mapping, Error> {
        let (b, mapping) = {
            let mut s = lock(&self.0.space)?;
            if s.closing {
                return Err(Error::Shutdown);
            }
            if s.table_pins != 0 {
                return Err(Error::Busy);
            }
            let b = s.backings.get(&id).ok_or(Error::UnknownBacking)?.clone();
            if offset.checked_add(range.len()).ok_or(Error::Overflow)? > b.size as u64 {
                return Err(Error::OutOfBounds);
            }
            if s.views
                .range(..range.end)
                .next_back()
                .is_some_and(|(_, v)| v.mapping().range.end > range.start)
            {
                return Err(Error::Overlap);
            }
            let mut a = lock(&b.access)?;
            if a.busy() {
                return Err(Error::Busy);
            }
            let mapping = Mapping {
                range,
                generation: MappingGeneration(fresh()?),
            };
            a.mappings += 1;
            s.views.insert(range.start, Slot::Pending(mapping));
            drop(a);
            (b, mapping)
        };
        // Both fit in usize: their sum was checked against the backing size.
        let created = b
            .storage
            .view(offset as usize, range.len() as usize, protection);
        let mut s = lock(&self.0.space)?;
        match created {
            Ok(view) if !s.closing => {
                s.views.insert(
                    range.start,
                    Slot::Ready(Arc::new(Entry {
                        mapping,
                        backing: b,
                        offset: offset as usize,
                        mapped_bytes: view.mapped_bytes(),
                        view: RwLock::new(view),
                        protection: AtomicU8::new(protection as u8),
                        active: AtomicBool::new(true),
                    })),
                );
                Ok(mapping)
            }
            other => {
                s.views.remove(&range.start);
                lock(&b.access)?.mappings -= 1;
                drop(s);
                match other {
                    Err(e) => Err(e),
                    Ok(_) => Err(Error::Shutdown),
                }
            }
        }
    }
    fn entry(s: &Space, m: Mapping) -> Result<Arc<Entry>, Error> {
        match s.views.get(&m.range.start) {
            Some(Slot::Ready(e)) if e.mapping == m => Ok(e.clone()),
            Some(Slot::Pending(p)) if *p == m => Err(Error::Busy),
            _ => Err(Error::StaleMapping),
        }
    }
    /// The mapping's current protection, as copies check it. A read of the live
    /// table, not a retained declaration: a later `protect` changes the answer.
    /// O(log n). A stale or pending mapping is refused like other lookups.
    pub fn protection(&self, mapping: Mapping) -> Result<Protection, Error> {
        let s = lock(&self.0.space)?;
        if s.closing {
            return Err(Error::Shutdown);
        }
        Ok(
            match Self::entry(&s, mapping)?.protection.load(Ordering::Acquire) {
                0 => Protection::None,
                1 => Protection::Read,
                _ => Protection::ReadWrite,
            },
        )
    }
    /// O(log n) lookup. Cross-mapping copies use read_exact/write_exact.
    pub fn resolve(&self, range: ByteRange) -> Result<Mapping, Error> {
        let s = lock(&self.0.space)?;
        if s.closing {
            return Err(Error::Shutdown);
        }
        let (_, v) = s
            .views
            .range(..=range.start)
            .next_back()
            .ok_or(Error::OutOfBounds)?;
        if !v.mapping().range.contains(range) {
            return Err(Error::OutOfBounds);
        }
        match v {
            Slot::Ready(e) => Ok(e.mapping),
            Slot::Pending(_) => Err(Error::Busy),
        }
    }
    /// Validates a fault on the ordinary runtime thread, never inside a handler.
    pub fn validate_fault(&self, address: GuestVa, generation: u64) -> Result<Mapping, Error> {
        let mapping = self.resolve(ByteRange::new(address, 1)?)?;
        if mapping.generation.0 != generation {
            return Err(Error::StaleMapping);
        }
        Ok(mapping)
    }
    /// Exact copies reject holes, permissions and contention before touching bytes.
    /// They do not wait while retaining another backing, avoiding lock-order cycles.
    pub fn read_exact(&self, address: GuestVa, out: &mut [u8]) -> Result<(), Error> {
        self.copy_exact(address, out, None)
    }
    pub fn write_exact(&self, address: GuestVa, bytes: &[u8]) -> Result<(), Error> {
        self.copy_exact(address, &mut [], Some(bytes))
    }
    fn copy_exact(
        &self,
        address: GuestVa,
        out: &mut [u8],
        input: Option<&[u8]>,
    ) -> Result<(), Error> {
        let len = input.map_or(out.len(), <[u8]>::len);
        let range = ByteRange::new(address, len as u64)?;
        let write = input.is_some();
        let s = lock(&self.0.space)?;
        if s.closing {
            return Err(Error::Shutdown);
        }
        // Search once, for the last mapping that starts at or before the range.
        let (&first, slot) = s
            .views
            .range(..=range.start)
            .next_back()
            .ok_or(Error::OutOfBounds)?;
        let e = match slot {
            Slot::Ready(e) if e.mapping.range.contains(range) => e,
            // Anything else, including every error, takes the general path.
            _ => return Self::copy_segments(s, first, range, out, input),
        };
        // The range lies in one mapping: the general path's checks and
        // reservation for one segment, in the same lock order, with no allocation.
        e.permits_copy(write)?;
        {
            let mut a = lock(&e.backing.access)?;
            Backing::check_copy(&a, write)?;
            e.backing.reserve_copy(&mut a, write);
        }
        let e = e.clone();
        drop(s);
        let pins = CopyPins {
            backings: std::slice::from_ref(&e.backing),
            read: !write,
        };
        let offset = (range.start.0 - e.mapping.range.start.0) as usize;
        // One copy fails before it changes any byte, so it needs no preflight.
        let result = shared(&e.view).and_then(|v| match input {
            Some(data) => v.write(offset, data),
            None => v.read(offset, out),
        });
        pins.finish(result)
    }
    /// The general path of `copy_exact`, for ranges that may span mappings.
    /// `first` is the last mapping that starts at or before the range.
    fn copy_segments(
        s: std::sync::MutexGuard<'_, Space>,
        first: GuestVa,
        range: ByteRange,
        out: &mut [u8],
        input: Option<&[u8]>,
    ) -> Result<(), Error> {
        let write = input.is_some();
        let mut cursor = range.start;
        let mut segments = Vec::new();
        let mut backings = Vec::new();
        // The others follow the first mapping in order.
        for (&start, slot) in s.views.range(first..range.end) {
            if start > cursor {
                break; // A gap.
            }
            let e = match slot {
                Slot::Ready(e) => e,
                Slot::Pending(_) => return Err(Error::Busy),
            };
            if cursor >= e.mapping.range.end {
                break; // This can only be the first one.
            }
            let end = range.end.min(e.mapping.range.end);
            e.permits_copy(write)?;
            backings.push(e.backing.clone());
            segments.push((
                e.clone(),
                (cursor.0 - e.mapping.range.start.0) as usize,
                (end.0 - cursor.0) as usize,
            ));
            cursor = end;
        }
        if cursor < range.end {
            return Err(Error::OutOfBounds);
        }
        // Stable identity order, with address-space lock still pinning every entry.
        // Aliases of one backing reserve it once.
        backings.sort_unstable_by_key(|b| b.id);
        backings.dedup_by_key(|b| b.id);
        let mut access = Vec::with_capacity(backings.len());
        for b in &backings {
            let a = lock(&b.access)?;
            Backing::check_copy(&a, write)?;
            access.push(a);
        }
        for (a, b) in access.iter_mut().zip(&backings) {
            b.reserve_copy(a, write);
        }
        drop(access);
        drop(s);
        let pins = CopyPins {
            backings: &backings,
            read: !write,
        };
        // Reservations exclude mutations without holding metadata locks over copies.
        // Preflight every view, including its storage lock, before the first copy.
        // Concurrent readers lock views in address order, so they can't deadlock.
        let copied = (|| -> Result<(), Error> {
            let mut views = Vec::with_capacity(segments.len());
            for (e, offset, _) in &segments {
                let v = shared(&e.view)?;
                if write {
                    v.write(*offset, &[])?;
                } else {
                    v.read(*offset, &mut [])?;
                }
                views.push(v);
            }
            let mut consumed = 0;
            for ((_, offset, count), view) in segments.iter().zip(&views) {
                let end = consumed + count;
                if let Some(data) = input {
                    view.write(*offset, &data[consumed..end])?;
                } else {
                    view.read(*offset, &mut out[consumed..end])?;
                }
                consumed = end;
            }
            Ok(())
        })();
        pins.finish(copied)
    }
    pub fn unmap(&self, mapping: Mapping) -> Result<(), Error> {
        let mut s = lock(&self.0.space)?;
        if s.table_pins != 0 {
            return Err(Error::Busy);
        }
        let e = Self::entry(&s, mapping)?;
        let mut a = lock(&e.backing.access)?;
        if a.busy() {
            return Err(Error::Busy);
        }
        e.active.store(false, Ordering::Release);
        a.mappings -= 1;
        s.views.remove(&mapping.range.start);
        drop(a);
        drop(s);
        e.backing.wake_all();
        Ok(())
    }
    pub fn protect(&self, mapping: Mapping, protection: Protection) -> Result<(), Error> {
        let e = {
            let s = lock(&self.0.space)?;
            if s.closing {
                return Err(Error::Shutdown);
            }
            if s.table_pins != 0 {
                return Err(Error::Busy);
            }
            let e = Self::entry(&s, mapping)?;
            {
                let mut a = lock(&e.backing.access)?;
                if a.busy() {
                    return Err(Error::Busy);
                }
                a.editing = true;
            }
            e
        };
        let result = exclusive(&e.view).and_then(|mut v| {
            let result = v.protect(protection);
            // A failed change can still remove access, so use what's left.
            e.protection.store(v.protection() as u8, Ordering::Release);
            result
        });
        lock(&e.backing.access)?.editing = false;
        e.backing.wake_all();
        result
    }
    pub fn lease(&self, mapping: Mapping) -> Result<CpuLease, Error> {
        self.acquire(mapping, false, true)
    }
    pub fn lease_read(&self, mapping: Mapping) -> Result<CpuLease, Error> {
        self.acquire(mapping, true, true)
    }
    pub fn try_lease(&self, mapping: Mapping) -> Result<CpuLease, Error> {
        self.acquire(mapping, false, false)
    }
    /// Pin immutable source bytes without waiting for a competing CPU writer.
    pub fn try_lease_read(&self, mapping: Mapping) -> Result<CpuLease, Error> {
        self.acquire(mapping, true, false)
    }
    fn acquire(&self, mapping: Mapping, read: bool, wait: bool) -> Result<CpuLease, Error> {
        let s = lock(&self.0.space)?;
        if s.closing {
            return Err(Error::Shutdown);
        }
        let e = Self::entry(&s, mapping)?;
        let mut a = lock(&e.backing.access)?;
        drop(s);
        let mut waited = false;
        let result = loop {
            if self.0.closing.load(Ordering::Acquire) {
                break Err(Error::Shutdown);
            }
            if !e.active.load(Ordering::Acquire) {
                break Err(Error::StaleMapping);
            }
            // External work is never implicitly waited on; its owner must retire it.
            if a.external.is_some() || a.editing {
                break Err(Error::Busy);
            }
            if !a.writer && (read || a.readers == 0) {
                break Ok(());
            }
            if !wait {
                break Err(Error::Busy);
            }
            waited = true;
            if read {
                a.waiting_readers += 1;
            } else {
                a.waiting_writers += 1;
            }
            #[cfg(test)]
            e.backing.registered.notify_all();
            let next = if read {
                &e.backing.readable
            } else {
                &e.backing.writable
            };
            a = next.wait(a).map_err(|_| Error::Poisoned)?;
            if read {
                a.waiting_readers -= 1;
            } else {
                a.waiting_writers -= 1;
            }
        };
        if let Err(error) = result {
            if waited {
                e.backing.wake_next(&mut a);
            }
            return Err(error);
        }
        if read {
            a.readers += 1;
            e.backing.wake_next(&mut a);
        } else {
            a.writer = true;
        }
        drop(a);
        Ok(CpuLease {
            entry: e,
            read_only: read,
        })
    }
    pub fn begin_publication(
        &self,
        mapping: Mapping,
        range: ByteRange,
        expected_version: u64,
    ) -> Result<Publication, Error> {
        self.begin_publication_ranges(&[(mapping, range)], expected_version)
    }
    /// Reserve up to 64 disjoint ranges of one backing, through any of its aliases.
    /// Ranges must be sorted by backing offset. Validation precedes ownership;
    /// all parts remain excluded until one versioned publication finishes.
    pub fn begin_publication_ranges(
        &self,
        ranges: &[(Mapping, ByteRange)],
        expected_version: u64,
    ) -> Result<Publication, Error> {
        self.begin_publication_ranges_checked(ranges, expected_version, &[])
    }
    /// Reserve disjoint output ranges while atomically validating all original
    /// mapping intents, including views removed from an overlapping write union.
    /// Both slices are limited to 64; required mappings must alias the output
    /// backing and require Read or ReadWrite. Generation and permissions are
    /// checked under the space and backing locks before ownership is acquired.
    pub fn begin_publication_ranges_checked(
        &self,
        ranges: &[(Mapping, ByteRange)],
        expected_version: u64,
        required_mappings: &[(Mapping, Protection)],
    ) -> Result<Publication, Error> {
        if ranges.is_empty() || ranges.len() > 64 || required_mappings.len() > 64 {
            return Err(Error::Capacity);
        }
        let mut s = lock(&self.0.space)?;
        if s.closing {
            return Err(Error::Shutdown);
        }
        if s.operations.len() >= 1024 {
            return Err(Error::Capacity);
        }
        let mut parts = Vec::with_capacity(ranges.len());
        let mut previous_end = 0;
        let mut backing = None;
        for &(mapping, range) in ranges {
            let e = Self::entry(&s, mapping)?;
            if !mapping.range.contains(range) {
                return Err(Error::OutOfBounds);
            }
            if e.protection.load(Ordering::Acquire) != Protection::ReadWrite as u8 {
                return Err(Error::Permission);
            }
            let start = e.offset as u64 + (range.start.0 - mapping.range.start.0);
            if let Some(id) = backing
                && (id != e.backing.id || start < previous_end)
            {
                return Err(Error::Overlap);
            }
            backing = Some(e.backing.id);
            previous_end = start + range.len();
            parts.push((e, range));
        }
        let mut required = Vec::with_capacity(required_mappings.len());
        for &(mapping, protection) in required_mappings {
            let entry = Self::entry(&s, mapping)?;
            if Some(entry.backing.id) != backing {
                return Err(Error::Overlap);
            }
            if protection == Protection::None {
                return Err(Error::Permission);
            }
            required.push((entry, protection));
        }
        let e = &parts[0].0;
        let mut a = lock(&e.backing.access)?;
        if a.busy() {
            return Err(Error::Busy);
        }
        // A protection change can't be in progress here, as it makes the backing
        // busy, and none can start while this lock is held.
        for (entry, _) in &parts {
            if entry.protection.load(Ordering::Acquire) != Protection::ReadWrite as u8 {
                return Err(Error::Permission);
            }
        }
        for (entry, protection) in &required {
            let current = entry.protection.load(Ordering::Acquire);
            if current == Protection::None as u8
                || (*protection == Protection::ReadWrite && current != Protection::ReadWrite as u8)
            {
                return Err(Error::Permission);
            }
        }
        if a.version != expected_version {
            return Err(Error::Conflict);
        }
        a.version.checked_add(1).ok_or(Error::Overflow)?;
        let id = fresh()?;
        a.external = Some(id);
        drop(a);
        s.operations.insert(
            id,
            Pending {
                parts,
                version: expected_version,
                submitted: false,
            },
        );
        Ok(Publication {
            memory: self.clone(),
            id,
        })
    }
    fn finish(
        &self,
        id: u64,
        bytes: Option<&[&[u8]]>,
        require_submitted: bool,
    ) -> Result<(), Error> {
        let mut s = lock(&self.0.space)?;
        let p = s.operations.get(&id).ok_or(Error::InvalidOperation)?;
        if p.submitted != require_submitted {
            return Err(Error::InvalidOperation);
        }
        let owner = p.parts[0].0.clone();
        let mut a = lock(&owner.backing.access)?;
        if a.external != Some(id) || a.version != p.version {
            return Err(Error::Conflict);
        }
        if let Some(data) = bytes {
            if data.len() != p.parts.len()
                || data
                    .iter()
                    .zip(&p.parts)
                    .any(|(b, (_, r))| b.len() as u64 != r.len())
            {
                return Err(Error::OutOfBounds);
            }
            // No other access to this backing can occur until publication completes.
            // Release the global lock for the copy using a cloned operation entry.
            let parts = p.parts.clone();
            drop(a);
            drop(s);
            for ((e, range), bytes) in parts.iter().zip(data) {
                let offset = (range.start.0 - e.mapping.range.start.0) as usize;
                shared(&e.view)?.write(offset, bytes)?;
            }
            s = lock(&self.0.space)?;
            s.operations.get(&id).ok_or(Error::InvalidOperation)?;
            a = lock(&owner.backing.access)?;
            a.version += 1;
        }
        a.external = None;
        drop(a);
        let p = s.operations.remove(&id).ok_or(Error::InvalidOperation)?;
        drop(s);
        p.parts[0].0.backing.wake_all();
        Ok(())
    }
    /// Prevent new operations. Returns Busy while retained operations/leases remain.
    /// Call again after producers have completed/cancelled; no implicit destruction.
    pub fn shutdown(&self) -> Result<(), Error> {
        self.close_admission();
        let mut s = lock(&self.0.space)?;
        if s.allocating != 0
            || s.table_pins != 0
            || !s.operations.is_empty()
            || s.views.values().any(|v| matches!(v, Slot::Pending(_)))
        {
            return Err(Error::Busy);
        }
        for b in s.backings.values() {
            if lock(&b.access)?.busy() {
                return Err(Error::Busy);
            }
        }
        for v in s.views.values() {
            if let Slot::Ready(e) = v {
                e.active.store(false, Ordering::Release);
                e.backing.wake_all();
            }
        }
        let views = std::mem::take(&mut s.views);
        let backings = std::mem::take(&mut s.backings);
        s.allocated = 0;
        drop(s);
        drop(views);
        drop(backings);
        Ok(())
    }

    // Close admission and wake every waiter even if an earlier mutex is
    // poisoned. Only closure flags/notifications are touched through poison;
    // no metadata invariant is repaired, and normal access still returns error.
    // Call without backing/view guards. O(all allocated backings).
    fn close_admission(&self) {
        let mut space = self.0.space.lock().unwrap_or_else(|e| e.into_inner());
        space.closing = true;
        self.0.closing.store(true, Ordering::Release);
        for backing in space.backings.values() {
            let _guard = backing.access.lock();
            backing.wake_all();
        }
    }
    pub fn allocated_bytes(&self) -> Result<usize, Error> {
        Ok(lock(&self.0.space)?.allocated)
    }
    pub fn stats(&self) -> Result<MemoryStats, Error> {
        let s = lock(&self.0.space)?;
        let mut stats = MemoryStats {
            logical_bytes: s.allocated,
            backings: s.backings.len(),
            mappings: s.views.len(),
            pending_allocations: s.allocating,
            pending_publications: s.operations.len(),
            ..MemoryStats::default()
        };
        for b in s.backings.values() {
            stats.rounded_backing_bytes = stats
                .rounded_backing_bytes
                .checked_add(b.storage.rounded_bytes(b.size))
                .ok_or(Error::Overflow)?;
        }
        for slot in s.views.values() {
            match slot {
                Slot::Pending(_) => stats.pending_mappings += 1,
                Slot::Ready(e) => {
                    stats.mapped_view_bytes = stats
                        .mapped_view_bytes
                        .checked_add(e.mapped_bytes)
                        .ok_or(Error::Overflow)?
                }
            }
        }
        Ok(stats)
    }
    pub fn pending_operations(&self) -> Result<usize, Error> {
        Ok(lock(&self.0.space)?.operations.len())
    }
}

pub struct CpuLease {
    entry: Arc<Entry>,
    read_only: bool,
}
impl CpuLease {
    /// Returns the offset within the mapping.
    fn resolve(&self, address: GuestVa, size: usize, write: bool) -> Result<usize, Error> {
        if !self
            .entry
            .mapping
            .range
            .contains(ByteRange::new(address, size as u64)?)
        {
            return Err(Error::OutOfBounds);
        }
        let protection = self.entry.protection.load(Ordering::Acquire);
        if protection == 0
            || (write && (self.read_only || protection != Protection::ReadWrite as u8))
        {
            return Err(Error::Permission);
        }
        Ok((address.0 - self.entry.mapping.range.start.0) as usize)
    }
    pub fn read(&self, address: GuestVa, out: &mut [u8]) -> Result<(), Error> {
        let offset = self.resolve(address, out.len(), false)?;
        shared(&self.entry.view)?.read(offset, out)
    }
    pub fn write(&mut self, address: GuestVa, input: &[u8]) -> Result<(), Error> {
        let offset = self.resolve(address, input.len(), true)?;
        let next = lock(&self.entry.backing.access)?
            .version
            .checked_add(1)
            .ok_or(Error::Overflow)?;
        shared(&self.entry.view)?.write(offset, input)?;
        let mut a = lock(&self.entry.backing.access)?;
        a.version = next;
        Ok(())
    }
    pub fn backing_version(&self) -> Result<(BackingId, u64), Error> {
        Ok((
            self.entry.backing.id,
            lock(&self.entry.backing.access)?.version,
        ))
    }
    /// Canonical offset of this mapping; ownership pins its mapping generation.
    pub fn backing_offset(&self) -> usize {
        self.entry.offset
    }
    /// Maps `range` of this read lease's mapping for a device to import by
    /// address. The window is `range` widened to multiples of `alignment` in
    /// the backing, and must lie inside this mapping's part of it, so a device
    /// is never given bytes outside the leased mapping.
    ///
    /// The import holds its own read reservation, so while it lives no CPU
    /// writer, publication, protection change, unmap or free can touch the
    /// backing, whatever happens to this lease. Drop it only after the device
    /// has finished every use of its address.
    ///
    /// # Errors
    ///
    /// - `InvalidOperation`: a write lease, an `alignment` that is not a power
    ///   of two, a Model backend (no OS storage), or an OS address that is not
    ///   a multiple of `alignment`.
    /// - `OutOfBounds`: `range` or its aligned window leaves this mapping.
    /// - `Permission`: the mapping allows no access.
    /// - `Conflict`: the backing's version is not `expected_version`.
    ///
    /// O(1) and no allocation, plus one OS mapping. Takes only this backing's
    /// access lock, never the address-space lock.
    pub fn host_import(
        &self,
        range: ByteRange,
        alignment: usize,
        expected_version: u64,
    ) -> Result<HostImport, Error> {
        if !self.read_only || !alignment.is_power_of_two() {
            return Err(Error::InvalidOperation);
        }
        let offset = self.resolve(range.start(), range.len() as usize, false)?;
        let mapping = self.entry.mapping.range;
        let start = self.entry.offset + offset;
        let end = start + range.len() as usize;
        let first = start & !(alignment - 1);
        let window_end = end
            .checked_next_multiple_of(alignment)
            .ok_or(Error::Overflow)?;
        if first < self.entry.offset || window_end > self.entry.offset + mapping.len() as usize {
            return Err(Error::OutOfBounds);
        }
        let pin = {
            let mut a = lock(&self.entry.backing.access)?;
            if a.version != expected_version {
                return Err(Error::Conflict);
            }
            // This lease's own reservation keeps writers, publications and
            // edits out, so another reader can always join.
            a.readers += 1;
            CpuLease {
                entry: self.entry.clone(),
                read_only: true,
            }
        };
        let window = self
            .entry
            .backing
            .storage
            .host_window(first, window_end - first)?;
        if !window.address().as_ptr().addr().is_multiple_of(alignment) {
            return Err(Error::InvalidOperation);
        }
        Ok(HostImport {
            window,
            offset: start - first,
            version: expected_version,
            _pin: pin,
        })
    }
}

/// An OS window of a canonical backing for a device to import by address,
/// from [`CpuLease::host_import`]. Safe code can't write through it. Fields
/// drop in order: the window is unmapped before its read reservation ends.
pub struct HostImport {
    window: nw_host::HostWindow,
    offset: usize,
    version: u64,
    _pin: CpuLease,
}
impl HostImport {
    /// The window's first byte, a multiple of the requested alignment. Valid
    /// for reads of [`Self::len`] bytes, unchanging, while `self` lives. This
    /// crate never dereferences it.
    pub fn address(&self) -> std::ptr::NonNull<u8> {
        self.window.address()
    }
    /// Window bytes, a multiple of the requested alignment.
    pub fn len(&self) -> usize {
        self.window.len()
    }
    /// Never true: windows are not empty.
    pub fn is_empty(&self) -> bool {
        false
    }
    /// Where the imported range starts in the window.
    pub fn offset(&self) -> usize {
        self.offset
    }
    /// The backing's content version, fixed while this lives.
    pub fn version(&self) -> u64 {
        self.version
    }
}
impl Drop for CpuLease {
    fn drop(&mut self) {
        let _ = self.entry.backing.release(self.read_only, false);
    }
}

#[must_use = "unsubmitted publication cancels when dropped"]
pub struct Publication {
    memory: Memory,
    id: u64,
}
impl Publication {
    pub fn submit(self) -> Result<Completion, Error> {
        let mut s = lock(&self.memory.0.space)?;
        if s.closing {
            return Err(Error::Shutdown);
        }
        s.operations
            .get_mut(&self.id)
            .ok_or(Error::InvalidOperation)?
            .submitted = true;
        Ok(Completion {
            memory: self.memory.clone(),
            id: self.id,
        })
    }
}
impl Drop for Publication {
    fn drop(&mut self) {
        let _ = self.memory.finish(self.id, None, false);
    }
}

/// Single-owner completion authority for a staged producer. No device pointer is
/// exposed. Dropping this token leaves the operation pending, observable at shutdown.
#[must_use = "submitted operation must publish or confirm cancellation"]
pub struct Completion {
    memory: Memory,
    id: u64,
}
impl Completion {
    pub fn publish(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.publish_ranges(&[bytes])
    }
    /// Publish all reserved ranges in reservation order. Length checks happen
    /// before any copy; holes remain untouched and the version advances once.
    pub fn publish_ranges(&mut self, bytes: &[&[u8]]) -> Result<(), Error> {
        self.memory.finish(self.id, Some(bytes), true)
    }
    pub fn confirm_cancelled(&mut self) -> Result<(), Error> {
        self.memory.finish(self.id, None, true)
    }
}
