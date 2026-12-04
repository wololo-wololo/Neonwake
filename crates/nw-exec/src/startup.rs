//! Retained startup ownership (#143). Explicit admission of an already linked
//! diagnostic image into one owner of its canonical storage, exact TLS plan,
//! service catalog, executable extents, thread pool and coordinator, plus typed
//! relocated parameter ranges. See docs/STARTUP_OWNERSHIP.md.
//!
//! Admission runs no guest instruction. A session runs only through
//! [`StartupOwner::run`] or [`StartupOwner::run_initialized`], which borrow the
//! owned parts, so the storage, registry and plan stay live through every
//! worker, callback and the dispatcher's shutdown.
#![forbid(unsafe_code)]
use crate::{
    coordinator::{AddressMode, CheckedCanonicalPort, Coordinator, ImportId},
    init::{self, InitCaps, InitModule, Lifecycle, Ownership},
    linking::StaticTls,
    machine::{MAX_CODE_RANGES, Machine, Summary},
    services::{
        DispatchError, Dispatcher, InitializedEntry, ReadLimits, ReadPath, RunLimits, Service,
        StartupFailure, catalog::Catalog, run_initialized_machine_session_reported,
        run_machine_session_reported, waits,
    },
    tls::{self, EntryRequest, PoolConfig, ThreadPool, TlsModuleId},
};
use nw_kernel::{GuestClock, Services};
use nw_loader::container::{
    dynamic::Relocation,
    parameters::{self, Kind, MAX_PARAMETER_BYTES, PREFIX_BYTES, Parameters},
    sparse::{
        Role, Segment, SparseModulePlan, SparseProcessPlan,
        linked::{DiagnosticLinkedImage, services::ENTRY_STRIDE},
    },
};
use nw_memory::{BackingId, ByteRange, CleanupFailure, GuestVa, Mapping, Memory, Protection};
use std::{
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

/// The only image shape an owner admits: linked with a retained static TLS
/// adapter and an implemented service catalog.
pub type LinkedImage<'a> = DiagnosticLinkedImage<'a, StaticTls, Catalog>;

/// Default aggregate code-byte cap: the sparse plan's default logical storage
/// limit, which already bounds every LOAD byte before linking.
pub const MAX_CODE_BYTES: u64 = 512 << 20;
/// Default bound on the owner's own accounted metadata capacity.
pub const DEFAULT_WORKSPACE: usize = 4 << 20;
/// ELF `PF_X`.
const EXECUTE: u32 = 1;
const PROCESS_PARAMETERS: u32 = 0x6100_0001;
const MODULE_PARAMETERS: u32 = 0x6100_0002;
/// ELF `PT_GNU_RELRO`.
const RELRO: u32 = 0x6474_e552;

/// Explicit executable admission bounds. Callers may lower the defaults, never
/// raise them. `bytes` bounds admitted canonical storage; admission work is
/// O(K log K) in `K <= ranges` and does not grow with code bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CodeLimits {
    pub ranges: usize,
    pub bytes: u64,
}
impl CodeLimits {
    pub const DEFAULT: Self = Self {
        ranges: MAX_CODE_RANGES,
        bytes: MAX_CODE_BYTES,
    };
}

/// The explicit admission profile: code bounds, thread pool placement and size,
/// and the owner's metadata workspace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Profile {
    pub code: CodeLimits,
    pub pool: PoolConfig,
    pub workspace: usize,
}
impl Profile {
    pub fn new(pool: PoolConfig) -> Self {
        Self {
            code: CodeLimits::DEFAULT,
            pool,
            workspace: DEFAULT_WORKSPACE,
        }
    }
}

/// Separately accounted owner resources. Bytes are logical canonical storage
/// or accounted capacity, not RSS or physical residency.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Accounting {
    /// Admitted executable ranges (one per final executable view).
    pub code_ranges: usize,
    /// Admitted initialized executable bytes (already LOAD storage).
    pub code_bytes: u64,
    /// Thread pool stack bytes, allocated from the image's headroom.
    pub stack_bytes: u64,
    /// Thread pool TLS block bytes, allocated from the image's headroom.
    pub tls_bytes: u64,
    /// Owner metadata capacity charged against [`Profile::workspace`].
    pub workspace_bytes: usize,
    /// Headroom left in the image's `Memory` after the pool.
    pub headroom_bytes: usize,
}

