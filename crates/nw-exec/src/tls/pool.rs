//! Bounded pool of per-thread TLS blocks and guest stacks on `nw-memory`.
//!
//! Every slot is mapped when the pool is created, before an address-space freeze
//! (design G7). Starting a thread rewrites its whole block, then publishes it.
//! The thread pointer is a guest address; no host FS/GS register is involved.

use nw_loader::container::sparse::LAYOUT_PAGE;
use nw_memory::{BackingId, ByteRange, Error as MemoryError, GuestVa, Mapping, Memory, Protection};

use super::{Error, StaticTlsPlan, TcbGuard, WORD, fresh, round_up};

/// Slot bound: one bit per slot in the busy mask, and the coordinator's
/// participant limit.
pub const MAX_THREAD_SLOTS: usize = 64;
pub const DEFAULT_STACK_BYTES: u64 = 1 << 20;
pub const MAX_STACK_BYTES: u64 = 16 << 20;
/// Bound on the mapping table read to check the guard gaps.
const MAX_TABLE: usize = 1 << 16;
/// Bytes of the per-thread errno word after the TLS block: a FreeBSD `int`
/// in an 8-byte aligned word (see [`ThreadBlock::errno`]).
pub const ERRNO_BYTES: u64 = WORD;

/// The offset of the errno word in a slot's block backing, and the backing's
/// page-rounded size: `[static TLS | TCB | DTV | padding | errno | page padding]`.
/// The owned mapping and start image cover whole guest pages for native aliases. O(1).
pub(crate) fn thread_bytes(plan: &StaticTlsPlan) -> Result<(u64, u64), Error> {
    let errno = round_up(plan.block_bytes(), WORD)?;
    Ok((
        errno,
        round_up(
            errno.checked_add(ERRNO_BYTES).ok_or(Error::Overflow)?,
            LAYOUT_PAGE,
        )?,
    ))
}

/// The fixture runtime's TLS windows (`runtime.rs`), up to the service token.
/// nw-memory has no reservation, so the pool refuses to share that range.
const FIXTURE_TLS: std::ops::Range<u64> = 0x6000_0000..crate::SERVICE.0;

/// The memory operations the pool performs. `Memory` is the only production
/// implementation; tests wrap it to fail any single step.
pub(super) trait Port {
    fn allocate(&self, size: usize) -> Result<BackingId, MemoryError>;
    fn map(&self, range: ByteRange, backing: BackingId) -> Result<Mapping, MemoryError>;
    fn write(&self, address: GuestVa, bytes: &[u8]) -> Result<(), MemoryError>;
    fn unmap(&self, mapping: Mapping) -> Result<(), MemoryError>;
    fn free(&self, backing: BackingId) -> Result<(), MemoryError>;
}
impl Port for Memory {
    fn allocate(&self, size: usize) -> Result<BackingId, MemoryError> {
        Memory::allocate(self, size)
    }
    fn map(&self, range: ByteRange, backing: BackingId) -> Result<Mapping, MemoryError> {
        Memory::map(self, range, backing, 0, Protection::ReadWrite)
    }
    fn write(&self, address: GuestVa, bytes: &[u8]) -> Result<(), MemoryError> {
        self.write_exact(address, bytes)
    }
    fn unmap(&self, mapping: Mapping) -> Result<(), MemoryError> {
        Memory::unmap(self, mapping)
    }
    fn free(&self, backing: BackingId) -> Result<(), MemoryError> {
        Memory::free(self, backing)
    }
}

/// Placement of the pool's guest window. Slot i occupies
/// `[base + i * stride, base + (i + 1) * stride)`, laid out as
/// `guard | stack | guard | TLS block`, so every stack has an unmapped gap on
/// both sides. Sizes are multiples of `LAYOUT_PAGE`; `base` is a multiple of
/// `max(LAYOUT_PAGE, plan alignment)`. The window must not overlap the fixture
/// runtime's TLS range `[0x6000_0000, SERVICE)` (rejected) or any other planned
/// placement (not checkable: there is no reservation). A concurrent mapping or
/// snapshot can make creation or its rollback Busy; retain [`PoolCreateError`]
/// and finish its cleanup before retrying at the same addresses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PoolConfig {
    pub base: GuestVa,
    pub slots: usize,
    pub stack_bytes: u64,
    pub guard_bytes: u64,
}

