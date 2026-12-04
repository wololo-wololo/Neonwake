//! Admission helpers for executable extents, imports and thread pools.
use super::{CodeLimits, Error, LinkedImage, Profile, charge, reserve};
use crate::{
    coordinator::ImportId,
    machine::{MAX_CODE_RANGES, Machine},
    services::Service,
    tls::{self, ThreadPool, TlsModuleId},
};
use nw_loader::container::{
    binding::DEFERRED_STRIDE,
    sparse::{Role, linked::services::ENTRY_STRIDE},
};
use nw_memory::{BackingId, ByteRange, GuestVa, Mapping, Protection};

/// ELF `PF_X`.
pub(super) const EXECUTE: u32 = 1;

/// Admitted code: the Machine, its import services, the main entry and the
/// admitted range count and bytes.
pub(super) struct Code {
    pub(super) machine: Machine,
    pub(super) services: Box<[Service]>,
    pub(super) deferred_imports: usize,
    pub(super) entry: GuestVa,
    pub(super) ranges: usize,
    pub(super) bytes: u64,
}

/// An admitted pool and its accounted bytes.
pub(super) struct Pool {
    pub(super) pool: ThreadPool,
    pub(super) stack_bytes: u64,
    pub(super) tls_bytes: u64,
    /// Capacity left in the image's `Memory` after the pool.
    pub(super) headroom_bytes: usize,
}

/// A pool refusal with whatever must still be released: a built pool, or a
/// failed construction's own cleanup failure.
pub(super) struct PoolRefusal {
    pub(super) cause: Error,
    /// Boxed: a pool is large and refusals are rare.
    pub(super) pool: Option<Box<ThreadPool>>,
    pub(super) cleanup: Option<tls::Error>,
}
impl PoolRefusal {
    pub(super) fn with(cause: Error, pool: ThreadPool) -> Self {
        Self {
            cause,
            pool: Some(Box::new(pool)),
            cleanup: None,
        }
    }
}
impl From<Error> for PoolRefusal {
    fn from(cause: Error) -> Self {
        Self {
            cause,
            pool: None,
            cleanup: None,
        }
    }
}

/// One final view with the LOAD facts admission needs.
pub(super) struct View {
    pub(super) module: usize,
    pub(super) flags: u32,
    pub(super) mapping: Mapping,
    pub(super) backing: BackingId,
    pub(super) backing_offset: usize,
    /// End of the view's LOAD initialized prefix.
    pub(super) initialized_end: u64,
    /// Whether this view is its whole LOAD (no RELRO split).
    pub(super) whole: bool,
}
impl View {
    pub(super) fn code(&self) -> Option<ByteRange> {
        let range = self.mapping.range();
        let end = (range.start().0 + range.len()).min(self.initialized_end);
        if self.flags & EXECUTE == 0 || end <= range.start().0 {
            return None;
        }
        ByteRange::new(range.start(), end - range.start().0).ok()
    }
}

/// Walks the image's final views in lockstep with the retained plan's LOADs.
/// O(V + L) for V views and L LOADs.
pub(super) fn views<'i>(
    image: &'i LinkedImage<'_>,
) -> impl Iterator<Item = Result<View, Error>> + 'i {
    let plan = image.plan();
    let mut loads = plan.modules().iter().enumerate().flat_map(|(m, module)| {
        let ordinal = module.layout().placement().ordinal;
        module
            .layout()
            .segments()
            .iter()
            .map(move |s| (m, ordinal, s))
    });
    let mut current = loads.next();
    image.segments().iter().map(move |view| {
        // Views of one LOAD are consecutive and cover it exactly in order.
        while let Some((_, ordinal, s)) = current {
            if view.module_ordinal == ordinal
                && view.program_ordinal == s.program_ordinal()
                && view.mapping.range().start().0
                    == s.range().start().0 + view.backing_offset as u64
            {
                break;
            }
            current = loads.next();
        }
        let (m, _, s) = current.ok_or(Error::Layout)?;
        let file = s.file_range();
        Ok(View {
            module: m,
            flags: s.declared_flags(),
            mapping: view.mapping,
            backing: view.backing,
            backing_offset: view.backing_offset,
            initialized_end: s.range().start().0 + (file.end - file.start),
            whole: view.backing_offset == 0 && view.mapping.range().len() == s.range().len(),
        })
    })
}

