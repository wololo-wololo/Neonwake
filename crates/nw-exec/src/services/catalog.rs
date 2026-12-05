//! Immutable implemented catalog for non-executing linking. No reader threads,
//! filesystem IO, dispatcher or guest calls are created by this validation.
use super::{
    DispatchError, Provider, ProviderKey, Registry, Service, Status, dispatch::catalog_handlers,
};
use nw_loader::container::{
    linkage::{
        Declaration, DeclarationKind, Definition, Identity, LinkageReport, NamespaceFamily, Outcome,
    },
    sparse::linked::services::{Error, Resolver},
};
use std::sync::atomic::{AtomicU64, Ordering};
mod objects;
pub use objects::{DataObject, GUARD_BYTES, MAX_ARGV0, ObjectValues};
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// A separate, explicit declaration of diagnostic console module coverage. No
/// single service import implies this, and it never covers an ELF `DT_NEEDED`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Coverage {
    pub module: &'static [u8],
    pub version: u16,
}
/// Explicit ELF `DT_NEEDED` coverage: one exact SONAME byte string standing for
/// the listed console module coverages. The association is checked for
/// consistency (every listed coverage is declared); it is never inferred from
/// names, suffixes, filenames or symbols, and it never covers a module import.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ElfCoverage<'a> {
    pub soname: &'static [u8],
    pub modules: &'a [Coverage],
}
/// One exact `DT_NEEDED` string satisfied by the supplied guest module that
/// exports `module`/`version` and declares no `DT_SONAME`. See `supplies`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GuestNeeded {
    pub soname: &'static [u8],
    pub module: &'static [u8],
    pub version: u16,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Token {
    generation: u64,
    slot: u32,
    /// Object declaration tokens and service tokens are distinct spaces.
    object: bool,
}
pub struct Catalog {
    registry: Registry,
    handlers: Box<[Option<Service>]>,
    coverage: Vec<Coverage>,
    /// Sorted, unique ELF coverage SONAMEs.
    elf: Vec<&'static [u8]>,
    /// Sorted by unique SONAME; the index names an entry of `guest_modules`.
    guest_needed: Vec<(&'static [u8], usize)>,
    /// Sorted, unique module identities that `guest_needed` refers to.
    guest_modules: Vec<(&'static [u8], u16)>,
    objects: objects::Objects,
    generation: u64,
    workspace: usize,
}
/// Per-report guest facts for `GuestNeeded` entries, one per distinct module
/// identity. They borrow the exact report and catalog that produced them, so
/// they cannot outlive either; `supplies` also refuses them for any other live
/// report (pointer identity) or any other catalog (generation).
///
/// ```compile_fail,E0597
/// use nw_exec::services::catalog::Catalog;
/// use nw_loader::container::{
///     linkage::LinkageReport,
///     sparse::{Role, linked::services::Resolver},
///     test_fixtures::{Spec, bytes, checked},
/// };
/// fn stale(catalog: &Catalog) {
///     let inputs = vec![bytes(&Spec::importer(), Role::Main)];
///     let facts = {
///         let plan = checked(&inputs);
///         let report = LinkageReport::new(&plan, Default::default()).unwrap();
///         catalog.check_guests(&report).unwrap()
///     };
///     drop(facts);
/// }
/// ```
pub struct GuestFacts<'r> {
    report: &'r LinkageReport<'r>,
    generation: u64,
    identities: Vec<Identified>,
}
#[derive(Clone, Copy, Default)]
struct Identified {
    /// The unique supplied exporter that exact module imports resolve to.
    exporter: usize,
    /// Importer modules whose own module import of this identity resolves
    /// exactly (one candidate) to that exporter. Cleared when it has a SONAME.
    importers: u64,
}
/// Bits available for importer module indexes; the sparse plan admits at most
/// 64 modules, and a larger index refuses instead of aliasing.
const MODULE_BITS: usize = 64;
/// The set of services one scope supplies: one bit per [`Service`]
/// discriminant. Services past `Mask::BITS` do not build (see `fits`);
/// widening this type is then the whole change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Mask([u128; 2]);
impl Mask {
    const BITS: u32 = 256;
    const EMPTY: Self = Self([0; 2]);
    const fn union(self, other: Self) -> Self {
        Self([self.0[0] | other.0[0], self.0[1] | other.0[1]])
    }
    #[cfg(test)]
    fn intersection(self, other: Self) -> Self {
        Self([self.0[0] & other.0[0], self.0[1] & other.0[1]])
    }
    #[cfg(test)]
    fn count_ones(self) -> u32 {
        self.0[0].count_ones() + self.0[1].count_ones()
    }
}
/// The abstract family of `service`, named by its leader: one of its own
/// members, by convention the first declared. A new family is one new arm
/// naming its own leader, so there is no family number to pick and two
/// branches adding families cannot collide (`fits` checks the leader).
pub(super) const fn family(service: Service) -> Service {
    use Service::*;
    match service {
        KernelSemaphoreCreate
        | KernelSemaphoreWait
        | KernelSemaphorePoll
        | KernelSemaphoreSignal
        | KernelSemaphoreDelete => KernelSemaphoreCreate,
        ProcessParameters => ProcessParameters,
        PosixMutexLock | PosixMutexUnlock => PosixMutexLock,
        HardwareEnhancedAvailable => HardwareEnhancedAvailable,
        PosixCondBroadcast => PosixCondBroadcast,
        KernelRwlockInit | KernelRwlockDestroy => KernelRwlockInit,
        KernelThreadAttrInit | KernelThreadAttrDestroy => KernelThreadAttrInit,
        KernelThreadAttrGet => KernelThreadAttrGet,
        KernelThreadAttrGetStack => KernelThreadAttrGetStack,
        KernelThreadAttrGetAffinity => KernelThreadAttrGetAffinity,
        HeapTraceInfo => HeapTraceInfo,
        ApplicationHeapSet => ApplicationHeapSet,
        SanitizerNewReplacements => SanitizerNewReplacements,
        SanitizerMallocReplacements => SanitizerMallocReplacements,
        FileOpen | FileClose | FileRead | FilePread | FileSeek | FileStat | PathStat => FileOpen,
        EventCreate | EventSignal | EventWait | EventClose => EventCreate,
        MutexCreate | MutexLock | MutexTrylock | MutexUnlock | MutexClose => MutexCreate,
        KernelMutexAttrInit
        | KernelMutexAttrDestroy
        | KernelMutexAttrSetType
        | KernelMutexAttrGetType => KernelMutexAttrInit,
        KernelMutexInit | KernelMutexDestroy | KernelMutexLock | KernelMutexTrylock
        | KernelMutexUnlock => KernelMutexInit,
        ThreadCreate | ThreadExit | ThreadJoin | ThreadDetach | KeyCreate | KeyDelete
        | KeySetValue | KeyGetValue | ErrnoLocation => ThreadCreate,
        // The current participant already owns its thread identity; querying it
        // needs no guest thread creation or key-management bindings.
        ThreadSelf => ThreadSelf,
        PosixClockGettime => PosixClockGettime,
        StaticTlsGetAddr => StaticTlsGetAddr,
        CxaExitRegister | CxaExitFinalize => CxaExitRegister,
        PosixOpen | PosixClose | PosixRead | PosixPread | PosixLseek => PosixOpen,
        ThreadExitHookSet | ModuleCleanupQueryHookSet | ModuleCleanupNoticeHookSet => {
            ThreadExitHookSet
        }
        // Each lifecycle service is its own family: a title may import any
        // one of them without the others (docs/MODULE_LIFECYCLE.md).
        SystemModuleLoad => SystemModuleLoad,
        SystemModuleUnload => SystemModuleUnload,
        ImageLoadStart => ImageLoadStart,
        ImageStopUnload => ImageStopUnload,
        UserInitialize | UserInitial | UserList => UserInitialize,
        InputInitialize | InputOpen | InputClose | InputRead | InputInformation => InputInitialize,
        SplashHide => SplashHide,
        AudioOutOpen
        | AudioOutOutput
        | AudioOutClose
        | AudioOutSetVolume
        | AudioOutSetSpeakerMix => AudioOutOpen,
        AudioCtxInitialize
        | AudioCtxResetParam
        | AudioCtxQueryMemory
        | AudioCtxCreate
        | AudioCtxSetAttributes
        | AudioCtxUserCreate
        | AudioCtxPortCreate
        | AudioCtxPortGetState
        | AudioCtxPortSetAttributes
        | AudioCtxAdvance
        | AudioCtxPush
        | AudioCtxPortDestroy => AudioCtxInitialize,
        // One shared address space and direct pool: every memory service
        // sees the others' areas, so the family is bound together (#131).
        DirectAllocate | DirectAllocateMain | DirectRelease | DirectSize | VirtualReserve
        | DirectMap | DirectMapTyped | FlexibleMap | FlexibleMapNamed | MemoryUnmap
        | MemoryProtect | MemoryTypeProtect | VirtualQuery => DirectAllocate,
        // Offline network (#138): queries are single-service families; a
        // family shares one table and must be bound whole in one scope.
        NetStateGet => NetStateGet,
        NetInfoGet => NetInfoGet,
        NetCallbackRegister | NetCallbackUnregister | NetCallbackCheck => NetCallbackRegister,
        NpStateGet => NpStateGet,
        NpOnlineIdGet => NpOnlineIdGet,
        NpAccountIdGet => NpAccountIdGet,
        NpRequestCreate | NpRequestDelete | NpRequestPoll | NpRequestAbort
        | NpReachabilityCheck | NpAccountAgeGet => NpRequestCreate,
        NpAuthRequestCreate | NpAuthCodeGet | NpAuthIdTokenGet | NpAuthRequestPoll
        | NpAuthRequestAbort | NpAuthRequestDelete => NpAuthRequestCreate,
        NpStateCallbackRegister | NpStateCallbackUnregister | NpCallbackCheck => {
            NpStateCallbackRegister
        }
        NpAccountCountryGet => NpAccountCountryGet,
        ProcessArgc | ProcessArgv => ProcessArgc,
        KernelOpen | KernelClose | KernelRead | KernelPread | KernelLseek => KernelOpen,
        QueuedResolve | QueuedResolveEach | QueuedStat | QueuedSubmit | QueuedSubmitResult
        | QueuedWait => QueuedResolve,
        CommandsCreate | CommandsDestroy | CommandsReset | CommandsSetBuffer
        | CommandsWriteLabel | ReadCommandsCreate | ReadCommandsDestroy | ReadCommandsFile => {
            CommandsCreate
        }
        DisplayOpen
        | DisplayClose
        | DisplayOutputStatus
        | DisplaySetBufferAttribute
        | DisplayRegisterBuffers
        | DisplayUnregisterBuffers
        | DisplaySubmitFlip
        | DisplayFlipStatus
        | DisplayAddFlipEvent => DisplayOpen,
        GpuSubmitDraw | GpuSubmitCompute | GpuDebugRegister => GpuSubmitDraw,
        SleepMicros => SleepMicros,
        EventQueueCreate | EventQueueDelete | EventQueueWait => EventQueueCreate,
        GpuCommandFlip
        | GpuCommandWaitSafe
        | GpuCommandEvent
        | GpuCommandNop
        | GpuCommandStall
        | GpuCommandSetNop
        | GpuCommandComputeEvent
        | GpuCommandComputeAcquire => GpuCommandFlip,
        // Save-data memory (#135): one initialization flag and slot table,
        // so the family is bound whole in one scope.
        SaveDataInitialize | SaveDataTerminate | SaveDataMemorySetup | SaveDataMemoryGet
        | SaveDataMemorySet => SaveDataInitialize,
        // Support (#139): no service shares state with another, so each is
        // its own single-service family.
        MemCopy => MemCopy,
        MemFill => MemFill,
        StrLength => StrLength,
        StrCompare => StrCompare,
        StrCompareBounded => StrCompareBounded,
        StrCopyBounded => StrCopyBounded,
        StrAppendBounded => StrAppendBounded,
        StrFind => StrFind,
        StrToUnsignedLong => StrToUnsignedLong,
        PureVirtualCall => PureVirtualCall,
        RandomBytes => RandomBytes,
        RtcCurrentTick => RtcCurrentTick,
        RtcCurrentClock => RtcCurrentClock,
        RtcDateToUnix => RtcDateToUnix,
        RtcUnixToDate => RtcUnixToDate,
    }
}
const TOTAL_SERVICES: usize =
    Service::ALL.len() + Service::NETWORK.len() + Service::SAVE_DATA.len() + Service::SUPPORT.len();
/// Whether `list` is dense starting at discriminant `start`, every family's
/// leader is a member of that same family, and `start + list.len() <= bits`.
const fn fits_from(list: &[Service], start: usize, bits: u32) -> bool {
    let mut i = 0;
    while i < list.len() {
        let leader = family(list[i]);
        if list[i] as usize != start + i || family(leader) as usize != leader as usize {
            return false;
        }
        i += 1;
    }
    start + list.len() <= bits as usize
}
/// Whether every service fits the mask, `Service::ALL` is dense in
/// declaration order (so the largest discriminant is `ALL.len() - 1`), and
/// every family's leader is a member of that same family.
const fn fits(all: &[Service], bits: u32) -> bool {
    fits_from(all, 0, bits)
}
// Adding a service past `Mask::BITS`, or naming a family by a service
// outside it, fails the build.
const _: () = assert!(
    fits(&Service::ALL, Mask::BITS)
        && fits_from(&Service::NETWORK, Service::ALL.len(), Mask::BITS)
        && fits_from(
            &Service::SAVE_DATA,
            Service::ALL.len() + Service::NETWORK.len(),
            Mask::BITS
        )
        && fits_from(
            &Service::SUPPORT,
            Service::ALL.len() + Service::NETWORK.len() + Service::SAVE_DATA.len(),
            Mask::BITS
        ),
    "Service::ALL, Service::NETWORK, Service::SAVE_DATA and Service::SUPPORT must be dense in order and fit Mask, \
     and each family must be named by one of its own members"
);
/// The bit of the service at `index`, or `None` unless `index` is in
/// `Service::ALL`, `Service::NETWORK`, `Service::SAVE_DATA` or `Service::SUPPORT`. `fits` /
/// `fits_from` keep them dense,
/// so a variant left out of both has an index `>= TOTAL_SERVICES`: refusing it
/// here keeps both the shift below `Mask::BITS` (no wrap onto another
/// service's bit) and its family's index inside `COMPLETE` (no out-of-bounds
/// panic in `complete`).
const fn bit_at(index: usize) -> Option<Mask> {
    if index < TOTAL_SERVICES && index < Mask::BITS as usize {
        let mut words = [0; 2];
        words[index / 128] = 1 << (index % 128);
        Some(Mask(words))
    } else {
        None
    }
}
const fn bit(service: Service) -> Option<Mask> {
    bit_at(service as usize)
}
/// The exact service set of each family, indexed by its leader's
/// discriminant (other entries stay empty), built once at compile time.
const COMPLETE: [Mask; TOTAL_SERVICES] = {
    let mut complete = [Mask::EMPTY; TOTAL_SERVICES];
    let mut i = 0;
    while i < Service::ALL.len() {
        let s = Service::ALL[i];
        complete[family(s) as usize] = complete[family(s) as usize].union(bit(s).expect("fits"));
        i += 1;
    }
    let mut j = 0;
    while j < Service::NETWORK.len() {
        let s = Service::NETWORK[j];
        complete[family(s) as usize] = complete[family(s) as usize].union(bit(s).expect("fits"));
        j += 1;
    }
    let mut k = 0;
    while k < Service::SAVE_DATA.len() {
        let s = Service::SAVE_DATA[k];
        complete[family(s) as usize] = complete[family(s) as usize].union(bit(s).expect("fits"));
        k += 1;
    }
    let mut m = 0;
    while m < Service::SUPPORT.len() {
        let s = Service::SUPPORT[m];
        complete[family(s) as usize] = complete[family(s) as usize].union(bit(s).expect("fits"));
        m += 1;
    }
    complete
};
/// The members of the family led by `f`. O(1). In bounds for every `f` that
/// is the family of a service `bit` accepted: that service is in `ALL`,
/// `NETWORK`, `SAVE_DATA` or `SUPPORT`, and the `COMPLETE` build fails to compile if its
/// leader is not.
fn complete(f: Service) -> Mask {
    COMPLETE[f as usize]
}
fn key(identity: Identity<'_>) -> ProviderKey<'_> {
    ProviderKey {
        module: identity.module,
        library: identity.library,
        nid: identity.nid,
        module_version: identity.module_version,
        library_version: identity.library_version,
    }
}
impl Catalog {
    /// O(P log P + C log P + E log E + A log(A + C) + G log(G + C + E)) bounded
    /// exact comparisons for P providers, C module coverages, E ELF coverages
    /// with A associations in total, and G guest-needed entries. Every count is
    /// checked against MAX_PROVIDERS and the workspace charge before allocation.
    /// Owns the issuing Registry; never accepts a naked ProviderId or registry
    /// preflight Bound from elsewhere. All handlers are implemented,
    /// signature-exact, and grouped into complete declared abstract families in
    /// one exact module/library/version scope. Refusals: `Identity` for empty,
    /// overlong, undeclared or duplicate names and associations; `Conflict` for a
    /// guest-needed entry whose SONAME is ELF-covered or whose module identity is
    /// catalog-covered (both claim the same dependency).
    pub fn new(
        registry: Registry,
        catalog: &[(ProviderKey<'static>, Service)],
        coverage: &[Coverage],
        elf: &[ElfCoverage<'_>],
        guest_needed: &[GuestNeeded],
        workspace: usize,
    ) -> Result<Self, Error> {
        let count = registry.len();
        let limit = super::MAX_PROVIDERS;
        if catalog.len() > limit
            || coverage.len() > limit
            || elf.len() > limit
            || guest_needed.len() > limit
        {
            return Err(Error::Limit);
        }
        let mut associations = 0usize;
        for e in elf {
            associations = associations
                .checked_add(e.modules.len())
                .filter(|n| *n <= limit)
                .ok_or(Error::Limit)?;
        }
        let charge = count
            * (size_of::<Provider>() + size_of::<Option<Service>>() + size_of::<usize>())
            + std::mem::size_of_val(coverage)
            + elf.len() * size_of::<&[u8]>()
            + associations * size_of::<(usize, Coverage)>()
            + guest_needed.len()
                * (size_of::<(&[u8], usize)>()
                    + size_of::<(&[u8], u16)>()
                    + size_of::<Identified>());
        if charge > workspace {
            return Err(Error::Limit);
        }
        let handlers = catalog_handlers(&registry, catalog).map_err(|e| match e {
            DispatchError::Signature(_) => Error::Signature,
            DispatchError::Allocation => Error::Allocation,
            _ => Error::Identity,
        })?;
        if registry
            .providers
            .iter()
            .any(|p| p.status != Status::Implemented)
        {
            return Err(Error::Unsupported);
        }
        if handlers.iter().any(Option::is_none) {
            return Err(Error::Unhandled);
        }
        let mut order = reserve(count)?;
        order.extend(0..count);
        let group = |i: usize| {
            let k = registry.providers[i].key;
            (
                family(handlers[i].expect("checked handler")),
                k.module,
                k.library,
                k.module_version,
                k.library_version,
            )
        };
        order.sort_unstable_by_key(|i| group(*i));
        let mut start = 0;
        while start < order.len() {
            let g = group(order[start]);
            let mut end = start;
            let mut bits = Mask::EMPTY;
            while end < order.len() && group(order[end]) == g {
                bits = bits.union(
                    bit(handlers[order[end]].expect("checked handler")).ok_or(Error::Limit)?,
                );
                end += 1;
            }
            if bits != complete(g.0) {
                return Err(Error::Ownership);
            }
            start = end;
        }
        order.sort_unstable_by_key(|i| {
            let k = registry.providers[*i].key;
            (k.module, k.module_version)
        });
        let mut supplied = reserve(coverage.len())?;
        for c in coverage {
            if !named(c.module)
                || order
                    .binary_search_by_key(&(c.module, c.version), |i| {
                        let k = registry.providers[*i].key;
                        (k.module, k.module_version)
                    })
                    .is_err()
            {
                return Err(Error::Identity);
            }
            supplied.push(*c);
        }
        drop(order);
        supplied.sort_unstable_by_key(|c| (c.module, c.version));
        if supplied
            .windows(2)
            .any(|p| (p[0].module, p[0].version) == (p[1].module, p[1].version))
        {
            return Err(Error::Identity);
        }
        let covered = |module: &[u8], version: u16| {
            supplied
                .binary_search_by_key(&(module, version), |c| (c.module, c.version))
                .is_ok()
        };
        let mut sonames = reserve(elf.len())?;
        let mut pairs = reserve(associations)?;
        for (i, e) in elf.iter().enumerate() {
            if !named(e.soname) || e.modules.is_empty() {
                return Err(Error::Identity);
            }
            for c in e.modules {
                if !covered(c.module, c.version) {
                    return Err(Error::Identity);
                }
                pairs.push((i, *c));
            }
            sonames.push(e.soname);
        }
        pairs.sort_unstable_by_key(|(i, c)| (*i, c.module, c.version));
        sonames.sort_unstable();
        if pairs.windows(2).any(|p| p[0] == p[1]) || sonames.windows(2).any(|p| p[0] == p[1]) {
            return Err(Error::Identity);
        }
        drop(pairs);
        let mut needed = reserve(guest_needed.len())?;
        let mut modules = reserve(guest_needed.len())?;
        for g in guest_needed {
            if !named(g.soname) || !named(g.module) {
                return Err(Error::Identity);
            }
            if sonames.binary_search(&g.soname).is_ok() || covered(g.module, g.version) {
                return Err(Error::Conflict);
            }
            modules.push((g.module, g.version));
        }
        modules.sort_unstable();
        modules.dedup();
        for g in guest_needed {
            let identity = modules
                .binary_search(&(g.module, g.version))
                .map_err(|_| Error::Identity)?;
            needed.push((g.soname, identity));
        }
        needed.sort_unstable();
        if needed.windows(2).any(|p| p[0].0 == p[1].0) {
            return Err(Error::Identity);
        }
        let generation = NEXT_GENERATION
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| Error::Limit)?;
        Ok(Self {
            registry,
            handlers,
            coverage: supplied,
            elf: sonames,
            guest_needed: needed,
            guest_modules: modules,
            objects: objects::Objects::default(),
            generation,
            workspace: charge,
        })
    }
    /// Add the qualified data objects (docs/RUNTIME_DATA_IMPORTS.md) with
    /// their explicit initial values, replacing any earlier set, and mint a new
    /// generation so no earlier token selects anything here. Refuses with
    /// `Conflict` when an object key equals a service provider key, `Limit`
    /// when the catalog's accounted workspace would exceed `workspace` (the
    /// same cap as `new`), plus the refusals of each entry's own checks (see
    /// `ObjectValues`).
    pub fn with_objects(
        mut self,
        entries: &[(ProviderKey<'static>, DataObject)],
        values: ObjectValues<'_>,
        workspace: usize,
    ) -> Result<Self, Error> {
        let objects = objects::Objects::new(entries, values)?;
        if entries.iter().any(|(k, _)| self.registry.find(*k).is_ok()) {
            return Err(Error::Conflict);
        }
        let total = self.workspace - self.objects.workspace() + objects.workspace();
        if total > workspace {
            return Err(Error::Limit);
        }
        self.workspace = total;
        self.objects = objects;
        self.generation = NEXT_GENERATION
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| Error::Limit)?;
        Ok(self)
    }
    /// The data object an object token selects.
    pub fn object(&self, token: Token) -> Result<DataObject, Error> {
        self.objects
            .object(self.object_index(token)?)
            .ok_or(Error::Stale)
    }
    /// Whether the catalog itself claims this dependency declaration, through
    /// module coverage, ELF coverage or a guest-needed association. O(log N).
    fn claims(&self, d: &Declaration<'_>) -> bool {
        match (d.family, d.kind) {
            (NamespaceFamily::Newer, DeclarationKind::ModuleImport) => {
                self.covers(d.name, d.version)
            }
            (NamespaceFamily::Elf, DeclarationKind::Needed) => {
                self.elf.binary_search(&d.name).is_ok() || self.guest_needed(d.name).is_some()
            }
            _ => false,
        }
    }
    fn guest_needed(&self, soname: &[u8]) -> Option<usize> {
        self.guest_needed
            .binary_search_by_key(&soname, |(s, _)| s)
            .ok()
            .map(|i| self.guest_needed[i].1)
    }
    fn guest_module(&self, d: &Declaration<'_>) -> Option<usize> {
        if d.family != NamespaceFamily::Newer {
            return None;
        }
        self.guest_modules.binary_search(&(d.name, d.version)).ok()
    }
    pub fn handler(&self, token: Token) -> Result<Service, Error> {
        let slot = self.index(token)?;
        self.handlers[slot].ok_or(Error::Unhandled)
    }
    pub fn provider(&self, token: Token) -> Result<&Provider, Error> {
        Ok(&self.registry.providers[self.index(token)?])
    }
    /// Whether this catalog explicitly covers the exact module and version.
    /// O(log C) for C coverage records.
    pub fn covers(&self, module: &[u8], version: u16) -> bool {
        self.coverage
            .binary_search_by_key(&(module, version), |c| (c.module, c.version))
            .is_ok()
    }
    /// This catalog's process-unique generation.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
}
impl Resolver for Catalog {
    type Token = Token;
    type Guests<'r> = GuestFacts<'r>;
    fn slots(&self) -> usize {
        self.registry.len()
    }
    fn workspace_bound(&self) -> usize {
        self.workspace
    }
    fn find(&self, identity: Identity<'_>) -> Result<Option<Token>, Error> {
        if identity.family != NamespaceFamily::Newer || !matches!(identity.kind, 0 | 2) {
            return Err(Error::Unsupported);
        }
        match self.registry.find(key(identity)) {
            Ok(id) => Ok(Some(Token {
                generation: self.generation,
                slot: id.0,
                object: false,
            })),
            Err(super::Missing::OtherVersion) => Err(Error::VersionMismatch),
            Err(super::Missing::Absent) => Ok(None),
        }
    }
    fn index(&self, token: Token) -> Result<usize, Error> {
        if token.object
            || token.generation != self.generation
            || token.slot as usize >= self.registry.len()
        {
            return Err(Error::Stale);
        }
        Ok(token.slot as usize)
    }
    fn object_count(&self) -> usize {
        self.objects.count()
    }
    fn object(
        &self,
        index: usize,
    ) -> Option<nw_loader::container::sparse::linked::services::ObjectDecl<'_>> {
        self.objects.decl(index)
    }
    /// O(K) for K <= 2 objects. Only exact newer-family `OBJECT` identities.
    fn find_object(&self, identity: Identity<'_>) -> Result<Option<Token>, Error> {
        if identity.family != NamespaceFamily::Newer || identity.kind != 1 {
            return Err(Error::Unsupported);
        }
        Ok(self.objects.find(key(identity))?.map(|slot| Token {
            generation: self.generation,
            slot: slot as u32,
            object: true,
        }))
    }
    fn object_index(&self, token: Token) -> Result<usize, Error> {
        if !token.object
            || token.generation != self.generation
            || token.slot as usize >= self.objects.exported()
        {
            return Err(Error::Stale);
        }
        Ok(token.slot as usize)
    }
    /// O(S log P + N log(C + E + G)) for S symbols and N declaration records
    /// (N >= D dependency records, N <= 16,384), plus one fallible allocation
    /// of one fact per distinct guest-needed identity (charged in
    /// `workspace_bound`). Refuses mixed guest/catalog claims before any storage
    /// is created: of a symbol, of a dependency declaration, and of a name the
    /// supplied guests provide (a newer module export with an exact module
    /// coverage identity, or a SONAME that ELF or guest-needed coverage names).
    fn check_guests<'r>(&'r self, report: &'r LinkageReport<'r>) -> Result<GuestFacts<'r>, Error> {
        for req in report.symbols() {
            // A supplied scope proving a weak reference absent is a guest
            // authority too: a catalog implementing that identity conflicts.
            let proven_absent =
                req.outcome == Outcome::UnresolvedWeakPolicy && req.absence_scope.is_some();
            if (req.definition != Definition::Undefined
                || req.outcome == Outcome::ExactCandidate
                || proven_absent)
                && let Some(identity) = req.identity
                && (self.registry.find(key(identity)).is_ok() || self.objects.claims(key(identity)))
            {
                return Err(Error::Conflict);
            }
        }
        let declarations = report.declarations();
        for d in report.dependencies() {
            // Exact, ambiguous and other-version outcomes mean a supplied guest
            // declares the same name; a catalog claim beside it is a conflict.
            // The provided-name pass below would also refuse every exact or
            // ambiguous case (each implies a matching export or SONAME); this
            // declaration rule is the contract and alone catches other versions.
            if matches!(
                d.outcome,
                Outcome::ExactCandidate | Outcome::AmbiguousCandidates | Outcome::VersionMismatch
            ) && declarations
                .get(d.declaration_index)
                .is_some_and(|d| self.claims(d))
            {
                return Err(Error::Conflict);
            }
        }
        // A supplied module that provides a name the catalog also claims is a
        // conflict even when nothing imports it: coverage must never stand in
        // for a guest-provided module, as Catalog::new refuses for guest-needed.
        let mut sonames = 0u64;
        for d in declarations {
            if d.module_index >= MODULE_BITS {
                return Err(Error::Limit);
            }
            let provided = match (d.family, d.kind) {
                (NamespaceFamily::Newer, DeclarationKind::ModuleExport) => {
                    self.covers(d.name, d.version)
                }
                (NamespaceFamily::Elf, DeclarationKind::Soname) => {
                    sonames |= 1 << d.module_index;
                    self.elf.binary_search(&d.name).is_ok() || self.guest_needed(d.name).is_some()
                }
                _ => false,
            };
            if provided {
                return Err(Error::Conflict);
            }
        }
        let mut identities = reserve(self.guest_modules.len())?;
        identities.resize(self.guest_modules.len(), Identified::default());
        if !identities.is_empty() {
            // An exact outcome has exactly one candidate in the whole supplied
            // set, so every exact import of one identity names one exporter.
            for (i, dep) in report.dependencies().iter().enumerate() {
                let Some(d) = declarations.get(dep.declaration_index) else {
                    continue;
                };
                if dep.outcome != Outcome::ExactCandidate || d.kind != DeclarationKind::ModuleImport
                {
                    continue;
                }
                let Some(fact) = self.guest_module(d).map(|i| &mut identities[i]) else {
                    continue;
                };
                let Some(exporter) = report
                    .dependency_candidates(i)
                    .and_then(|mut c| c.next().map(|c| c.module_index))
                else {
                    continue;
                };
                fact.exporter = exporter;
                fact.importers |= 1 << d.module_index;
            }
            for fact in &mut identities {
                if sonames & (1 << fact.exporter) != 0 {
                    fact.importers = 0;
                }
            }
        }
        Ok(GuestFacts {
            report,
            generation: self.generation,
            identities,
        })
    }
    /// O(log C), O(log E) or O(log G). Module coverage admits only a newer
    /// `ModuleImport` of an exact module/version; ELF coverage admits only a
    /// `Needed` of an exact SONAME. A guest-needed entry admits a `Needed` only
    /// when, in this report, exactly one supplied module exports its identity,
    /// that module declares no SONAME, and the declaring importer's own module
    /// import of that identity resolves exactly to it. Never a filename record.
    fn supplies(
        &self,
        guests: &GuestFacts<'_>,
        report: &LinkageReport<'_>,
        dependency: usize,
    ) -> bool {
        let Some(d) = report
            .dependencies()
            .get(dependency)
            .filter(|d| d.outcome == Outcome::MissingProvider)
            .and_then(|d| report.declarations().get(d.declaration_index))
        else {
            return false;
        };
        match (d.family, d.kind) {
            (NamespaceFamily::Newer, DeclarationKind::ModuleImport) => self.claims(d),
            (NamespaceFamily::Elf, DeclarationKind::Needed) => {
                self.elf.binary_search(&d.name).is_ok()
                    || (guests.generation == self.generation
                        && same_report(guests.report, report)
                        && d.module_index < MODULE_BITS
                        && self
                            .guest_needed(d.name)
                            .and_then(|i| guests.identities.get(i))
                            .is_some_and(|f| f.importers & (1 << d.module_index) != 0))
            }
            _ => false,
        }
    }
}
fn named(name: &[u8]) -> bool {
    (1..=super::MAX_NAME).contains(&name.len())
}
pub(super) fn reserve<T>(count: usize) -> Result<Vec<T>, Error> {
    let mut v = Vec::new();
    v.try_reserve_exact(count).map_err(|_| Error::Allocation)?;
    Ok(v)
}
/// Whether two borrowed reports are the same live report. Facts borrow their
/// report, so it cannot be dropped and its address reused while they exist.
fn same_report(a: &LinkageReport<'_>, b: &LinkageReport<'_>) -> bool {
    std::ptr::eq(
        std::ptr::from_ref(a).cast::<()>(),
        std::ptr::from_ref(b).cast::<()>(),
    )
}

#[cfg(test)]
mod coverage;
#[cfg(test)]
mod oracle;
#[cfg(test)]
mod tests;