/// A pool's guest window and the bytes it allocates, before creating it.
/// `stack_bytes + tls_bytes` is exactly the logical backing the pool allocates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Footprint {
    /// `[base, base + slots * stride)`, guard gaps included.
    pub window: ByteRange,
    /// All slots' guest stacks.
    pub stack_bytes: u64,
    /// All slots' page-rounded TLS block backings (block, errno, padding).
    pub tls_bytes: u64,
}

struct Geometry {
    block_offset: u64,
    errno: u64,
    backing: u64,
    stride: u64,
    end: u64,
}

/// The same validation and layout as [`ThreadPool::new`], without allocating.
/// O(1). Refuses an invalid `config` with [`Error::Config`].
pub fn footprint(plan: &StaticTlsPlan, config: PoolConfig) -> Result<Footprint, Error> {
    let g = geometry(plan, config)?;
    let slots = config.slots as u64;
    Ok(Footprint {
        window: ByteRange::new(config.base, g.end - config.base.0)?,
        // Bounded by MAX_THREAD_SLOTS and MAX_STACK_BYTES, and by the stride.
        stack_bytes: slots * config.stack_bytes,
        tls_bytes: slots * g.backing,
    })
}

fn geometry(plan: &StaticTlsPlan, config: PoolConfig) -> Result<Geometry, Error> {
    let unit = LAYOUT_PAGE.max(plan.alignment());
    if config.slots == 0
        || config.slots > MAX_THREAD_SLOTS
        || config.stack_bytes == 0
        || config.stack_bytes > MAX_STACK_BYTES
        || !config.stack_bytes.is_multiple_of(LAYOUT_PAGE)
        || config.guard_bytes == 0
        || config.guard_bytes > MAX_STACK_BYTES
        || !config.guard_bytes.is_multiple_of(LAYOUT_PAGE)
        || !config.base.0.is_multiple_of(unit)
    {
        return Err(Error::Config);
    }
    // Bounded by the caps above and in the plan.
    let block_offset = round_up(2 * config.guard_bytes + config.stack_bytes, unit)?;
    let (errno, backing) = thread_bytes(plan)?;
    let stride = round_up(block_offset + backing, unit)?;
    let end = (config.slots as u64)
        .checked_mul(stride)
        .and_then(|size| config.base.0.checked_add(size))
        .ok_or(Error::Overflow)?;
    if config.base.0 < FIXTURE_TLS.end && FIXTURE_TLS.start < end {
        return Err(Error::Config);
    }
    Ok(Geometry {
        block_offset,
        errno,
        backing,
        stride,
        end,
    })
}

/// One owned backing and, once mapped, its mapping.
struct Region {
    backing: BackingId,
    mapping: Option<Mapping>,
}
fn release(port: &impl Port, region: &mut Region) -> Result<(), MemoryError> {
    if let Some(mapping) = region.mapping {
        port.unmap(mapping)?;
        region.mapping = None;
    }
    port.free(region.backing)
}

/// Keeps every resource whose release failed, including an unmapped backing
/// whose free failed. Successful releases are never attempted again.
fn release_regions(port: &impl Port, regions: &mut Vec<Region>) -> Result<(), MemoryError> {
    let mut first = None;
    regions.retain_mut(|region| match release(port, region) {
        Ok(()) => false,
        Err(error) => {
            first.get_or_insert(error);
            true
        }
    });
    first.map_or(Ok(()), Err)
}

struct Cleanup {
    memory: Memory,
    regions: Vec<Region>,
}

