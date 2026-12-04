//! Scoped startup service providers and non-executing import preflight (#67).
//! A provider is immutable metadata addressed by `ProviderId`, never a host
//! pointer. See docs/STARTUP_SERVICES.md for the contract and open decisions.
#![forbid(unsafe_code)]
mod audio_context;
pub mod audio_out;
pub mod catalog;
mod clock;
mod commands;
mod dispatch;
mod equeue;
mod errno;
pub(crate) mod files;
#[cfg(feature = "gpu")]
mod gpu;
pub mod input;
mod keys;
pub mod manifest;
mod marshal;
pub mod modules;
pub mod network;
mod preflight;
mod process_exit;
mod queued;
mod reads;
pub mod save_data;
pub mod save_store;
mod session;
mod signature;
pub mod support;
pub(crate) mod sync;
#[cfg(test)]
mod tests;
mod threads;
pub mod vm;
mod vm_calls;
pub mod waits;
use nw_loader::container::linkage::is_nid;
use std::fmt;

pub(crate) use dispatch::ProcessEnvelope;
pub use dispatch::{
    ATTRIBUTE_LEN, BUFFER_ENTRY_LEN, COMMAND_BUFFER_LEN, DispatchError, Dispatcher,
    FLIP_STATUS_LEN, SUBMISSION_LEN, Service,
};
pub use errno::Errno;
#[cfg(feature = "gpu")]
pub use gpu::MAX_FORMATS;
pub use keys::{DESTRUCTOR_ITERATIONS, KEYS_MAX};
pub use marshal::{Args, Fault, Marshalled, decode};
pub use preflight::{
    Blocked, Bound, MAX_IMPORTS, PreflightError, Reason, STT_FUNC, STT_NOTYPE, preflight,
};
pub use process_exit::MAX_PROCESS_EXIT_CALLBACKS;
pub use reads::{ReadLimits, ReadPath};
pub(crate) use session::validate_run_request;
pub use session::{
    GuestFailure, InitializedEntry, RunLimits, StartupError, StartupFailure,
    run_initialized_machine_session, run_initialized_machine_session_reported, run_machine_session,
    run_machine_session_reported,
};
pub use signature::{
    Arg, ArgError, Len, MAX_ARGS, MAX_BUFFER, MAX_COPY, MAX_STRING, MAX_UNSTAGED, Null, Ret,
    Signature, Value, Width,
};
pub use threads::{ATTR_LEN, CREATE_DETACHED, CREATE_JOINABLE, Spawn, Started};
pub use vm_calls::{
    ERROR_BASE, MAP_FIXED, MAP_NO_COALESCE, MAP_NO_OVERWRITE, QUERY_FIND_NEXT, QUERY_INFO_LEN,
};

pub const MAX_PROVIDERS: usize = 4096;
/// Longest module or library name a provider may declare, in bytes.
pub const MAX_NAME: usize = 255;

/// The #62 linkage identity: module and library names, NID and raw versions.
/// Version compatibility is exact equality; no range policy is implied.
/// Providers hold `'static` keys; preflight borrows keys from the report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProviderKey<'a> {
    pub module: &'a [u8],
    pub library: &'a [u8],
    pub nid: &'a [u8],
    pub module_version: u16,
    pub library_version: u16,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Implemented,
    /// Bindable only for an optional import; a call stops with a diagnostic.
    DiagnosticTrap,
    /// Known and deliberately never bound.
    Unsupported,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Provider {
    pub key: ProviderKey<'static>,
    pub signature: Signature,
    pub status: Status,
}
/// Index into one registry's sorted table, stable for that registry's lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProviderId(u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegistryError {
    TooManyProviders,
    /// Input index of a provider with an empty or overlong module/library name.
    Name(usize),
    /// Input index of a provider whose NID is not 11 identity-alphabet bytes.
    Nid(usize),
    /// Input index of a provider whose signature exceeds a cap or is inconsistent.
    Signature(usize),
    /// Input indexes of the first two providers with an identical key.
    Duplicate(usize, usize),
    Allocation,
}
impl RegistryError {
    pub fn code(self) -> &'static str {
        match self {
            Self::TooManyProviders => "provider-limit-exceeded",
            Self::Name(_) => "provider-name-invalid",
            Self::Nid(_) => "provider-nid-invalid",
            Self::Signature(_) => "provider-signature-invalid",
            Self::Duplicate(..) => "provider-duplicate-key",
            Self::Allocation => "provider-allocation-failed",
        }
    }
}
impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}
impl std::error::Error for RegistryError {}