/// Collects callable (`NOTYPE | FUNC`) deferred-stop entries in a single O(D + M)
/// forward walk using the ascending order of `deferred_rows`.
fn callable_deferred_entries(
    image: &LinkedImage<'_>,
    range: ByteRange,
    bound: usize,
    workspace_cap: usize,
    workspace: &mut usize,
) -> Result<Vec<GuestVa>, Error> {
    let modules = image.plan().modules();
    let deferred_rows = image.deferred_rows();
    let mut callable_flags = reserve::<bool>(deferred_rows.len())?;
    let mut count = 0usize;
    let mut m = 0usize;
    let mut mod_start = 0usize;
    for &row in deferred_rows {
        while m < modules.len() && row >= mod_start + modules[m].metadata().symbols().len() {
            mod_start += modules[m].metadata().symbols().len();
            m += 1;
        }
        let sym_kind = modules
            .get(m)
            .and_then(|module| module.metadata().symbols().get(row - mod_start))
            .map(|s| s.kind);
        let is_callable = sym_kind.is_some_and(|kind| matches!(kind, 0 | 2));
        if is_callable {
            count += 1;
        }
        callable_flags.push(is_callable);
    }
    if bound.saturating_add(count) > MAX_CODE_RANGES {
        return Err(Error::Imports);
    }
    charge(
        workspace,
        count * (2 * size_of::<(GuestVa, ImportId)>()),
        workspace_cap,
    )?;
    let mut entries = reserve(count)?;
    for (k, is_callable) in callable_flags.into_iter().enumerate() {
        if is_callable {
            entries.push(GuestVa(range.start().0 + k as u64 * DEFERRED_STRIDE));
        }
    }
    Ok(entries)
}

/// Executable extents from final views, the bound service imports and the
/// Machine. Counts and limits are checked before any allocation.
pub(super) fn admit_code(
    image: &LinkedImage<'_>,
    profile: Profile,
    workspace: &mut usize,
) -> Result<Code, Error> {
    let limits = CodeLimits {
        ranges: profile.code.ranges.min(CodeLimits::DEFAULT.ranges),
        bytes: profile.code.bytes.min(CodeLimits::DEFAULT.bytes),
    };
    let memory = image.memory();
    let (mut count, mut bytes) = (0usize, 0u64);
    for view in views(image) {
        let view = view?;
        // Each executable LOAD must be one code range: the Machine decodes
        // within one range, so an instruction crossing a RELRO split
        // would fail at run time.
        if view.flags & EXECUTE != 0 && !view.whole {
            return Err(Error::SplitCode);
        }
        if let Some(range) = view.code() {
            // Final permissions come from the live mapping table.
            if memory.protection(view.mapping).map_err(Error::Memory)? != Protection::Read {
                return Err(Error::Permission);
            }
            count += 1;
            bytes = bytes.saturating_add(range.len());
        }
    }
    if count == 0 {
        return Err(Error::NoCode);
    }
    if count > limits.ranges || bytes > limits.bytes {
        return Err(Error::Code(crate::Error::Limit));
    }
    let slots = image
        .service_range()
        .map_or(0, |r| (r.len() / ENTRY_STRIDE) as usize);
    let address = |slot: usize| {
        image
            .service_range()
            .map(|r| GuestVa(r.start().0 + slot as u64 * ENTRY_STRIDE))
    };
    let bound = (0..slots)
        .filter(|&slot| {
            address(slot)
                .and_then(|a| image.service_target(a))
                .is_some()
        })
        .count();
    // Deferred-stop entries that a call can reach: NOTYPE and FUNC rows.
    // Data rows stay unmapped addresses whose access faults.
    let deferred = match image.deferred_range() {
        None => Vec::new(),
        Some(range) => callable_deferred_entries(
            image,
            range,
            bound,
            profile.workspace,
            workspace,
        )?,
    };
    charge(
        workspace,
        2 * count * size_of::<ByteRange>()
            + bound * (size_of::<(GuestVa, ImportId)>() + size_of::<Service>()),
        profile.workspace,
    )?;
    let mut ranges = reserve(count)?;
    for view in views(image) {
        ranges.extend(view?.code());
    }
    let mut imports = reserve(bound + deferred.len())?;
    let mut services = reserve(bound)?;
    for slot in 0..slots {
        let Some(address) = address(slot) else { break };
        if let Some(target) = image.service_target(address) {
            let service = target
                .catalog()
                .handler(target.token())
                .map_err(|_| Error::Services)?;
            imports.push((address, ImportId(services.len() as u32)));
            services.push(service);
        }
    }
    // Trap imports follow the services: their dispatcher slots are empty,
    // so a call stops with `missing-import` at the entry, never answered.
    for (j, &entry) in deferred.iter().enumerate() {
        imports.push((entry, ImportId((services.len() + j) as u32)));
    }
    let machine = Machine::with_limit(memory, &ranges, &imports, limits.bytes)
        .map_err(Error::Code)?
        .with_traps_from(ImportId(services.len() as u32));
    let main = image
        .plan()
        .modules()
        .iter()
        .find(|m| m.layout().placement().role == Role::Main)
        .and_then(|m| m.layout().entry())
        .ok_or(Error::Entry)?;
    machine
        .check_entry(GuestVa(main))
        .map_err(|_| Error::Entry)?;
    Ok(Code {
        machine,
        services: services.into_boxed_slice(),
        deferred_imports: deferred.len(),
        entry: GuestVa(main),
        ranges: count,
        bytes,
    })
}