/// Failed pool construction, with ownership of any incomplete rollback.
/// Keep this value and call [`Self::retry_cleanup`] after a blocking mapping
/// snapshot or lease ends. Dropping it attempts cleanup once; if still blocked,
/// the remaining resources stay in `Memory` until shutdown. Dropping an error
/// therefore does not prove rollback completed.
#[must_use = "retain and retry incomplete pool cleanup before reusing its address range"]
pub struct PoolCreateError {
    error: Error,
    cleanup: Option<Cleanup>,
}

impl PoolCreateError {
    /// The original failure, including the first rollback failure if present.
    pub fn error(&self) -> Error {
        self.error
    }
    /// Number of owned backing/mapping records still awaiting cleanup (<=128).
    pub fn pending_regions(&self) -> usize {
        self.cleanup
            .as_ref()
            .map_or(0, |cleanup| cleanup.regions.len())
    }
    /// Retry remaining releases without waiting. O(T) metadata traversal and
    /// at most 2T unmap/free calls for T retained regions: tree operations add
    /// O(T(log M + log B)) for M mappings/B backings, plus host release costs.
    /// Success means all construction resources were released. Failure keeps
    /// the unfinished records for another attempt.
    pub fn retry_cleanup(&mut self) -> Result<(), Error> {
        let Some(cleanup) = &self.cleanup else {
            return Ok(());
        };
        let memory = cleanup.memory.clone();
        self.retry_cleanup_with(&memory)
    }
    fn retry_cleanup_with(&mut self, port: &impl Port) -> Result<(), Error> {
        if let Some(cleanup) = &mut self.cleanup {
            release_regions(port, &mut cleanup.regions)?;
            self.cleanup = None;
        }
        Ok(())
    }
}

impl From<Error> for PoolCreateError {
    fn from(error: Error) -> Self {
        Self {
            error,
            cleanup: None,
        }
    }
}

impl std::fmt::Debug for PoolCreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolCreateError")
            .field("error", &self.error)
            .field("pending_regions", &self.pending_regions())
            .finish()
    }
}

impl Drop for PoolCreateError {
    fn drop(&mut self) {
        let _ = self.retry_cleanup();
    }
}
fn add_region(
    port: &impl Port,
    regions: &mut Vec<Region>,
    start: u64,
    size: u64,
) -> Result<(), MemoryError> {
    let range = ByteRange::new(GuestVa(start), size)?;
    let bytes = usize::try_from(size).map_err(|_| MemoryError::Overflow)?;
    let backing = port.allocate(bytes)?;
    regions.push(Region {
        backing,
        mapping: None,
    });
    let mapping = port.map(range, backing)?;
    if let Some(region) = regions.last_mut() {
        region.mapping = Some(mapping);
    }
    Ok(())
}

struct Slot {
    block: GuestVa,
    tp: GuestVa,
    stack: ByteRange,
    errno: GuestVa,
    /// Token of the running thread; meaningful while the busy bit is set.
    token: u64,
}

/// A published thread: its TLS block is fully written. Not `Clone`; give it back
/// with [`ThreadPool::exit`].
#[derive(Debug)]
pub struct ThreadBlock {
    slot: usize,
    token: u64,
    tp: GuestVa,
    block: ByteRange,
    stack: ByteRange,
    errno: GuestVa,
    tcb: TcbGuard,
}
impl ThreadBlock {
    /// Guest thread pointer: the TCB start, above the static TLS area.
    pub fn tp(&self) -> GuestVa {
        self.tp
    }
    /// The whole thread block: static TLS, TCB and DTV.
    pub fn block(&self) -> ByteRange {
        self.block
    }
    /// The mapped guest stack, excluding its guard gaps.
    pub fn stack(&self) -> ByteRange {
        self.stack
    }
    /// The thread's errno word: Neonwake-owned, after the block (never a
    /// TCB word), zero at every start, and the address an errno-location
    /// service returns (FreeBSD `__error()`). Guest code writes it; no
    /// service does.
    pub fn errno(&self) -> GuestVa {
        self.errno
    }
    /// The pool's emulator-written TCB/DTV words, this block's included.
    pub fn tcb(&self) -> TcbGuard {
        self.tcb
    }
}

