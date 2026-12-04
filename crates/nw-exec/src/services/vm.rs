//! Direct, flexible and reserved guest memory over canonical Memory (#131).
//!
//! [`Vm`] owns one guest address window (the arena) and every area inside
//! it. Each direct allocation is one canonical [`nw_memory`] backing, and
//! every guest mapping of its physical range is an alias of that backing, so
//! a write through any alias is seen through every other. Each flexible
//! mapping call creates one fresh, zero-filled backing. A reservation holds
//! addresses with no backing and no access. Nothing outside the arena is
//! ever mapped, unmapped or protected here, so addresses the host or a live
//! participant relies on (images, stacks, TLS, code) never change.
//!
//! This module is the mechanism: placement, splitting, budgets and the
//! canonical transaction. The guest ABI, the qualified subset and the error
//! codes are in `vm_calls`. Every guest-visible check runs before any change.
//! A topology change is one transaction ([`Vm::apply`]) that restores every
//! alias it touched if a step fails. See docs/DIRECT_MEMORY.md.
use super::errno::Errno;
use nw_memory::{BackingId, ByteRange, GuestVa, Mapping, Memory, Protection};
use std::collections::BTreeMap;

/// The guest page: every area address and length is a multiple of it.
pub const PAGE: u64 = 0x4000;
/// Most areas (mappings and reservations) one [`Vm`] tracks. A call that
/// would exceed it stops the session (`Limit`) instead of inventing a guest
/// error. Each area is at most one canonical mapping; the frozen table that
/// every edit rebuilds holds at most 4,096.
pub const MAX_AREAS: usize = 2048;
/// Most direct allocations one [`Vm`] tracks, with the same rule.
pub const MAX_ALLOCATIONS: usize = 2048;
/// Host bytes of flexible backings may reach this multiple of the flexible
/// budget. Partly unmapped backings stay whole until their last page is
/// unmapped; past the cap a new flexible mapping stops the session (`Limit`).
pub const FLEXIBLE_HELD_FACTOR: u64 = 2;

pub const PROT_CPU_READ: u16 = 0x01;
pub const PROT_CPU_WRITE: u16 = 0x02;
pub const PROT_CPU_EXEC: u16 = 0x04;
pub const PROT_GPU_READ: u16 = 0x10;
pub const PROT_GPU_WRITE: u16 = 0x20;
/// Auxiliary read permission metadata; does not grant CPU access.
pub const PROT_AUX_READ: u16 = 0x40;
/// Auxiliary write permission metadata; implies auxiliary read.
pub const PROT_AUX_WRITE: u16 = 0x80;
/// Every defined guest protection bit (CPU, GPU and two further agents).
pub const PROT_DEFINED: u16 = 0x3f7;
/// CPU read/write plus retained GPU and auxiliary permission metadata.
pub const PROT_MODELLED: u16 = PROT_CPU_READ
    | PROT_CPU_WRITE
    | PROT_GPU_READ
    | PROT_GPU_WRITE
    | PROT_AUX_READ
    | PROT_AUX_WRITE;

/// Explicit sizes of one process's memory services.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmConfig {
    /// Bytes of the direct (physical) address space, `[0, direct_size)`.
    pub direct_size: u64,
    /// Bytes of flexible memory the process may have mapped at once.
    pub flexible_size: u64,
    /// The service-owned guest address window: no other owner maps in it.
    pub arena: GuestVa,
    pub arena_len: u64,
}

/// Why a call was refused before any change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A guest-visible error with this errno number.
    Guest(Errno),
    /// Behaviour outside the qualified subset: the session stops.
    Unsupported,
    /// A host cap ([`MAX_AREAS`], [`MAX_ALLOCATIONS`], the arena): the
    /// session stops.
    Limit,
    /// Another owner holds canonical memory the change needs: a lease or a
    /// pending publication of a backing it touches, or a pinned mapping table
    /// (docs/MEMORY_CONTRACT.md: edits never wait for them). No canonical
    /// change: the areas, bytes and backings are as before, though aliases
    /// restored after a step may carry new mapping handles. Owners inside
    /// the coordinator never cause it, because GPU work ends before services
    /// run (docs/AUDIT_175_FIXES.md).
    Busy,
}
pub type Refused<T> = Result<T, Refusal>;
pub(super) const EINVAL: Refusal = Refusal::Guest(Errno::EINVAL);
pub(super) const ENOMEM: Refusal = Refusal::Guest(Errno::ENOMEM);
pub(super) const EAGAIN: Refusal = Refusal::Guest(Errno::EAGAIN);
pub(super) const ENOTSUP: Refusal = Refusal::Guest(Errno::EOPNOTSUPP);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Addresses held with no backing and no access.
    Reserved,
    /// Direct memory at this physical offset.
    Direct { phys: u64 },
    /// Flexible memory at this offset of its own backing.
    Flexible { backing: BackingId, offset: u64 },
}