/// The pool, from the exact moved plan and the adapter's relocated
/// templates, inside one reservation and the image's headroom.
pub(super) fn admit_pool(
    image: &LinkedImage<'_>,
    plan: tls::StaticTlsPlan,
    profile: Profile,
    workspace: &mut usize,
) -> Result<Pool, PoolRefusal> {
    let footprint = tls::footprint(&plan, profile.pool).map_err(Error::Pool)?;
    let window = footprint.window;
    let (start, end) = (window.start().0, window.start().0 + window.len());
    let reserved = image
        .service_layout()
        .reserved_regions()
        .iter()
        .any(|r| r.start().0 <= start && end <= r.start().0 + r.len());
    let overlaps = image
        .plan()
        .modules()
        .iter()
        .flat_map(|m| m.layout().pages())
        .any(|p| p.start < end && start < p.end);
    if !reserved || overlaps {
        return Err(Error::Placement.into());
    }
    let pool_bytes = footprint
        .stack_bytes
        .checked_add(footprint.tls_bytes)
        .ok_or(Error::Capacity)?;
    // The live remainder of the image's capacity, so storage another
    // owner already took from the headroom is not counted twice.
    let capacity = image.plan().cost().logical_bytes + image.plan().memory_headroom();
    let before = image.memory().stats().map_err(Error::Memory)?.logical_bytes;
    if pool_bytes > capacity.saturating_sub(before) as u64 {
        return Err(Error::Capacity.into());
    }
    let slots_u64 = u64::try_from(profile.pool.slots).map_err(|_| Error::Capacity)?;
    let template_block =
        usize::try_from(footprint.tls_bytes / slots_u64).map_err(|_| Error::Capacity)?;
    // The pool's shared block image plus the ordered template list.
    charge(
        workspace,
        template_block + plan.len() * size_of::<&[u8]>(),
        profile.workspace,
    )?;
    let adapter = image.tls_resolver();
    let mut ordered: Vec<Option<&[u8]>> = reserve(plan.len())?;
    ordered.resize(plan.len(), None);
    for template in image.tls_templates() {
        let slot = adapter
            .module_id(template.module_index())
            .and_then(|id: TlsModuleId| usize::from(id.index()).checked_sub(1))
            .and_then(|index| ordered.get_mut(index))
            .ok_or(Error::Tls)?;
        if slot.replace(template.bytes()).is_some() {
            return Err(Error::Tls.into());
        }
    }
    let mut flat = reserve(plan.len())?;
    for slot in ordered {
        flat.push(slot.ok_or(Error::Tls)?);
    }
    let pool = match ThreadPool::new(image.memory(), plan, &flat, profile.pool) {
        Ok(pool) => pool,
        Err(mut e) => {
            // One explicit retry without waiting (the error's drop may
            // retry again); a failure stays a typed cleanup failure and
            // the remaining regions are left to storage close.
            let cleanup = e.retry_cleanup().err();
            return Err(PoolRefusal {
                cause: Error::Pool(e.error()),
                pool: None,
                cleanup,
            });
        }
    };
    let after = match image.memory().stats() {
        Ok(stats) => stats.logical_bytes,
        Err(e) => return Err(PoolRefusal::with(Error::Memory(e), pool)),
    };
    if after as u64 != before as u64 + pool_bytes {
        return Err(PoolRefusal::with(Error::Accounting, pool));
    }
    Ok(Pool {
        pool,
        stack_bytes: footprint.stack_bytes,
        tls_bytes: footprint.tls_bytes,
        headroom_bytes: capacity.saturating_sub(after),
    })
}