/// Read-only identity of one live start, not ownership of its slot.
/// The globally fresh token rejects foreign pools and reused slots.
pub(crate) struct ThreadIdentity {
    slot: usize,
    token: u64,
    generation: u64,
}

pub struct ThreadPool {
    memory: Memory,
    plan: StaticTlsPlan,
    /// Block contents shared by every thread: templates, explicit zero fill and
    /// the DTV generation. tp-dependent words are patched per start.
    image: Box<[u8]>,
    slots: Vec<Slot>,
    regions: Vec<Region>,
    busy: u64,
    tcb: TcbGuard,
}

impl ThreadPool {
    /// Maps every slot's stack and TLS block, then checks that the guard gaps
    /// hold no other mapping. `templates[i]` is module i's initialized bytes.
    /// On failure releases what it can; [`PoolCreateError`] retains ownership
    /// of any blocked cleanup so the caller can retry without losing handles.
    /// O(S + K) to build the image, plus O(T) backings/mappings and one O(M)
    /// mapping-table read for T slots and M existing mappings.
    pub fn new(
        memory: &Memory,
        plan: StaticTlsPlan,
        templates: &[&[u8]],
        config: PoolConfig,
    ) -> Result<Self, PoolCreateError> {
        Self::new_with(memory, memory, plan, templates, config)
    }
    fn new_with(
        port: &impl Port,
        memory: &Memory,
        plan: StaticTlsPlan,
        templates: &[&[u8]],
        config: PoolConfig,
    ) -> Result<Self, PoolCreateError> {
        let Geometry {
            block_offset,
            errno,
            backing,
            stride,
            end,
        } = geometry(&plan, config)?;
        let image = image(&plan, templates)?;

        let mut regions = Vec::with_capacity(2 * config.slots);
        let mut slots = Vec::with_capacity(config.slots);
        let created = (|| {
            for i in 0..config.slots as u64 {
                let start = config.base.0 + i * stride;
                let stack = start + config.guard_bytes;
                let block = start + block_offset;
                add_region(port, &mut regions, stack, config.stack_bytes)?;
                add_region(port, &mut regions, block, backing)?;
                slots.push(Slot {
                    block: GuestVa(block),
                    tp: GuestVa(block + plan.static_bytes()),
                    stack: ByteRange::new(GuestVa(stack), config.stack_bytes)?,
                    errno: GuestVa(block + errno),
                    token: 0,
                });
            }
            only_owned(memory, config.base.0, end, regions.len())
        })();
        if let Err(cause) = created {
            return Err(match release_regions(port, &mut regions) {
                Err(cleanup) => PoolCreateError {
                    error: Error::Rollback { cause, cleanup },
                    cleanup: Some(Cleanup {
                        memory: memory.clone(),
                        regions,
                    }),
                },
                Ok(()) => Error::Memory(cause).into(),
            });
        }
        let tcb = TcbGuard::new(&plan, slots[0].tp, stride, slots.len());
        Ok(Self {
            memory: memory.clone(),
            plan,
            image,
            slots,
            regions,
            busy: 0,
            tcb,
        })
    }