/// Immutable, sorted by key. Registration order never affects lookups or ids.
pub struct Registry {
    providers: Box<[Provider]>,
}
impl Registry {
    /// O(P log P) key comparisons of at most MAX_NAME bytes, O(P) memory in
    /// two fallible allocations; the sort is in place.
    /// The count cap is checked before any allocation or validation.
    pub fn new(providers: &[Provider]) -> Result<Self, RegistryError> {
        if providers.len() > MAX_PROVIDERS {
            return Err(RegistryError::TooManyProviders);
        }
        let mut order = Vec::new();
        order
            .try_reserve_exact(providers.len())
            .map_err(|_| RegistryError::Allocation)?;
        for (i, p) in providers.iter().enumerate() {
            let k = p.key;
            if ![k.module, k.library]
                .iter()
                .all(|n| (1..=MAX_NAME).contains(&n.len()))
            {
                return Err(RegistryError::Name(i));
            }
            if !is_nid(k.nid) {
                return Err(RegistryError::Nid(i));
            }
            if !p.signature.valid() {
                return Err(RegistryError::Signature(i));
            }
            order.push(i);
        }
        // In place, so it never allocates. The input index breaks ties, so
        // equal keys stay in input order (the order a stable sort gives) and
        // the error is deterministic.
        order.sort_unstable_by(|&a, &b| providers[a].key.cmp(&providers[b].key).then(a.cmp(&b)));
        if let Some(w) = order
            .windows(2)
            .find(|w| providers[w[0]].key == providers[w[1]].key)
        {
            return Err(RegistryError::Duplicate(w[0], w[1]));
        }
        let mut sorted = Vec::new();
        sorted
            .try_reserve_exact(order.len())
            .map_err(|_| RegistryError::Allocation)?;
        sorted.extend(order.iter().map(|&i| providers[i]));
        Ok(Self {
            providers: sorted.into_boxed_slice(),
        })
    }
    pub fn len(&self) -> usize {
        self.providers.len()
    }
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
    pub fn get(&self, id: ProviderId) -> Option<&Provider> {
        self.providers.get(id.0 as usize)
    }
    /// The provider registered under exactly `key`, for a binding built
    /// without a linkage report (authored drivers). O(log P).
    pub fn id(&self, key: ProviderKey<'_>) -> Option<ProviderId> {
        self.find(key).ok()
    }
    /// Exact key lookup, else whether the same names and NID exist at another
    /// version. O(log P) key comparisons.
    fn find(&self, key: ProviderKey<'_>) -> Result<ProviderId, Missing> {
        let names = |p: &Provider| (p.key.module, p.key.library, p.key.nid);
        let wanted = (key.module, key.library, key.nid);
        let start = self.providers.partition_point(|p| names(p) < wanted);
        let end = start + self.providers[start..].partition_point(|p| names(p) == wanted);
        let same = &self.providers[start..end];
        match same.binary_search_by(|p| {
            (p.key.module_version, p.key.library_version)
                .cmp(&(key.module_version, key.library_version))
        }) {
            // At most MAX_PROVIDERS entries, so the index fits in u32.
            Ok(i) => Ok(ProviderId((start + i) as u32)),
            Err(_) if same.is_empty() => Err(Missing::Absent),
            Err(_) => Err(Missing::OtherVersion),
        }
    }
}
enum Missing {
    Absent,
    OtherVersion,
}