/// Why a parameter envelope was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParameterError {
    /// No biased declared range, a size outside 24..=64 KiB or above the
    /// descriptor's memory size, or no single final view and initialized LOAD
    /// extent holding the whole envelope.
    Extent,
    /// The size word could not be read from canonical memory.
    Unreadable,
    /// A relocation overlaps the 24-byte typed prefix.
    RelocatedPrefix,
    /// A relocation straddles the envelope's end.
    Straddle,
    /// A process envelope outside the main module.
    CompanionProcess,
    /// Two envelopes of one kind in one module.
    Duplicate,
}

/// Admission refusals. Each is checked before the work it guards.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The image's TLS adapter holds no prepared plan, or its templates do not
    /// match the plan's minted identities.
    Tls,
    /// The final views do not follow the retained plan's LOAD order.
    Layout,
    /// No executable view has initialized bytes.
    NoCode,
    /// An executable view's actual protection is not read-only.
    Permission,
    /// A RELRO interval splits an executable LOAD into several views.
    SplitCode,
    /// Code ranges or bytes above [`CodeLimits`], or Machine admission refused.
    Code(crate::Error),
    /// No main entry, or the entry is not in admitted code.
    Entry,
    /// A bound service entry's token was not issued by the retained catalog.
    Services,
    /// Bound services plus callable deferred-stop entries exceed the
    /// Machine's import table cap ([`crate::machine::MAX_CODE_RANGES`]).
    Imports,
    Parameters(ParameterError),
    /// The pool window is not inside one link-time reserved region, or it
    /// intersects a module's owned pages.
    Placement,
    /// Pool stack and TLS bytes exceed the image's explicit headroom.
    Capacity,
    /// Owner metadata above [`Profile::workspace`].
    Workspace,
    /// The pool's configuration or creation failed.
    Pool(tls::Error),
    /// Allocated canonical bytes differ from LOAD bytes plus the accounted pool.
    Accounting,
    Memory(nw_memory::Error),
    Allocation,
}

/// Cleanup outcomes. `None` fields succeeded. A storage failure is not proof
/// that OS resources were released.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CleanupError {
    /// The pool was busy, still shared, or failed to release its regions.
    pub pool: Option<tls::Error>,
    pub storage: Option<CleanupFailure>,
}

/// Why the session's coordinator or dispatcher could not be prepared.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionError {
    Coordinator(crate::Error),
    Dispatch(DispatchError),
}

/// A refused admission: the primary cause and, separately, any failure of the
/// ordered cleanup that closed everything admission had built.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdmissionError {
    pub cause: Error,
    pub cleanup: Option<CleanupError>,
}

/// One relocation target inside a parameter envelope. Every admitted
/// relocation writes one 64-bit word.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RelocatedField {
    /// Byte offset from the envelope start; at least 24.
    pub offset: u32,
    /// The raw relocation type.
    pub kind: u32,
}

/// A relocated process or module parameter envelope in canonical storage.
/// Only the raw prefix and the relocated-field list are typed; every other
/// byte stays opaque. Prefix values and protection are those observed at
/// admission. A clone stays bound to the issuing owner.
#[derive(Clone)]
pub struct ParameterRange {
    owner: u64,
    module: usize,
    kind: Kind,
    range: ByteRange,
    mapping: Mapping,
    backing: BackingId,
    backing_offset: usize,
    protection: Protection,
    prefix: [u8; PREFIX_BYTES],
    fields: Box<[RelocatedField]>,
}
impl ParameterRange {
    /// The supplied module's position in the plan.
    pub fn module(&self) -> usize {
        self.module
    }
    pub fn kind(&self) -> Kind {
        self.kind
    }
    /// Biased, relocated guest range: `[bias + address, + size)`.
    pub fn range(&self) -> ByteRange {
        self.range
    }
    /// The final view holding the whole envelope.
    pub fn mapping(&self) -> Mapping {
        self.mapping
    }
    /// The canonical backing and the envelope's offset inside it.
    pub fn backing(&self) -> (BackingId, usize) {
        (self.backing, self.backing_offset)
    }
    /// The containing view's actual protection at admission.
    pub fn protection(&self) -> Protection {
        self.protection
    }
    pub fn size(&self) -> u64 {
        self.range.len()
    }
    pub fn raw_magic(&self) -> u32 {
        u32::from_le_bytes([
            self.prefix[8],
            self.prefix[9],
            self.prefix[10],
            self.prefix[11],
        ])
    }
    pub fn raw_revision(&self) -> u32 {
        u32::from_le_bytes([
            self.prefix[12],
            self.prefix[13],
            self.prefix[14],
            self.prefix[15],
        ])
    }
    pub fn raw_sdk_version(&self) -> u64 {
        let mut word = [0; 8];
        word.copy_from_slice(&self.prefix[16..24]);
        u64::from_le_bytes(word)
    }
    /// Relocation targets inside the envelope, by increasing offset.
    pub fn relocated_fields(&self) -> &[RelocatedField] {
        &self.fields
    }
}
impl fmt::Debug for ParameterRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParameterRange")
            .field("kind", &self.kind)
            .field("relocated_fields", &self.fields.len())
            .finish_non_exhaustive()
    }
}