    /// Takes the lowest free slot, writes the complete block (templates, zero
    /// tail and padding, self-pointer, DTV, zero errno word) in one checked
    /// copy, and only then publishes it. O(S + K) bytes copied, one write. A
    /// failed write leaves the slot free and publishes nothing.
    pub fn start(&mut self) -> Result<ThreadBlock, Error> {
        let memory = self.memory.clone();
        self.start_with(&memory)
    }
    fn start_with(&mut self, port: &impl Port) -> Result<ThreadBlock, Error> {
        self.start_by(|at, bytes| port.write(at, bytes).map_err(Error::from))
    }
    /// [`Self::start`] with the block written by one call of `write`, for a
    /// writer other than this pool's `Memory`: a coordinator participant,
    /// whose epoch owns the backing while the space is frozen. A failed
    /// write leaves the slot free and publishes nothing.
    pub(crate) fn start_by<E: From<Error>>(
        &mut self,
        write: impl FnOnce(GuestVa, &[u8]) -> Result<(), E>,
    ) -> Result<ThreadBlock, E> {
        let index = (!self.busy).trailing_zeros() as usize;
        let slot = self.slots.get(index).ok_or(Error::Exhausted)?;
        let token = fresh()?;
        let mut bytes = self.image.to_vec();
        let put = |bytes: &mut [u8], at: u64, value: u64| {
            let at = at as usize;
            bytes[at..at + WORD as usize].copy_from_slice(&value.to_le_bytes());
        };
        let tp = slot.tp.0;
        let at_tp = self.plan.static_bytes();
        let layout = self.plan.layout();
        if let Some(at) = layout.self_pointer {
            put(&mut bytes, at_tp + at, tp);
        }
        if let (Some(at), Some(dtv)) = (layout.dtv_pointer, self.plan.dtv_offset()) {
            put(&mut bytes, at_tp + at, slot.block.0 + dtv);
            // Module index m (position + 1) is DTV word m + 1.
            for (i, module) in self.plan.slots.iter().enumerate() {
                put(
                    &mut bytes,
                    dtv + WORD * (i as u64 + 2),
                    tp - module.tp_offset,
                );
            }
        }
        let block = ThreadBlock {
            slot: index,
            token,
            tp: slot.tp,
            block: ByteRange::new(slot.block, self.plan.block_bytes()).map_err(Error::from)?,
            stack: slot.stack,
            errno: slot.errno,
            tcb: self.tcb,
        };
        write(slot.block, &bytes)?;
        self.slots[index].token = token;
        self.busy |= 1 << index;
        Ok(block)
    }

    /// Returns a slot. The next start rewrites the whole block. O(1).
    pub fn exit(&mut self, block: ThreadBlock) -> Result<(), Error> {
        self.release(&block)
    }
    /// [`Self::exit`] for an owner that keeps the (now stale) block value: a
    /// second release of the same start is `StaleThread`. O(1).
    pub(crate) fn release(&mut self, block: &ThreadBlock) -> Result<(), Error> {
        if !self.is_running(block) {
            return Err(Error::StaleThread);
        }
        self.busy &= !(1 << block.slot);
        Ok(())
    }
    /// Whether `block` is a thread this pool started and has not exited. O(1).
    pub(super) fn is_running(&self, block: &ThreadBlock) -> bool {
        self.live(block.slot, block.token).is_some()
    }
    /// The busy slot whose start issued `token`, shared by owner and resolver
    /// checks. O(1).
    fn live(&self, slot: usize, token: u64) -> Option<&Slot> {
        // The token compare decides; the busy bit is defence in depth.
        self.slots
            .get(slot)
            .filter(|s| self.busy & (1 << slot) != 0 && s.token == token)
    }
    /// Capture authority without duplicating the owning ThreadBlock. O(1).
    pub(crate) fn identity(&self, block: &ThreadBlock) -> Result<ThreadIdentity, Error> {
        if !self.is_running(block) {
            return Err(Error::StaleThread);
        }
        Ok(ThreadIdentity {
            slot: block.slot,
            token: block.token,
            generation: self.plan.generation(),
        })
    }

    /// Stack of this exact live start; released/reused or foreign tokens refuse.
    pub(crate) fn live_stack(&self, identity: &ThreadIdentity) -> Result<ByteRange, Error> {
        let slot = self
            .live(identity.slot, identity.token)
            .ok_or(Error::StaleThread)?;
        if identity.generation != self.plan.generation() {
            return Err(Error::StaleModule);
        }
        Ok(slot.stack)
    }