/// One area of the arena: a guest range of one kind and one protection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub len: u64,
    pub kind: Kind,
    /// Guest protection bits within [`PROT_MODELLED`]; write implies read.
    pub prot: u16,
    /// Guest memory type (direct memory only; 0 otherwise).
    pub mtype: u32,
    /// Mapped with the no-coalesce flag: never merged with a neighbour.
    pub no_coalesce: bool,
    /// The canonical alias; `None` for a reservation or before mapping.
    pub mapping: Option<Mapping>,
}

impl Area {
    /// A new area of `len` bytes, not yet mapped.
    pub fn new(len: u64, kind: Kind, prot: u16, mtype: u32, no_coalesce: bool) -> Self {
        Self {
            len,
            kind,
            prot,
            mtype,
            no_coalesce,
            mapping: None,
        }
    }
    /// The part `[from, to)` of this area, which starts at `start`.
    fn piece(&self, start: u64, from: u64, to: u64) -> Self {
        let d = from - start;
        let kind = match self.kind {
            Kind::Reserved => Kind::Reserved,
            Kind::Direct { phys } => Kind::Direct { phys: phys + d },
            Kind::Flexible { backing, offset } => Kind::Flexible {
                backing,
                offset: offset + d,
            },
        };
        Self {
            len: to - from,
            kind,
            mapping: None,
            ..*self
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Allocation {
    pub len: u64,
    pub mtype: u32,
    pub backing: BackingId,
}

/// A planned topology change: areas to remove and areas to add.
#[derive(Debug, Default)]
pub struct Change {
    remove: Vec<u64>,
    insert: Vec<(u64, Area)>,
    /// A flexible backing created for this change; freed if it fails.
    created: Option<BackingId>,
    /// The guest range whose contents, backing or protection may change.
    /// Parts of split areas outside it are re-mapped identically.
    span: (u64, u64),
}

/// Canonical CPU access for a guest protection: write implies read, GPU bits
/// have no CPU effect.
fn host(prot: u16) -> Protection {
    if prot & PROT_CPU_WRITE != 0 {
        Protection::ReadWrite
    } else if prot & PROT_CPU_READ != 0 {
        Protection::Read
    } else {
        Protection::None
    }
}

pub(super) fn aligned(value: u64, to: u64) -> bool {
    value & (to - 1) == 0
}
/// `value` rounded up to `to` (a power of two), `None` on overflow.
pub(super) fn align_up(value: u64, to: u64) -> Option<u64> {
    Some(value.checked_add(to - 1)? & !(to - 1))
}

pub struct Vm {
    memory: Memory,
    config: VmConfig,
    areas: BTreeMap<u64, Area>,
    direct: BTreeMap<u64, Allocation>,
    /// Flexible backing -> (bytes of it still mapped by some area, size).
    flex: BTreeMap<BackingId, (u64, u64)>,
    flexible_used: u64,
    /// Bytes of every live flexible backing. A backing is freed only when no
    /// area maps any of it, so this can exceed `flexible_used`; it is capped
    /// at [`FLEXIBLE_HELD_FACTOR`] times the budget.
    flexible_held: u64,
}

impl Vm {
    /// A service over `memory` whose arena holds no mapping. The arena, the
    /// direct size and the flexible budget are whole pages, the arena is not
    /// empty and does not wrap (`InvalidOperation`, `Overflow`), and the table
    /// shows no mapping inside it (`Overlap`). O(M) for M mappings.
    pub fn new(memory: Memory, config: VmConfig) -> Result<Self, nw_memory::Error> {
        let end = config
            .arena
            .0
            .checked_add(config.arena_len)
            .ok_or(nw_memory::Error::Overflow)?;
        if config.arena_len == 0
            || !aligned(config.arena.0, PAGE)
            || !aligned(config.arena_len, PAGE)
            || !aligned(config.direct_size, PAGE)
            || !aligned(config.flexible_size, PAGE)
        {
            return Err(nw_memory::Error::InvalidOperation);
        }
        let table = memory.snapshot_mappings(nw_memory::MAX_CPU_EPOCH_MAPPINGS)?;
        if table.entries().iter().any(|e| {
            let r = e.mapping.range();
            r.start().0 < end && r.start().0 + r.len() > config.arena.0
        }) {
            return Err(nw_memory::Error::Overlap);
        }
        Ok(Self {
            memory,
            config,
            areas: BTreeMap::new(),
            direct: BTreeMap::new(),
            flex: BTreeMap::new(),
            flexible_used: 0,
            flexible_held: 0,
        })
    }

    pub fn memory(&self) -> &Memory {
        &self.memory
    }
    pub fn config(&self) -> VmConfig {
        self.config
    }
    pub fn areas(&self) -> impl Iterator<Item = (u64, &Area)> {
        self.areas.iter().map(|(&start, area)| (start, area))
    }
    pub fn allocations(&self) -> impl Iterator<Item = (u64, &Allocation)> {
        self.direct.iter().map(|(&start, a)| (start, a))
    }
    /// Flexible bytes mapped now, charged against the budget.
    pub fn flexible_used(&self) -> u64 {
        self.flexible_used
    }
    fn arena_end(&self) -> u64 {
        self.config.arena.0 + self.config.arena_len
    }
    /// Whether `[start, end)` lies inside the arena.
    pub fn in_arena(&self, start: u64, end: u64) -> bool {
        start >= self.config.arena.0 && start <= end && end <= self.arena_end()
    }

    // ---- Direct (physical) memory -------------------------------------

    /// Allocates `len` bytes of direct memory at the lowest `alignment`
    /// aligned free offset with the whole block inside `[start, end)`, and
    /// creates its one canonical backing. The caller has checked that `len`
    /// and `alignment` are whole pages, `alignment` a power of two and
    /// `end <= direct_size`. EAGAIN when nothing fits. O(log A + k) for A
    /// allocations, k of them in the window, plus the backing creation.
    pub fn allocate(
        &mut self,
        start: u64,
        end: u64,
        len: u64,
        alignment: u64,
        mtype: u32,
    ) -> Result<Refused<u64>, nw_memory::Error> {
        let Some(phys) = self.find_direct(start, end, len, alignment) else {
            return Ok(Err(EAGAIN));
        };
        if self.direct.len() >= MAX_ALLOCATIONS {
            return Ok(Err(Refusal::Limit));
        }
        let size = usize::try_from(len).map_err(|_| nw_memory::Error::Overflow)?;
        let backing = self.memory.allocate(size)?;
        self.direct.insert(
            phys,
            Allocation {
                len,
                mtype,
                backing,
            },
        );
        Ok(Ok(phys))
    }

    /// The lowest aligned offset in `[start, end)` where `len` bytes fit
    /// between allocations. O(log A + k).
    fn find_direct(&self, start: u64, end: u64, len: u64, alignment: u64) -> Option<u64> {
        find_gap(&self.direct, |a| a.len, start, end, len, alignment)
    }

    /// The allocation holding all of `[phys, phys + len)`. O(log A).
    pub fn holding(&self, phys: u64, len: u64) -> Option<(u64, &Allocation)> {
        let (&s, a) = self.direct.range(..=phys).next_back()?;
        (phys.checked_add(len)? <= s + a.len).then_some((s, a))
    }

    /// Releases the whole allocation that begins at `start` with exactly
    /// `len` bytes and no live mapping, freeing its backing. Anything else
    /// (a partial or spanning range, unallocated pages, a mapped allocation)
    /// is outside the subset: public sources disagree or never measured it.
    /// O(log A + N) for N areas, N <= [`MAX_AREAS`].
    pub fn release(&mut self, start: u64, len: u64) -> Result<Refused<()>, nw_memory::Error> {
        match self.direct.get(&start) {
            Some(a) if a.len == len => {}
            _ => return Ok(Err(Refusal::Unsupported)),
        }
        let mapped = self.areas.values().any(|a| match a.kind {
            Kind::Direct { phys } => phys < start + len && phys + a.len > start,
            _ => false,
        });
        if mapped {
            return Ok(Err(Refusal::Unsupported));
        }
        let backing = self.direct[&start].backing;
        self.memory.free(backing)?;
        self.direct.remove(&start);
        Ok(Ok(()))
    }

    // ---- Virtual ranges -------------------------------------------------

    /// The lowest `alignment`-aligned arena address where `len` bytes fit
    /// between areas. O(log N + k).
    fn find_hole(&self, len: u64, alignment: u64) -> Option<u64> {
        find_gap(
            &self.areas,
            |a| a.len,
            self.config.arena.0,
            self.arena_end(),
            len,
            alignment,
        )
    }

    /// Areas overlapping `[start, end)`, in address order. O(log N + k).
    fn overlapping(&self, start: u64, end: u64) -> impl Iterator<Item = (u64, &Area)> {
        let first = self
            .areas
            .range(..start)
            .next_back()
            .filter(|(s, a)| **s + a.len > start)
            .map(|(&s, a)| (s, a));
        first
            .into_iter()
            .chain(self.areas.range(start..end).map(|(&s, a)| (s, a)))
    }

    /// Plans placing `area`. `fixed` takes `at` exactly: the range must lie
    /// in the arena (else `Unsupported`), areas there are replaced, except
    /// that `no_overwrite` refuses a mapping there with ENOMEM and a
    /// reservation there as `Unsupported` (sources conflict). Otherwise the
    /// lowest fitting aligned hole is used; a full arena is `Limit`, because
    /// the arena is a host choice smaller than the guest's address space.
    /// The caller has checked `area.len`, `at` and `alignment`. Returns the
    /// address and the change. O(log N + k).
    pub fn plan_place(
        &self,
        at: Option<u64>,
        area: Area,
        alignment: u64,
        no_overwrite: bool,
    ) -> Refused<(u64, Change)> {
        let mut change = Change::default();
        let at = match at {
            Some(at) => {
                let end = at.checked_add(area.len).ok_or(Refusal::Unsupported)?;
                if !self.in_arena(at, end) {
                    return Err(Refusal::Unsupported);
                }
                for (s, a) in self.overlapping(at, end) {
                    if no_overwrite {
                        return Err(if a.kind == Kind::Reserved {
                            Refusal::Unsupported
                        } else {
                            ENOMEM
                        });
                    }
                    self.trim(&mut change, s, a, at, end, None);
                }
                at
            }
            None => self.find_hole(area.len, alignment).ok_or(Refusal::Limit)?,
        };
        change.span = (at, at + area.len);
        change.insert.push((at, area));
        self.check_count(&change)?;
        Ok((at, change))
    }

    /// Validates placement first, then allocates a flexible backing and attaches
    /// it to the planned change. O(log N + k).
    pub fn plan_flexible(
        &mut self,
        at: Option<u64>,
        len: u64,
        prot: u16,
        no_overwrite: bool,
        no_coalesce: bool,
    ) -> Result<Refused<(u64, Change)>, nw_memory::Error> {
        let placeholder = Area::new(len, Kind::Reserved, prot, 0, no_coalesce);
        let (placed, mut change) = match self.plan_place(at, placeholder, PAGE, no_overwrite) {
            Ok(planned) => planned,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let replaced = self.flexible_in(placed, placed.saturating_add(len));
        let backing = match self.create_flexible(len, replaced)? {
            Ok(backing) => backing,
            Err(refusal) => return Ok(Err(refusal)),
        };
        if let Some((_, area)) = change.insert.last_mut() {
            area.kind = Kind::Flexible { backing, offset: 0 };
        }
        Self::attach(&mut change, backing);
        Ok(Ok((placed, change)))
    }

    /// Records removing area `a` at `s` and re-adding its parts outside
    /// `[from, to)`, plus `middle` (the transformed inside part) when given.
    fn trim(
        &self,
        change: &mut Change,
        s: u64,
        a: &Area,
        from: u64,
        to: u64,
        middle: Option<Area>,
    ) {
        let end = s + a.len;
        change.remove.push(s);
        if s < from {
            change.insert.push((s, a.piece(s, s, from)));
        }
        if let Some(middle) = middle {
            change.insert.push((s.max(from), middle));
        }
        if end > to {
            change.insert.push((to, a.piece(s, to, end)));
        }
    }

    fn check_count(&self, change: &Change) -> Refused<()> {
        let after = self.areas.len() - change.remove.len() + change.insert.len();
        if after > MAX_AREAS {
            return Err(Refusal::Limit);
        }
        Ok(())
    }

    /// Plans unmapping the page range `[start, end)`: every area there is
    /// removed, reservations included, parts outside are kept and holes are
    /// allowed. A range reaching outside the arena is `Unsupported`, because
    /// other owners map there. O(log N + k).
    pub fn plan_unmap(&self, start: u64, end: u64) -> Refused<Change> {
        if !self.in_arena(start, end) {
            return Err(Refusal::Unsupported);
        }
        let mut change = Change {
            span: (start, end),
            ..Change::default()
        };
        for (s, a) in self.overlapping(start, end) {
            self.trim(&mut change, s, a, start, end, None);
        }
        self.check_count(&change)?;
        Ok(change)
    }

    /// Plans protecting the mapped pages of `[start, end)` with `prot`, and
    /// with `mtype` as well (direct areas only). Gaps are skipped. A
    /// reservation in the range, a range reaching outside the arena, or a
    /// memory-type change (which retypes every alias of the direct pages) is
    /// `Unsupported`; with `mtype`, a flexible page is ENOTSUP and nothing
    /// changes. O(log N + k).
    pub fn plan_protect(
        &self,
        start: u64,
        end: u64,
        prot: u16,
        mtype: Option<u32>,
    ) -> Refused<Change> {
        if !self.in_arena(start, end) {
            return Err(Refusal::Unsupported);
        }
        let mut change = Change {
            span: (start, end),
            ..Change::default()
        };
        for (s, a) in self.overlapping(start, end) {
            match a.kind {
                Kind::Reserved => return Err(Refusal::Unsupported),
                Kind::Flexible { .. } if mtype.is_some() => return Err(ENOTSUP),
                _ => {}
            }
            if mtype.is_some_and(|t| t != a.mtype) {
                return Err(Refusal::Unsupported);
            }
            let mut middle = a.piece(s, s.max(start), (s + a.len).min(end));
            middle.prot = prot;
            self.trim(&mut change, s, a, start, end, Some(middle));
        }
        self.check_count(&change)?;
        Ok(change)
    }

    /// Creates the zero-filled backing of a flexible mapping of `len` bytes
    /// that replaces `replaced` mapped flexible bytes ([`Self::flexible_in`]
    /// of a fixed target). Above the budget afterwards is `Unsupported`: the
    /// console's error there is not established. Past the host cap on held
    /// backings is `Limit`. Attach it to the planned change with
    /// [`Self::attach`], or free it with [`Self::discard_flexible`].
    pub fn create_flexible(
        &mut self,
        len: u64,
        replaced: u64,
    ) -> Result<Refused<BackingId>, nw_memory::Error> {
        if (self.flexible_used - replaced.min(self.flexible_used))
            .checked_add(len)
            .is_none_or(|used| used > self.config.flexible_size)
        {
            return Ok(Err(Refusal::Unsupported));
        }
        let cap = self
            .config
            .flexible_size
            .saturating_mul(FLEXIBLE_HELD_FACTOR);
        if self
            .flexible_held
            .checked_add(len)
            .is_none_or(|held| held > cap)
        {
            return Ok(Err(Refusal::Limit));
        }
        let size = usize::try_from(len).map_err(|_| nw_memory::Error::Overflow)?;
        let backing = self.memory.allocate(size)?;
        self.flex.insert(backing, (0, len));
        self.flexible_held += len;
        Ok(Ok(backing))
    }
    /// Frees a flexible backing that no area maps.
    pub fn discard_flexible(&mut self, backing: BackingId) -> Result<(), nw_memory::Error> {
        if let Some((_, size)) = self.flex.remove(&backing) {
            self.flexible_held -= size;
        }
        self.memory.free(backing)
    }
    /// Host bytes of live flexible backings.
    pub fn flexible_held(&self) -> u64 {
        self.flexible_held
    }
    /// Records that `change` owns the flexible `backing` it maps.
    pub fn attach(change: &mut Change, backing: BackingId) {
        change.created = Some(backing);
    }
    /// Drops a change that will not be applied, freeing the flexible backing
    /// created for it.
    pub fn abandon(&mut self, change: Change) -> Result<(), nw_memory::Error> {
        match change.created {
            Some(backing) => self.discard_flexible(backing),
            None => Ok(()),
        }
    }

    /// The canonical backing and offset of a mapped area kind.
    fn locate(&self, kind: Kind, len: u64) -> Result<(BackingId, u64), nw_memory::Error> {
        match kind {
            Kind::Direct { phys } => {
                let (s, a) = self
                    .holding(phys, len)
                    .ok_or(nw_memory::Error::UnknownBacking)?;
                Ok((a.backing, phys - s))
            }
            Kind::Flexible { backing, offset } => Ok((backing, offset)),
            Kind::Reserved => Err(nw_memory::Error::InvalidOperation),
        }
    }

    /// Whether `change` edits a canonical alias, so needs a topology edit.
    pub fn needs_edit(&self, change: &Change) -> bool {
        change
            .remove
            .iter()
            .any(|s| self.areas.get(s).is_some_and(|a| a.mapping.is_some()))
            || change.insert.iter().any(|(_, a)| a.kind != Kind::Reserved)
    }

    /// Whether the guest range the change alters overlaps `[start, end)`.
    /// Unchanged parts of split areas keep their backing, offset and
    /// protection, so bytes there stay accessible through the change.
    pub fn touches(&self, change: &Change, start: u64, end: u64) -> bool {
        let (from, to) = change.span;
        from < end && to > start && from < to
    }

    /// Checks the canonical table against this `Vm` before a change or a
    /// query, both ways. Every mapping in the arena must be one of its own
    /// areas' aliases with the area's backing, offset and protection (another
    /// owner could have mapped there, or re-protected an alias), and every
    /// alias the areas record must still be mapped (another owner could have
    /// unmapped it). Every backing `change` will map must still exist (an
    /// unmapped allocation's backing could have been freed), and the table
    /// after it must fit the frozen-epoch bound
    /// ([`nw_memory::MAX_CPU_EPOCH_MAPPINGS`]). Foreign or stale state is
    /// `Unsupported`; overflow is `Limit`. Checked before any canonical step,
    /// so the change never fails halfway over it. The backing, offset and
    /// size comparisons are internal consistency checks: they hold unless the
    /// `Vm` or its allocations are inconsistent. O(M(log N + log A) + N +
    /// k(log N + log A + log B)) when `change` is `Some`, or
    /// O(M(log N + log A) + N) when `None`, for M mappings, N areas, A
    /// allocations, k touched/inserted areas and B backings.
    pub fn audit(&self, change: Option<&Change>) -> Result<Refused<()>, nw_memory::Error> {
        let table = match self
            .memory
            .snapshot_mappings(nw_memory::MAX_CPU_EPOCH_MAPPINGS)
        {
            Ok(table) => table,
            Err(nw_memory::Error::Busy) => return Ok(Err(Refusal::Busy)),
            Err(error) => return Err(error),
        };
        let (arena, end) = (self.config.arena.0, self.arena_end());
        let mut found = 0;
        for entry in table.entries() {
            let range = entry.mapping.range();
            let start = range.start().0;
            if start < end && start + range.len() > arena {
                let ours = self.areas.get(&start).is_some_and(|a| {
                    a.mapping == Some(entry.mapping)
                        && host(a.prot) == entry.protection
                        && self
                            .locate(a.kind, a.len)
                            .is_ok_and(|(b, o)| (b, o) == (entry.backing, entry.offset as u64))
                });
                if !ours {
                    return Ok(Err(Refusal::Unsupported));
                }
                found += 1;
            }
        }
        if found != self.areas.values().filter(|a| a.mapping.is_some()).count() {
            return Ok(Err(Refusal::Unsupported));
        }
        if let Some(change) = change {
            for (_, area) in change
                .insert
                .iter()
                .filter(|(_, a)| a.kind != Kind::Reserved)
            {
                let Ok((backing, offset)) = self.locate(area.kind, area.len) else {
                    return Ok(Err(Refusal::Unsupported));
                };
                match self.memory.backing_size(backing) {
                    Ok(size)
                        if offset
                            .checked_add(area.len)
                            .is_some_and(|end| end <= size as u64) => {}
                    Ok(_) | Err(nw_memory::Error::UnknownBacking) => {
                        return Ok(Err(Refusal::Unsupported));
                    }
                    Err(error) => return Err(error),
                }
            }
            let removed = change
                .remove
                .iter()
                .filter(|s| self.areas.get(s).is_some_and(|a| a.mapping.is_some()))
                .count();
            let inserted = change
                .insert
                .iter()
                .filter(|(_, a)| a.kind != Kind::Reserved)
                .count();
            let Some(remaining) = table.entries().len().checked_sub(removed) else {
                return Ok(Err(Refusal::Unsupported));
            };
            if remaining + inserted > nw_memory::MAX_CPU_EPOCH_MAPPINGS {
                return Ok(Err(Refusal::Limit));
            }
        }
        Ok(Ok(()))
    }

    /// Flexible bytes mapped in `[start, end)`. O(log N + k).
    pub fn flexible_in(&self, start: u64, end: u64) -> u64 {
        if start >= end {
            return 0;
        }
        self.overlapping(start, end)
            .filter(|(_, a)| matches!(a.kind, Kind::Flexible { .. }))
            .map(|(s, a)| (s + a.len).min(end) - s.max(start))
            .sum()
    }

    /// Whether any mapped direct area already maps a physical page of
    /// `[phys, phys + len)`. O(N).
    pub fn aliases(&self, phys: u64, len: u64) -> bool {
        let end = phys.saturating_add(len);
        self.areas.values().any(|a| match a.kind {
            Kind::Direct { phys: p } => p < end && p + a.len > phys,
            _ => false,
        })
    }

    /// Applies `change` to canonical memory: unmaps every removed alias, maps
    /// every inserted one, then commits the areas. On a failure every alias
    /// touched is restored (same backing, offset, range and protection, a
    /// fresh mapping generation), a backing created for the change is freed,
    /// and the error is returned. If a restore step fails too, its error is
    /// returned and memory no longer matches the areas: the caller ends the
    /// session (an edit failure is terminal). Must run with no table pin, in
    /// a topology edit. A change with no canonical alias may run anywhere.
    ///
    /// Another owner of the memory the change needs is a refusal, not a
    /// failure: `Ok(Err(Refusal::Busy))` after nothing changed. Before any
    /// step, every alias to remove is probed with a non-waiting exclusive
    /// lease, so a lease or pending publication there changes nothing at all.
    /// A `Busy` that still arrives at a step (a pinned table, another
    /// backing, or a race) is the same refusal once every touched alias is
    /// restored. O(k log M) for k aliases and M mappings.
    pub fn apply(
        &mut self,
        memory: &Memory,
        mut change: Change,
    ) -> Result<Refused<()>, nw_memory::Error> {
        // Every early return frees a flexible backing made for the change.
        if !memory.same_address_space(&self.memory) {
            self.abandon(change)?;
            return Err(nw_memory::Error::StaleMapping);
        }
        for &s in &change.remove {
            let Some(&area) = self.areas.get(&s) else {
                self.abandon(change)?;
                return Err(nw_memory::Error::StaleMapping);
            };
            if let Some(m) = area.mapping {
                match memory.try_lease(m) {
                    Ok(probe) => drop(probe),
                    Err(nw_memory::Error::Busy) => {
                        self.abandon(change)?;
                        return Ok(Err(Refusal::Busy));
                    }
                    Err(error) => {
                        self.abandon(change)?;
                        return Err(error);
                    }
                }
            }
        }
        let mut unmapped: Vec<(u64, Area)> = Vec::new();
        let mut mapped: Vec<Mapping> = Vec::new();
        let result = unmapped
            .try_reserve_exact(change.remove.len())
            .and_then(|()| mapped.try_reserve_exact(change.insert.len()))
            .map_err(|_| nw_memory::Error::Capacity)
            .and_then(|()| {
                for &s in &change.remove {
                    let area = *self.areas.get(&s).ok_or(nw_memory::Error::StaleMapping)?;
                    if let Some(m) = area.mapping {
                        memory.unmap(m)?;
                        unmapped.push((s, area));
                    }
                }
                for (s, area) in &mut change.insert {
                    if area.kind != Kind::Reserved {
                        let (backing, offset) = self.locate(area.kind, area.len)?;
                        let m = memory.map(
                            ByteRange::new(GuestVa(*s), area.len)?,
                            backing,
                            offset,
                            host(area.prot),
                        )?;
                        mapped.push(m);
                        area.mapping = Some(m);
                    }
                }
                Ok(())
            });
        if let Err(error) = result {
            for m in mapped.into_iter().rev() {
                memory.unmap(m)?;
            }
            for (s, area) in unmapped.into_iter().rev() {
                let (backing, offset) = self.locate(area.kind, area.len)?;
                let m = memory.map(
                    ByteRange::new(GuestVa(s), area.len)?,
                    backing,
                    offset,
                    host(area.prot),
                )?;
                if let Some(a) = self.areas.get_mut(&s) {
                    a.mapping = Some(m);
                }
            }
            if let Some(backing) = change.created {
                self.discard_flexible(backing)?;
            }
            return match error {
                nw_memory::Error::Busy => Ok(Err(Refusal::Busy)),
                error => Err(error),
            };
        }
        self.commit(change).map(Ok)
    }

    /// Commits areas and flexible accounting, then frees flexible backings
    /// no area maps any more. O(k log N).
    fn commit(&mut self, change: Change) -> Result<(), nw_memory::Error> {
        let mut freed = Vec::new();
        for s in change.remove {
            if let Some(area) = self.areas.remove(&s)
                && let Kind::Flexible { backing, .. } = area.kind
                && let Some((mapped, _)) = self.flex.get_mut(&backing)
            {
                *mapped -= area.len;
                self.flexible_used -= area.len;
                if *mapped == 0 {
                    freed.push(backing);
                }
            }
        }
        for (s, area) in change.insert {
            if let Kind::Flexible { backing, .. } = area.kind
                && let Some((mapped, _)) = self.flex.get_mut(&backing)
            {
                *mapped += area.len;
                self.flexible_used += area.len;
                freed.retain(|b| *b != backing);
            }
            self.areas.insert(s, area);
        }
        for backing in freed {
            self.discard_flexible(backing)?;
        }
        Ok(())
    }

    /// The area containing `addr`, or with `next` the first area above it.
    /// O(log N).
    pub fn query(&self, addr: u64, next: bool) -> Option<(u64, &Area)> {
        if let Some((&s, a)) = self.areas.range(..=addr).next_back()
            && s + a.len > addr
        {
            return Some((s, a));
        }
        if next {
            return self.areas.range(addr..).next().map(|(&s, a)| (s, a));
        }
        None
    }

    /// Whether the console could have merged the direct area at `start` with
    /// a neighbour, so a query could report a larger range: an adjacent
    /// direct area with contiguous physical pages, the same protection and
    /// type, where either side lacks the no-coalesce flag. O(log N).
    pub fn mergeable(&self, start: u64, area: &Area) -> bool {
        let Kind::Direct { phys } = area.kind else {
            return false;
        };
        let joins = |a: &Area, b: &Area, b_phys: u64, a_phys: u64| {
            a_phys + a.len == b_phys
                && a.prot == b.prot
                && a.mtype == b.mtype
                && !(a.no_coalesce && b.no_coalesce)
        };
        let before = self
            .areas
            .range(..start)
            .next_back()
            .is_some_and(|(&s, a)| match a.kind {
                Kind::Direct { phys: p } => s + a.len == start && joins(a, area, phys, p),
                _ => false,
            });
        let after = self
            .areas
            .range(start + area.len..)
            .next()
            .is_some_and(|(&s, a)| match a.kind {
                Kind::Direct { phys: p } => s == start + area.len && joins(area, a, p, phys),
                _ => false,
            });
        before || after
    }
}

/// Lowest `alignment`-aligned offset in `[start, end)` where `len` bytes fit
/// without overlapping any entry in `map`. O(log M + k).
fn find_gap<T>(
    map: &BTreeMap<u64, T>,
    len_of: impl Fn(&T) -> u64,
    start: u64,
    end: u64,
    len: u64,
    alignment: u64,
) -> Option<u64> {
    let iter_from = align_up(start, alignment)?;
    let mut at = iter_from;
    // An entry starting before `iter_from` can still cover `at`.
    if let Some((&s, item)) = map.range(..iter_from).next_back() {
        at = at.max(align_up(s + len_of(item), alignment)?);
    }
    for (&s, item) in map.range(iter_from..) {
        if at.checked_add(len)? <= s || at >= end {
            break;
        }
        at = at.max(align_up(s + len_of(item), alignment)?);
    }
    (at.checked_add(len)? <= end).then_some(at)
}

#[cfg(test)]
#[path = "vm_tests.rs"]
mod tests;