static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);

/// One admitted process. Field order is release order for an implicit drop:
/// leases and the coordinator before the pool, and storage last.
///
/// Admission builds everything except the session's CPU epoch. Before
/// [`Self::dispatcher`] starts it, the caller may plan the lifecycle
/// ([`Self::lifecycle`]) and read storage directly; afterwards the coordinator's
/// epoch owns every frozen mapping and reads go through it ([`Self::read`]).
pub struct StartupOwner<'a> {
    machine: Machine,
    coordinator: Option<Coordinator<CheckedCanonicalPort>>,
    pool: Arc<Mutex<ThreadPool>>,
    services: Box<[Service]>,
    /// Deferred-stop function entries admitted as trap imports after the
    /// services (docs/BOUNDED_STARTUP.md); 0 without that policy.
    deferred_imports: usize,
    parameters: Vec<ParameterRange>,
    entry: GuestVa,
    accounting: Accounting,
    generation: u64,
    started: bool,
    image: LinkedImage<'a>,
}
impl fmt::Debug for StartupOwner<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StartupOwner")
            .field("accounting", &self.accounting)
            .finish_non_exhaustive()
    }
}

fn charge(total: &mut usize, amount: usize, cap: usize) -> Result<(), Error> {
    *total = total
        .checked_add(amount)
        .filter(|n| *n <= cap)
        .ok_or(Error::Workspace)?;
    Ok(())
}
fn reserve<T>(count: usize) -> Result<Vec<T>, Error> {
    let mut v = Vec::new();
    v.try_reserve_exact(count).map_err(|_| Error::Allocation)?;
    Ok(v)
}

/// Admitted code: the Machine, its import services, the main entry and the
/// admitted range count and bytes.
struct Code {
    machine: Machine,
    services: Box<[Service]>,
    deferred_imports: usize,
    entry: GuestVa,
    ranges: usize,
    bytes: u64,
}

/// An admitted pool and its accounted bytes.
struct Pool {
    pool: ThreadPool,
    stack_bytes: u64,
    tls_bytes: u64,
    /// Capacity left in the image's `Memory` after the pool.
    headroom_bytes: usize,
}