    /// Address in a live thread's admitted static module, independent of guest
    /// DTV contents. Zero-sized modules and one-past addresses reject. O(1).
    pub(crate) fn static_address(
        &self,
        identity: &ThreadIdentity,
        module: u64,
        offset: u64,
    ) -> Result<GuestVa, Error> {
        let slot = self
            .live(identity.slot, identity.token)
            .ok_or(Error::StaleThread)?;
        if identity.generation != self.plan.generation() {
            return Err(Error::StaleModule);
        }
        let position = module.checked_sub(1).ok_or(Error::StaleModule)?;
        let position = usize::try_from(position).map_err(|_| Error::StaleModule)?;
        let id = self.plan.module_id(position).ok_or(Error::StaleModule)?;
        let (_, size) = self.plan.template_bytes(id)?;
        if offset >= size {
            return Err(Error::AddressRange);
        }
        let base = slot
            .tp
            .0
            .checked_sub(self.plan.tp_offset(id)?)
            .ok_or(Error::Overflow)?;
        Ok(GuestVa(base.checked_add(offset).ok_or(Error::Overflow)?))
    }

    pub(crate) fn memory(&self) -> &Memory {
        &self.memory
    }

    /// Unmaps and frees every slot. Busy while a thread is running. After the
    /// first call no thread can start; a failed release is kept and retried by
    /// the next call. O(T).
    pub fn close(&mut self) -> Result<(), Error> {
        let memory = self.memory.clone();
        self.close_with(&memory)
    }
    fn close_with(&mut self, port: &impl Port) -> Result<(), Error> {
        if self.busy != 0 {
            return Err(Error::Busy);
        }
        self.slots.clear();
        release_regions(port, &mut self.regions).map_err(Error::from)
    }

    /// The TCB/DTV words every block of this pool refuses ([`TcbGuard`]).
    pub fn tcb(&self) -> TcbGuard {
        self.tcb
    }
    pub fn plan(&self) -> &StaticTlsPlan {
        &self.plan
    }
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }
    pub fn running(&self) -> usize {
        self.busy.count_ones() as usize
    }
}

/// The shared block image: each module's template at `static_bytes - offset`,
/// every other byte explicitly zero (the errno word included), and DTV words
/// 0 (plan generation) and 1 (highest module index). O(S + K).
fn image(plan: &StaticTlsPlan, templates: &[&[u8]]) -> Result<Box<[u8]>, Error> {
    if templates.len() != plan.len() {
        return Err(Error::Template);
    }
    let mut image = vec![0; thread_bytes(plan)?.1 as usize];
    for (module, template) in plan.slots.iter().zip(templates) {
        if template.len() as u64 != module.init {
            return Err(Error::Template);
        }
        let start = (plan.static_bytes() - module.tp_offset) as usize;
        image[start..start + template.len()].copy_from_slice(template);
    }
    if let Some(dtv) = plan.dtv_offset() {
        let at = dtv as usize;
        image[at..at + WORD as usize].copy_from_slice(&plan.generation().to_le_bytes());
        let at = at + WORD as usize;
        image[at..at + WORD as usize].copy_from_slice(&(plan.len() as u64).to_le_bytes());
    }
    Ok(image.into_boxed_slice())
}

/// The window must hold exactly the pool's own mappings, so every guard gap is
/// a hole. O(M) to read the sorted table, O(log M + T) to count.
fn only_owned(memory: &Memory, start: u64, end: u64, owned: usize) -> Result<(), MemoryError> {
    let table = memory.snapshot_mappings(MAX_TABLE)?;
    let entries = table.entries();
    let first = entries.partition_point(|e| {
        let range = e.mapping.range();
        range.start().0 + range.len() <= start
    });
    let inside = entries[first..]
        .iter()
        .take_while(|e| e.mapping.range().start().0 < end)
        .count();
    if inside == owned {
        Ok(())
    } else {
        Err(MemoryError::Overlap)
    }
}

/// Best effort: closes when no thread is running and ignores release errors.
/// With a running thread, or after a failed release, the regions stay owned by
/// `Memory` until its shutdown. Call `close` to see errors.
impl Drop for ThreadPool {
    fn drop(&mut self) {
        if self.busy == 0 {
            let _ = self.close();
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
