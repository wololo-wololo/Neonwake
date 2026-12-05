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
mod admit;
mod parameters;
mod preview;
#[cfg(test)]
mod tests;

use self::admit::{Code, Pool};
pub use self::parameters::{ParameterError, ParameterRange, RelocatedField};
pub use self::preview::{Preview, PreviewGate, preview};

use crate::{
    coordinator::{AddressMode, CheckedCanonicalPort, Coordinator},
    init::{self, InitCaps, InitModule, Lifecycle, Ownership},
    linking::StaticTls,
    machine::{MAX_CODE_RANGES, Machine, Summary},
    services::{
        DispatchError, Dispatcher, InitializedEntry, ReadLimits, ReadPath, RunLimits, Service,
        StartupFailure, catalog::Catalog, run_initialized_machine_session_reported,
        run_machine_session_reported, validate_run_request, waits,
    },
    tls::{self, EntryRequest, PoolConfig, ThreadPool, TlsModuleId},
};
use nw_kernel::{GuestClock, Services};
use nw_loader::container::{parameters::Kind, sparse::linked::DiagnosticLinkedImage};
use nw_memory::{CleanupFailure, GuestVa, Memory};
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
    /// Pool-added canonical bytes diverge from accounted `pool_bytes` beyond prior headroom allocations.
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
    cpu_topology: Option<crate::coordinator::CpuTopology>,
    pool: Arc<Mutex<ThreadPool>>,
    services: Box<[Service]>,
    /// Deferred-stop function entries admitted as trap imports after the
    /// services (docs/BOUNDED_STARTUP.md); 0 without that policy.
    deferred_imports: usize,
    heap_trace: Option<nw_memory::Mapping>,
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

pub(super) fn charge(total: &mut usize, amount: usize, cap: usize) -> Result<(), Error> {
    *total = total
        .checked_add(amount)
        .filter(|n| *n <= cap)
        .ok_or(Error::Workspace)?;
    Ok(())
}
pub(super) fn reserve<T>(count: usize) -> Result<Vec<T>, Error> {
    let mut v = Vec::new();
    v.try_reserve_exact(count).map_err(|_| Error::Allocation)?;
    Ok(v)
}