/// A pool refusal with whatever must still be released: a built pool, or a
/// failed construction's own cleanup failure.
struct PoolRefusal {
    cause: Error,
    /// Boxed: a pool is large and refusals are rare.
    pool: Option<Box<ThreadPool>>,
    cleanup: Option<tls::Error>,
}
impl PoolRefusal {
    fn with(cause: Error, pool: ThreadPool) -> Self {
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
struct View {
    module: usize,
    flags: u32,
    mapping: Mapping,
    backing: BackingId,
    backing_offset: usize,
    /// End of the view's LOAD initialized prefix.
    initialized_end: u64,
    /// Whether this view is its whole LOAD (no RELRO split).
    whole: bool,
}
impl View {
    fn code(&self) -> Option<ByteRange> {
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
fn views<'i>(image: &'i LinkedImage<'_>) -> impl Iterator<Item = Result<View, Error>> + 'i {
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

impl<'a> StartupOwner<'a> {
    /// Admits a linked diagnostic image under an explicit profile. On refusal
    /// everything built so far is released, the image is closed, and the
    /// primary cause and any cleanup failure are reported separately.
    pub fn admit(mut image: LinkedImage<'a>, profile: Profile) -> Result<Self, AdmissionError> {
        let Some(plan) = image.tls_resolver_mut().take_plan() else {
            return Err(Self::abandon(Error::Tls, None, None, image));
        };
        let generation = match NEXT_OWNER
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        {
            Ok(generation) => generation,
            Err(_) => return Err(Self::abandon(Error::Allocation, None, None, image)),
        };
        let mut workspace = 0;
        let built = (|| {
            let code = Self::admit_code(&image, profile, &mut workspace)?;
            let parameters =
                Self::admit_parameters(&image, generation, profile.workspace, &mut workspace)?;
            Ok((code, parameters))
        })();
        let (
            Code {
                machine,
                services,
                deferred_imports,
                entry,
                ranges: code_ranges,
                bytes: code_bytes,
            },
            parameters,
        ) = match built {
            Ok(parts) => parts,
            Err(cause) => return Err(Self::abandon(cause, None, None, image)),
        };
        let Pool {
            pool,
            stack_bytes,
            tls_bytes,
            headroom_bytes,
        } = match Self::admit_pool(&image, plan, profile, &mut workspace) {
            Ok(pool) => pool,
            Err(refusal) => {
                drop(machine);
                let pool = refusal.pool.map(|pool| Arc::new(Mutex::new(*pool)));
                let mut error = Self::abandon(refusal.cause, None, pool, image);
                if let Some(failure) = refusal.cleanup {
                    let cleanup = error.cleanup.get_or_insert_default();
                    cleanup.pool = cleanup.pool.or(Some(failure));
                }
                return Err(error);
            }
        };
        let pool = Arc::new(Mutex::new(pool));
        Ok(Self {
            machine,
            coordinator: None,
            pool,
            services,
            deferred_imports,
            parameters,
            entry,
            accounting: Accounting {
                code_ranges,
                code_bytes,
                stack_bytes,
                tls_bytes,
                workspace_bytes: workspace,
                headroom_bytes,
            },
            generation,
            started: false,
            image,
        })
    }

    /// Executable extents from final views, the bound service imports and the
    /// Machine. Counts and limits are checked before any allocation.
    fn admit_code(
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
        let deferred: Vec<GuestVa> = match image.deferred_range() {
            None => Vec::new(),
            Some(range) => {
                let callable = |row: usize| {
                    image
                        .row_symbol(row)
                        .map(|(m, s)| image.plan().modules()[m].metadata().symbols()[s].kind)
                        .is_some_and(|kind| matches!(kind, 0 | 2))
                };
                let count = image
                    .deferred_rows()
                    .iter()
                    .filter(|&&row| callable(row))
                    .count();
                if bound.saturating_add(count) > crate::machine::MAX_CODE_RANGES {
                    return Err(Error::Imports);
                }
                charge(
                    workspace,
                    count * (2 * size_of::<(GuestVa, ImportId)>()),
                    profile.workspace,
                )?;
                let mut entries = reserve(count)?;
                for (k, &row) in image.deferred_rows().iter().enumerate() {
                    if callable(row) {
                        entries.push(GuestVa(
                            range.start().0
                                + k as u64 * nw_loader::container::binding::DEFERRED_STRIDE,
                        ));
                    }
                }
                entries
            }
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

    /// Typed parameter ranges, after relocation and sealing. Two O(R) scans
    /// per envelope for R relocation records of its module, plus O(V) view
    /// lookups. At most one envelope of each kind per module.
    fn admit_parameters(
        image: &LinkedImage<'_>,
        owner: u64,
        cap: usize,
        workspace: &mut usize,
    ) -> Result<Vec<ParameterRange>, Error> {
        let plan = image.plan();
        let total = plan
            .modules()
            .iter()
            .flat_map(|m| m.layout().descriptors())
            .filter(|d| matches!(d.kind, PROCESS_PARAMETERS | MODULE_PARAMETERS))
            .count();
        charge(workspace, total * size_of::<ParameterRange>(), cap)?;
        let mut out: Vec<ParameterRange> = reserve(total)?;
        let refuse = |e| Err(Error::Parameters(e));
        for (m, module) in plan.modules().iter().enumerate() {
            let bias = module.layout().placement().bias;
            for d in module.layout().descriptors() {
                let kind = match d.kind {
                    PROCESS_PARAMETERS => Kind::Process,
                    MODULE_PARAMETERS => Kind::Module,
                    _ => continue,
                };
                if kind == Kind::Process && module.layout().placement().role != Role::Main {
                    return refuse(ParameterError::CompanionProcess);
                }
                if out.iter().any(|p| p.module == m && p.kind == kind) {
                    return refuse(ParameterError::Duplicate);
                }
                let Some(start) = d
                    .memory
                    .as_ref()
                    .filter(|r| r.start < r.end)
                    .map(|r| r.start)
                else {
                    return refuse(ParameterError::Extent);
                };
                let mut prefix = [0; PREFIX_BYTES];
                image
                    .memory()
                    .read_exact(GuestVa(start), &mut prefix[..8])
                    .map_err(|_| Error::Parameters(ParameterError::Unreadable))?;
                let size = u64::from_le_bytes([
                    prefix[0], prefix[1], prefix[2], prefix[3], prefix[4], prefix[5], prefix[6],
                    prefix[7],
                ]);
                if size < PREFIX_BYTES as u64
                    || size > MAX_PARAMETER_BYTES as u64
                    || size > d.declared_memory_bytes
                {
                    return refuse(ParameterError::Extent);
                }
                // Bounded by the 64 KiB cap and a sub-2^47 placement.
                let end = start + size;
                let Some(view) = views(image).filter_map(Result::ok).find(|v| {
                    let r = v.mapping.range();
                    v.module == m
                        && r.start().0 <= start
                        && end <= r.start().0 + r.len()
                        && end <= v.initialized_end
                }) else {
                    return refuse(ParameterError::Extent);
                };
                image
                    .memory()
                    .read_exact(GuestVa(start + 8), &mut prefix[8..])
                    .map_err(|_| Error::Parameters(ParameterError::Unreadable))?;
                let relocations = module.metadata().relocations();
                let count =
                    relocated_fields(relocations, bias, start, end).map_err(Error::Parameters)?;
                charge(workspace, count * size_of::<RelocatedField>(), cap)?;
                let mut fields = reserve(count)?;
                fields.extend(inside(relocations, bias, start, end).map(|(target, kind)| {
                    RelocatedField {
                        offset: (target - start) as u32,
                        kind,
                    }
                }));
                fields.sort_unstable_by_key(|f| f.offset);
                out.push(ParameterRange {
                    owner,
                    module: m,
                    kind,
                    range: ByteRange::new(GuestVa(start), size).map_err(Error::Memory)?,
                    mapping: view.mapping,
                    backing: view.backing,
                    backing_offset: view.backing_offset
                        + (start - view.mapping.range().start().0) as usize,
                    protection: image
                        .memory()
                        .protection(view.mapping)
                        .map_err(Error::Memory)?,
                    prefix,
                    fields: fields.into_boxed_slice(),
                });
            }
        }
        Ok(out)
    }

    /// The pool, from the exact moved plan and the adapter's relocated
    /// templates, inside one reservation and the image's headroom.
    fn admit_pool(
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
        // The pool's shared block image plus the ordered template list.
        charge(
            workspace,
            (footprint.tls_bytes / profile.pool.slots as u64) as usize
                + plan.len() * size_of::<&[u8]>(),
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
        let ordered: Vec<&[u8]> = ordered
            .into_iter()
            .collect::<Option<_>>()
            .ok_or(Error::Tls)?;
        let pool = match ThreadPool::new(image.memory(), plan, &ordered, profile.pool) {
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

    /// Ordered release after a refusal: leases, then the pool, then storage.
    fn abandon(
        cause: Error,
        machine: Option<Machine>,
        pool: Option<Arc<Mutex<ThreadPool>>>,
        image: LinkedImage<'_>,
    ) -> AdmissionError {
        drop(machine);
        let cleanup = release(pool, image);
        AdmissionError {
            cause,
            cleanup: (cleanup != CleanupError::default()).then_some(cleanup),
        }
    }

    /// The main module's admitted entry.
    pub fn entry(&self) -> GuestVa {
        self.entry
    }
    /// Whether `target` is in admitted code and not an import slot. Use it as
    /// a lifecycle's call-admission predicate.
    pub fn admits(&self, target: GuestVa) -> bool {
        self.machine.check_entry(target).is_ok()
    }
    pub fn machine(&self) -> &Machine {
        &self.machine
    }
    pub fn pool(&self) -> &Arc<Mutex<ThreadPool>> {
        &self.pool
    }
    /// The session's coordinator, once [`Self::dispatcher`] started it.
    pub fn coordinator(&self) -> Option<&Coordinator<CheckedCanonicalPort>> {
        self.coordinator.as_ref()
    }
    /// Read access to the retained image: plan, bindings, catalog, storage.
    pub fn image(&self) -> &LinkedImage<'a> {
        &self.image
    }
    /// The retained canonical storage. Code views stay pinned read-only by
    /// the Machine's leases; other mapping edits are the caller's
    /// responsibility and are not re-admitted.
    pub fn memory(&self) -> &Memory {
        self.image.memory()
    }
    /// Plans the lifecycle over this owner's storage, admitting only call
    /// targets in admitted code. Must run before [`Self::dispatcher`]: init
    /// array reads are plain storage copies, which the started epoch refuses
    /// with `Busy`. Costs are those of [`Lifecycle::with_ownership`].
    pub fn lifecycle(
        &self,
        modules: &[InitModule<'_>],
        caps: InitCaps,
        ownership: Ownership<'_>,
    ) -> Result<Lifecycle, init::Error> {
        Lifecycle::with_ownership(modules, self.memory(), caps, ownership, |t| self.admits(t))
    }
    pub fn accounting(&self) -> Accounting {
        self.accounting
    }
    /// The TLS identity relocation used for a supplied module; valid for the
    /// pool's plan, which is the same plan.
    pub fn tls_module_id(&self, module: usize) -> Option<TlsModuleId> {
        self.image.tls_resolver().module_id(module)
    }
    /// The bound service of each import ID, in service-entry order.
    pub fn services(&self) -> &[Service] {
        &self.services
    }
    /// Deferred-stop function entries admitted as trap imports; their import
    /// IDs follow the services'. 0 unless the image used that policy.
    pub fn deferred_imports(&self) -> usize {
        self.deferred_imports
    }
    /// Every admitted parameter envelope, in module and declaration order.
    pub fn parameters(&self) -> &[ParameterRange] {
        &self.parameters
    }
    /// The main module's process envelope, if it declares one.
    pub fn process_parameters(&self) -> Option<&ParameterRange> {
        self.parameters.iter().find(|p| p.kind == Kind::Process)
    }
    /// Reads live canonical bytes of an envelope issued by this owner.
    pub fn read_parameter(
        &self,
        parameter: &ParameterRange,
        offset: u64,
        out: &mut [u8],
    ) -> Result<(), crate::Error> {
        if parameter.owner != self.generation {
            return Err(crate::Error::StaleCapability);
        }
        if offset
            .checked_add(out.len() as u64)
            .is_none_or(|end| end > parameter.size())
        {
            return Err(crate::Error::Range);
        }
        self.read(GuestVa(parameter.range.start().0 + offset), out)
    }
    /// A canonical read. Before the session epoch it is a plain storage copy.
    /// Once [`Self::dispatcher`] started the coordinator, whose CPU epoch owns
    /// every frozen mapping, it enters and leaves one checked participant; it
    /// then fails after a session has closed the coordinator. O(log M) plus
    /// the copy.
    pub fn read(&self, address: GuestVa, out: &mut [u8]) -> Result<(), crate::Error> {
        let Some(coordinator) = &self.coordinator else {
            return Ok(self.memory().read_exact(address, out)?);
        };
        let mut participant = coordinator.enter()?;
        let result = participant.read(address, out);
        participant.exit();
        result
    }

    /// A dispatcher whose import IDs are exactly this owner's bound service
    /// entries, woken by this owner's coordinator. The first call starts the
    /// checked-translated coordinator over the retained storage, which
    /// freezes the mapping table for the session. O(I) for I imports plus the
    /// coordinator's O(M) snapshot.
    pub fn dispatcher(
        &mut self,
        files: Services,
        clock: GuestClock,
        limits: waits::Limits,
        reads: ReadLimits,
    ) -> Result<Dispatcher, SessionError> {
        if self.coordinator.is_none() {
            self.coordinator = Some(
                Coordinator::start(
                    CheckedCanonicalPort::new(self.memory().clone()),
                    AddressMode::CheckedTranslated,
                )
                .map_err(SessionError::Coordinator)?,
            );
        }
        let Some(coordinator) = &self.coordinator else {
            unreachable!("started above")
        };
        Dispatcher::linked(
            self.generation,
            &self.services,
            self.deferred_imports,
            files,
            clock,
            limits,
            ReadPath {
                limits: reads,
                notifier: coordinator.notifier(),
            },
        )
        .map_err(SessionError::Dispatch)
    }

    fn begin(
        &mut self,
        dispatcher: &Dispatcher,
        entry: &EntryRequest<'_>,
    ) -> Result<(), crate::Error> {
        if self.started {
            return Err(crate::Error::OutOfOrder);
        }
        if entry.target != self.entry {
            return Err(crate::Error::UnsupportedProfile);
        }
        let coordinator = self.coordinator.as_ref().ok_or(crate::Error::OutOfOrder)?;
        // Built by this owner (its import table is this owner's service list)
        // and bound to this owner's coordinator.
        if dispatcher.startup_owner() != self.generation {
            return Err(crate::Error::StaleCapability);
        }
        dispatcher.check_start(coordinator)?;
        self.started = true;
        Ok(())
    }

    /// Runs the main entry once, on the owned Machine, pool and coordinator.
    /// The request must target [`Self::entry`] and the dispatcher must come
    /// from [`Self::dispatcher`]. A second run is `OutOfOrder`.
    pub fn run(
        &mut self,
        dispatcher: Dispatcher,
        entry: &EntryRequest<'_>,
        limits: RunLimits,
    ) -> Result<Summary, StartupFailure> {
        self.begin(&dispatcher, entry)?;
        let Some(coordinator) = &self.coordinator else {
            unreachable!("begin checked the coordinator")
        };
        run_machine_session_reported(
            &self.machine,
            coordinator,
            dispatcher,
            &self.pool,
            entry,
            limits,
        )
    }

    /// As [`Self::run`], after the lifecycle's loader-owned initializers on the
    /// same retained thread.
    pub fn run_initialized(
        &mut self,
        dispatcher: Dispatcher,
        startup: InitializedEntry<'_>,
        limits: RunLimits,
    ) -> Result<Summary, StartupFailure> {
        self.begin(&dispatcher, &startup.entry)?;
        let Some(coordinator) = &self.coordinator else {
            unreachable!("begin checked the coordinator")
        };
        run_initialized_machine_session_reported(
            &self.machine,
            coordinator,
            dispatcher,
            &self.pool,
            startup,
            limits,
        )
    }

    /// Releases the Machine's leases, the coordinator and the pool, then
    /// closes private storage. Every step runs; failures are reported apart.
    pub fn close(self) -> Result<(), CleanupError> {
        let Self {
            machine,
            coordinator,
            pool,
            image,
            ..
        } = self;
        drop(machine);
        drop(coordinator);
        let cleanup = release(Some(pool), image);
        if cleanup == CleanupError::default() {
            Ok(())
        } else {
            Err(cleanup)
        }
    }
}

/// Relocation records whose 64-bit word overlaps `[start, end)`, as biased
/// targets. Relocation targets are in module coordinates; every admitted
/// relocation writes one 64-bit word.
fn inside(
    relocations: &[Relocation],
    bias: u64,
    start: u64,
    end: u64,
) -> impl Iterator<Item = (u64, u32)> + '_ {
    relocations.iter().filter_map(move |r| {
        let target = bias.checked_add(r.target)?;
        (r.kind != 0 && target < end && target.saturating_add(8) > start)
            .then_some((target, r.kind))
    })
}

/// Counts the relocated fields of an envelope, refusing a relocation that
/// overlaps its typed prefix or straddles its end. O(R).
fn relocated_fields(
    relocations: &[Relocation],
    bias: u64,
    start: u64,
    end: u64,
) -> Result<usize, ParameterError> {
    let mut count = 0;
    for (target, _) in inside(relocations, bias, start, end) {
        if target < start + PREFIX_BYTES as u64 {
            return Err(ParameterError::RelocatedPrefix);
        }
        if target + 8 > end {
            return Err(ParameterError::Straddle);
        }
        count += 1;
    }
    Ok(count)
}

/// The admission rules a declared layout can be checked against before
/// linking. `startup-check` reports it when the real inputs cannot link yet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreviewGate {
    /// Executable LOADs and parameter envelopes satisfy the preview rules.
    WithinProfile,
    /// Executable LOADs or bytes above [`CodeLimits`].
    CodeLimit,
    /// A RELRO interval would split an executable LOAD (admission `SplitCode`).
    SplitCode,
    Parameters(ParameterError),
}

/// A projection of admission over the plan and raw (pre-relocation) parameter
/// envelopes. It is not admission: final views, live permissions, relocated
/// values, catalog tokens, pool placement and capacity need a linked image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Preview {
    /// Executable LOADs with initialized bytes. Admission requires one final
    /// view per executable LOAD, so this equals its code range count unless
    /// the gate is `SplitCode`.
    pub code_ranges: usize,
    pub code_bytes: u64,
    /// The main module's process envelope size; 0 if absent or refused.
    pub process_parameter_bytes: u64,
    /// Relocation records inside it; 0 if absent or refused.
    pub relocated_parameter_fields: usize,
    pub gate: PreviewGate,
}

/// Projects admission onto a plan. `parameters[m]` is module `m`'s raw
/// inspection (`ProgramPayloads::inspect_parameters`) from the same input.
/// The first refusal in admission order (code, then parameters) is the gate.
/// O(S + P·R) for S LOADs, P envelopes and R relocations of their modules.
pub fn preview(
    plan: &SparseProcessPlan<'_>,
    parameters: &[Result<Parameters, parameters::Error>],
    limits: CodeLimits,
) -> Preview {
    let limits = CodeLimits {
        ranges: limits.ranges.min(CodeLimits::DEFAULT.ranges),
        bytes: limits.bytes.min(CodeLimits::DEFAULT.bytes),
    };
    let mut out = Preview {
        code_ranges: 0,
        code_bytes: 0,
        process_parameter_bytes: 0,
        relocated_parameter_fields: 0,
        gate: PreviewGate::WithinProfile,
    };
    let initialized = |s: &Segment| {
        let file = s.file_range();
        (file.end - file.start).min(s.range().len())
    };
    let mut split = false;
    for module in plan.modules() {
        let relro = relro_intervals(module.layout());
        for segment in module.layout().segments() {
            if segment.declared_flags() & EXECUTE == 0 {
                continue;
            }
            let (start, end) = (
                segment.range().start().0,
                segment.range().start().0 + segment.range().len(),
            );
            // The linker splits a LOAD at every merged RELRO boundary inside it.
            split |= relro
                .iter()
                .any(|r| r.start < end && start < r.end && (start < r.start || r.end < end));
            let bytes = initialized(segment);
            if bytes != 0 {
                out.code_ranges += 1;
                out.code_bytes = out.code_bytes.saturating_add(bytes);
            }
        }
    }
    if split {
        out.gate = PreviewGate::SplitCode;
        return out;
    }
    if out.code_ranges > limits.ranges || out.code_bytes > limits.bytes {
        out.gate = PreviewGate::CodeLimit;
        return out;
    }
    let (mut bytes, mut fields) = (0, 0);
    for (m, module) in plan.modules().iter().enumerate() {
        let layout = module.layout();
        let bias = layout.placement().bias;
        let refused = |e| PreviewGate::Parameters(e);
        let records = match parameters.get(m) {
            Some(Ok(records)) => records.records(),
            Some(Err(parameters::Error::Duplicate)) => {
                out.gate = refused(ParameterError::Duplicate);
                return out;
            }
            Some(Err(parameters::Error::Source(_))) | None => {
                out.gate = refused(ParameterError::Unreadable);
                return out;
            }
            Some(Err(_)) => {
                out.gate = refused(ParameterError::Extent);
                return out;
            }
        };
        for record in records {
            let main = layout.placement().role == Role::Main;
            if record.kind() == Kind::Process && !main {
                out.gate = refused(ParameterError::CompanionProcess);
                return out;
            }
            let file = record.file_range();
            let size = file.end - file.start;
            let start = bias.saturating_add(record.address());
            let end = start.saturating_add(size);
            let held = layout.segments().iter().any(|s| {
                let first = s.range().start().0;
                first <= start && end <= first + initialized(s)
            });
            if !held {
                out.gate = refused(ParameterError::Extent);
                return out;
            }
            match relocated_fields(module.metadata().relocations(), bias, start, end) {
                Ok(count) if record.kind() == Kind::Process => (bytes, fields) = (size, count),
                Ok(_) => {}
                Err(e) => {
                    out.gate = refused(e);
                    return out;
                }
            }
        }
    }
    out.process_parameter_bytes = bytes;
    out.relocated_parameter_fields = fields;
    out
}

/// A module's RELRO descriptor ranges, sorted and merged as the linker merges
/// them before partitioning LOADs. O(D log D) for D descriptors.
fn relro_intervals(layout: &SparseModulePlan<'_>) -> Vec<std::ops::Range<u64>> {
    let mut intervals: Vec<_> = layout
        .descriptors()
        .iter()
        .filter(|d| d.kind == RELRO)
        .filter_map(|d| d.memory.clone())
        .filter(|r| r.start < r.end)
        .collect();
    intervals.sort_unstable_by_key(|r| r.start);
    let mut merged: Vec<std::ops::Range<u64>> = Vec::with_capacity(intervals.len());
    for r in intervals {
        match merged.last_mut() {
            Some(last) if last.end >= r.start => last.end = last.end.max(r.end),
            _ => merged.push(r),
        }
    }
    merged
}

/// Closes the pool if this is its last owner, then the image. A pool still
/// shared elsewhere keeps a `Memory` clone, so storage closing then reports an
/// indeterminate outstanding owner.
fn release(pool: Option<Arc<Mutex<ThreadPool>>>, image: LinkedImage<'_>) -> CleanupError {
    let mut cleanup = CleanupError::default();
    if let Some(pool) = pool {
        match Arc::try_unwrap(pool) {
            Ok(pool) => match pool.into_inner() {
                Ok(mut pool) => cleanup.pool = pool.close().err(),
                Err(_) => cleanup.pool = Some(tls::Error::Busy),
            },
            Err(_) => cleanup.pool = Some(tls::Error::Busy),
        }
    }
    cleanup.storage = image.close().err();
    cleanup
}

#[cfg(test)]
mod tests;
