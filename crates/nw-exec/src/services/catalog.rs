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
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// A separate, explicit declaration of diagnostic module coverage. No single
/// service import implies this. ELF DT_NEEDED closure remains unsupported.
#[derive(Clone, Copy)]
pub struct Coverage {
    pub module: &'static [u8],
    pub version: u16,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Token {
    generation: u64,
    slot: u32,
}
pub struct Catalog {
    registry: Registry,
    handlers: Box<[Option<Service>]>,
    coverage: Vec<Coverage>,
    generation: u64,
    workspace: usize,
}
/// The set of services one scope supplies: one bit per [`Service`]
/// discriminant. Services past `Mask::BITS` do not build (see `fits`);
/// widening this type is then the whole change.
type Mask = u128;
/// The abstract family of `service`, named by its leader: one of its own
/// members, by convention the first declared. A new family is one new arm
/// naming its own leader, so there is no family number to pick and two
/// branches adding families cannot collide (`fits` checks the leader).
const fn family(service: Service) -> Service {
    use Service::*;
    match service {
        FileOpen | FileClose | FileRead | FilePread | FileSeek | FileStat | PathStat => FileOpen,
        EventCreate | EventSignal | EventWait | EventClose => EventCreate,
        MutexCreate | MutexLock | MutexTrylock | MutexUnlock | MutexClose => MutexCreate,
        ThreadCreate | ThreadExit | ThreadJoin | ThreadDetach | ThreadSelf | KeyCreate
        | KeyDelete | KeySetValue | KeyGetValue | ErrnoLocation => ThreadCreate,
        PosixClockGettime => PosixClockGettime,
        StaticTlsGetAddr => StaticTlsGetAddr,
        CxaExitRegister | CxaExitFinalize => CxaExitRegister,
        PosixOpen | PosixClose | PosixRead | PosixPread | PosixLseek => PosixOpen,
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
    }
}
/// Whether every service fits the mask, `Service::ALL` is dense in
/// declaration order (so the largest discriminant is `ALL.len() - 1`), and
/// every family's leader is a member of that same family.
const fn fits(all: &[Service], bits: u32) -> bool {
    let mut i = 0;
    while i < all.len() {
        let leader = family(all[i]);
        if all[i] as usize != i || family(leader) as usize != leader as usize {
            return false;
        }
        i += 1;
    }
    all.len() <= bits as usize
}
// Adding a service past `Mask::BITS`, or naming a family by a service
// outside it, fails the build.
const _: () = assert!(
    fits(&Service::ALL, Mask::BITS),
    "Service::ALL must be dense and fit the catalog family Mask (widen Mask), \
     and each family must be named by one of its own members"
);
/// The bit of the service at `index`, or `None` unless `index` is in
/// `Service::ALL`. `fits` makes `ALL` dense, so a variant left out of it has
/// an index `>= ALL.len()`: refusing it here keeps both the shift below
/// `Mask::BITS` (no wrap onto another service's bit) and its family's index
/// inside `COMPLETE` (no out-of-bounds panic in `complete`).
const fn bit_at(index: usize) -> Option<Mask> {
    if index < Service::ALL.len() {
        Some(1 << index)
    } else {
        None
    }
}
const fn bit(service: Service) -> Option<Mask> {
    bit_at(service as usize)
}
/// The exact service set of each family, indexed by its leader's
/// discriminant (other entries stay empty), built once at compile time.
const COMPLETE: [Mask; Service::ALL.len()] = {
    let mut complete = [0; Service::ALL.len()];
    let mut i = 0;
    while i < Service::ALL.len() {
        let s = Service::ALL[i];
        complete[family(s) as usize] |= bit(s).expect("fits");
        i += 1;
    }
    complete
};
/// The members of the family led by `f`. O(1). In bounds for every `f` that
/// is the family of a service `bit` accepted: that service is in `ALL`, and
/// the `COMPLETE` build fails to compile if its leader is not.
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
    /// O(P log P + C log P), bounded exact comparisons. Owns the issuing Registry;
    /// never accepts a naked ProviderId or registry preflight Bound from elsewhere.
    /// All handlers are implemented, signature-exact, and grouped into complete
    /// declared abstract families in one exact module/library/version scope.
    pub fn new(
        registry: Registry,
        catalog: &[(ProviderKey<'static>, Service)],
        coverage: &[Coverage],
        workspace: usize,
    ) -> Result<Self, Error> {
        let count = registry.len();
        if catalog.len() > super::MAX_PROVIDERS || coverage.len() > super::MAX_PROVIDERS {
            return Err(Error::Limit);
        }
        let charge = count
            * (size_of::<Provider>() + size_of::<Option<Service>>() + size_of::<usize>())
            + std::mem::size_of_val(coverage);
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
        let mut order = Vec::new();
        order
            .try_reserve_exact(count)
            .map_err(|_| Error::Allocation)?;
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
            let mut bits: Mask = 0;
            while end < order.len() && group(order[end]) == g {
                bits |= bit(handlers[order[end]].expect("checked handler")).ok_or(Error::Limit)?;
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
        let mut supplied = Vec::new();
        supplied
            .try_reserve_exact(coverage.len())
            .map_err(|_| Error::Allocation)?;
        for c in coverage {
            if !(1..=super::MAX_NAME).contains(&c.module.len())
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
        supplied.sort_unstable_by_key(|c| (c.module, c.version));
        if supplied
            .windows(2)
            .any(|p| (p[0].module, p[0].version) == (p[1].module, p[1].version))
        {
            return Err(Error::Identity);
        }
        let generation = NEXT_GENERATION
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| Error::Limit)?;
        Ok(Self {
            registry,
            handlers,
            coverage: supplied,
            generation,
            workspace: charge,
        })
    }
    pub fn handler(&self, token: Token) -> Result<Service, Error> {
        let slot = self.index(token)?;
        self.handlers[slot].ok_or(Error::Unhandled)
    }
    pub fn provider(&self, token: Token) -> Result<&Provider, Error> {
        Ok(&self.registry.providers[self.index(token)?])
    }
}
impl Resolver for Catalog {
    type Token = Token;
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
            })),
            Err(super::Missing::OtherVersion) => Err(Error::VersionMismatch),
            Err(super::Missing::Absent) => Ok(None),
        }
    }
    fn index(&self, token: Token) -> Result<usize, Error> {
        if token.generation != self.generation || token.slot as usize >= self.registry.len() {
            return Err(Error::Stale);
        }
        Ok(token.slot as usize)
    }
    fn supplies(&self, declaration: &Declaration<'_>) -> bool {
        declaration.family == NamespaceFamily::Newer
            && declaration.kind == DeclarationKind::ModuleImport
            && self
                .coverage
                .binary_search_by_key(&(declaration.name, declaration.version), |c| {
                    (c.module, c.version)
                })
                .is_ok()
    }
    fn check_guests(&self, report: &LinkageReport<'_>) -> Result<(), Error> {
        for req in report.symbols() {
            if (req.definition != Definition::Undefined || req.outcome == Outcome::ExactCandidate)
                && let Some(identity) = req.identity
                && self.registry.find(key(identity)).is_ok()
            {
                return Err(Error::Conflict);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod oracle;
#[cfg(test)]
mod tests;