impl<'a> StartupOwner<'a> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub fn native_counts(&self) -> [u64; 2] {
        self.machine.native_counts()
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub fn enable_native(
        &mut self,
        config: crate::machine::NativeConfig,
    ) -> Result<(), crate::Error> {
        self.machine.enable_native(config)
    }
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
            let code = admit::admit_code(&image, profile, &mut workspace)?;
            let parameters = parameters::admit_parameters(
                &image,
                generation,
                profile.workspace,
                &mut workspace,
            )?;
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
        } = match admit::admit_pool(&image, plan, profile, &mut workspace) {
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
            cpu_topology: None,
            pool,
            services,
            deferred_imports,
            heap_trace: None,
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
    /// Creates heap-trace state in one exact link-time page reservation before
    /// starting a coordinator. The private image owns and closes this storage.
    /// One zeroed mask and 64 state slots are shared by all callers. No guest
    /// allocator or trace callback is replaced. O(M) mapping validation.
    pub fn prepare_heap_trace(&mut self, base: GuestVa) -> Result<(), crate::Error> {
        const PAGE: usize = nw_loader::container::sparse::LAYOUT_PAGE as usize;
        if self.coordinator.is_some() || self.heap_trace.is_some() {
            return Err(crate::Error::OutOfOrder);
        }
        let range = nw_memory::ByteRange::new(base, PAGE as u64)?;
        if !base.0.is_multiple_of(PAGE as u64)
            || !self
                .image
                .service_layout()
                .reserved_regions()
                .contains(&range)
        {
            return Err(crate::Error::Range);
        }
        if self.accounting.headroom_bytes < PAGE {
            return Err(crate::Error::Limit);
        }
        let memory = self.memory();
        let backing = memory.allocate(PAGE)?;
        let mapping = match memory.map(range, backing, 0, nw_memory::Protection::ReadWrite) {
            Ok(mapping) => mapping,
            Err(error) => {
                memory.free(backing)?;
                return Err(error.into());
            }
        };
        self.heap_trace = Some(mapping);
        self.accounting.headroom_bytes -= PAGE;
        Ok(())
    }

    /// The main module's process envelope, if it declares one.
    pub fn process_parameters(&self) -> Option<&ParameterRange> {
        self.parameters.iter().find(|p| p.kind() == Kind::Process)
    }
    /// Reads live canonical bytes of an envelope issued by this owner.
    pub fn read_parameter(
        &self,
        parameter: &ParameterRange,
        offset: u64,
        out: &mut [u8],
    ) -> Result<(), crate::Error> {
        if parameter.owner() != self.generation {
            return Err(crate::Error::StaleCapability);
        }
        if offset
            .checked_add(out.len() as u64)
            .is_none_or(|end| end > parameter.size())
        {
            return Err(crate::Error::Range);
        }
        let address = GuestVa(parameter.range().start().0 + offset);
        let Some(coordinator) = &self.coordinator else {
            // The mapping read lease excludes replacements through all aliases.
            let lease = self
                .memory()
                .try_lease_read(parameter.mapping())
                .map_err(mapping_error)?;
            return Ok(lease.read(address, out)?);
        };
        let mut participant = coordinator.enter()?;
        // Mapping edits require quiescence. This participant remains admitted
        // through the generation check and the read in the same CPU epoch.
        let result = self
            .memory()
            .protection(parameter.mapping())
            .map_err(mapping_error)
            .and_then(|_| participant.read(address, out));
        participant.exit();
        result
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

    /// Select once before creating the dispatcher. No implicit host topology.
    pub fn set_cpu_topology(
        &mut self,
        topology: crate::coordinator::CpuTopology,
    ) -> Result<(), crate::Error> {
        if self.coordinator.is_some() || self.cpu_topology.is_some() {
            return Err(crate::Error::OutOfOrder);
        }
        self.cpu_topology = Some(topology);
        Ok(())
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
        let coordinator = match &self.coordinator {
            Some(coordinator) => coordinator,
            None => self.coordinator.insert(
                match self.cpu_topology {
                    Some(topology) => Coordinator::start_with_cpus(
                        CheckedCanonicalPort::new(self.memory().clone()),
                        AddressMode::CheckedTranslated,
                        topology,
                    ),
                    None => Coordinator::start(
                        CheckedCanonicalPort::new(self.memory().clone()),
                        AddressMode::CheckedTranslated,
                    ),
                }
                .map_err(SessionError::Coordinator)?,
            ),
        };
        let dispatcher = Dispatcher::linked(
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
        .map_err(SessionError::Dispatch)?;
        Ok(dispatcher
            .with_process_parameters(self.memory().clone(), self.process_parameters())
            .with_heap_trace(self.memory().clone(), self.heap_trace))
    }

    fn begin(
        &mut self,
        dispatcher: &Dispatcher,
        entry: &EntryRequest<'_>,
        limits: RunLimits,
    ) -> Result<(), crate::Error> {
        if self.started {
            return Err(crate::Error::OutOfOrder);
        }
        if entry.target != self.entry {
            return Err(crate::Error::UnsupportedProfile);
        }
        validate_run_request(entry, limits)?;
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
        self.begin(&dispatcher, entry, limits)?;
        let Some(coordinator) = &self.coordinator else {
            return Err(crate::Error::OutOfOrder.into());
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
        let entry = startup.request(&self.machine)?;
        self.begin(&dispatcher, &entry, limits)?;
        let Some(coordinator) = &self.coordinator else {
            return Err(crate::Error::OutOfOrder.into());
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

/// A capability's mapping lookup: a replaced or unmapped view is a stale
/// capability; every other memory error keeps its own meaning.
pub(crate) fn mapping_error(error: nw_memory::Error) -> crate::Error {
    match error {
        nw_memory::Error::StaleMapping => crate::Error::StaleCapability,
        error => error.into(),
    }
}
