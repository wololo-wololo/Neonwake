//! Explicit ownership choices, independent of ELF tags or inferred CRT patterns.
use super::{DT_PREINIT_ARRAY, Error, InitModule, MAX_INIT_MODULES, MainOwner, Role};

/// A preinit span delegated to one module's admitted DT_INIT.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DelegatedPreinit {
    /// Position in the planned module set.
    pub module: usize,
    /// Exact relocated array span. Its slots are read by guest CRT code only.
    pub array: nw_memory::ByteRange,
    /// Relocated DT_INIT target retained as a real loader-owned call.
    pub initializer: nw_memory::GuestVa,
}

/// Selects loader versus CRT ownership before planning any guest call.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ownership<'a> {
    /// Main DT_INIT/DT_FINI ownership. Defaults to the loader.
    pub main: MainOwner,
    /// Positions of shared modules whose nonempty preinit arrays belong to
    /// their own nonzero DT_INIT. Each position must be unique. This is an
    /// explicit researched contract, not permission to skip an unknown array.
    /// Other init/fini arrays remain loader-owned. Empty by default. Only
    /// `GuestThread::run_initialized` checks that each owner actually reads
    /// its span; [`super::Lifecycle::run_init`] over an arbitrary
    /// [`super::InitCaller`] cannot observe guest loads and does not.
    pub shared_preinit: &'a [usize],
}

/// O(S) for S selected modules; fixed storage bounded by the module cap. The
/// caller has checked modules.len() <= MAX_INIT_MODULES before reaching here.
pub(super) fn delegated(
    modules: &[InitModule<'_>],
    selected: &[usize],
) -> Result<[bool; MAX_INIT_MODULES], Error> {
    if selected.len() > modules.len() {
        return Err(Error::Limit);
    }
    let mut mask = [false; MAX_INIT_MODULES];
    for &module in selected {
        if modules
            .get(module)
            .is_none_or(|m| m.placement.role != Role::Shared)
            || mask[module]
        {
            return Err(Error::PreinitOwnership { module });
        }
        mask[module] = true;
    }
    Ok(mask)
}

/// The researched console startup policy (docs/PREINIT_OWNERSHIP.md): every
/// shared module whose preinit record is nonempty, in input order, for
/// [`Ownership::shared_preinit`]. The module's own `DT_INIT` owns that array;
/// the loader never reads or schedules it. Selecting a module does not prove
/// its CRT consumes the array: the lifecycle still refuses a missing
/// `DT_INIT`, and `GuestThread::run_initialized` fails the owning call with
/// [`crate::Error::PreinitUnconsumed`] unless guest code read every slot.
/// Main, empty records and other tags are never selected. Repeated preinit
/// tags are left to the lifecycle's record check. O(M + R) for M modules and
/// R records; one allocation of at most M positions.
pub fn crt_owned_shared_preinit(modules: &[InitModule<'_>]) -> Vec<usize> {
    modules
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.placement.role == Role::Shared
                && m.records
                    .iter()
                    .any(|r| r.tag == DT_PREINIT_ARRAY && !r.values.is_empty())
        })
        .map(|(i, _)| i)
        .collect()
}
