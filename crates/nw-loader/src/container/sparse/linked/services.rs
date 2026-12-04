//! Non-executing service entry identities. No host code pointer or memory access.
use super::{SparseProcessPlan, reserve};
use crate::container::binding::{DEFERRED_STRIDE, MAX_DEFERRED};
use crate::container::linkage::{Definition, Identity, LinkageReport, NamespaceFamily, Outcome};
use nw_memory::{ByteRange, GuestVa};

pub const MAX_ENTRIES: usize = 4096;
pub const ENTRY_STRIDE: u64 = 16;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Limit,
    Allocation,
    Layout,
    Identity,
    Unsupported,
    Unhandled,
    Signature,
    Ownership,
    Conflict,
    Stale,
    VersionMismatch,
}
/// A custom resolver supplies semantic data only. It cannot grant an execution
/// capability, and the diagnostic image retains an unverified extension gate.
pub trait Resolver {
    type Token: Copy + Eq;
    /// Per-report facts computed once by `check_guests` and consulted by every
    /// later `supplies` call for the same report. They borrow the resolver and
    /// the report, so they cannot outlive either, and are never retained in an
    /// image. Implementations must refuse facts issued for another report or by
    /// another resolver.
    type Guests<'r>
    where
        Self: 'r;
    fn slots(&self) -> usize;
    fn workspace_bound(&self) -> usize;
    fn find(&self, identity: Identity<'_>) -> Result<Option<Self::Token>, Error>;
    fn index(&self, token: Self::Token) -> Result<usize, Error>;
    /// Validate the complete supplied guest set against the catalog's ownership
    /// policy: symbols, dependency declarations and provided module or SONAME
    /// names that both the guest set and the catalog claim refuse with `Conflict`. Runs before any storage exists.
    /// This is separate from looking up a missing symbol.
    fn check_guests<'r>(&'r self, report: &'r LinkageReport<'r>)
    -> Result<Self::Guests<'r>, Error>;
    /// Whether `report.dependencies()[dependency]` is supplied. Implementations
    /// must answer `false` for every outcome other than `MissingProvider` and
    /// for an index outside the report; `guests` is this report's own result.
    fn supplies(
        &self,
        guests: &Self::Guests<'_>,
        report: &LinkageReport<'_>,
        dependency: usize,
    ) -> bool;
}
pub struct NoServices;
impl Resolver for NoServices {
    type Token = ();
    type Guests<'r> = ();
    fn slots(&self) -> usize {
        0
    }
    fn workspace_bound(&self) -> usize {
        0
    }
    fn find(&self, _: Identity<'_>) -> Result<Option<()>, Error> {
        Ok(None)
    }
    fn index(&self, _: ()) -> Result<usize, Error> {
        Err(Error::Identity)
    }
    fn check_guests(&self, _: &LinkageReport<'_>) -> Result<(), Error> {
        Ok(())
    }
    fn supplies(&self, _: &(), _: &LinkageReport<'_>, _: usize) -> bool {
        false
    }
}
/// Aggregate coverage after guest and resolver lookup, using exactly the link
/// gate's dependency rule and the strict binding's service rule. Counts only.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Summary {
    /// `MissingProvider` dependency records the resolver does not supply.
    pub uncovered_dependencies: usize,
    /// Undefined, non-null symbol requirements without an exact guest candidate
    /// and without a resolver provider (including weak and unsupported rows).
    pub unresolved_symbols: usize,
    /// Undefined symbol requirements the strict policy binds to the resolver.
    pub resolver_symbols: usize,
    /// Of `resolver_symbols`, weak references without a guest candidate.
    pub weak_resolver_symbols: usize,
    /// Weak function references a single supplied scope proves absent; they
    /// resolve to zero and are not counted as unresolved.
    pub absent_weak_symbols: usize,
}
/// One pass over dependencies and symbols: O(D·s + S·f) for D dependency
/// records with `supplies` cost s and S symbols with `find` cost f. No
/// allocation; a `find` error counts the row as unresolved rather than failing.
pub fn summarize<R: Resolver>(
    report: &LinkageReport<'_>,
    resolver: &R,
    guests: &R::Guests<'_>,
) -> Summary {
    let mut summary = Summary::default();
    for (i, d) in report.dependencies().iter().enumerate() {
        if d.outcome == Outcome::MissingProvider && !resolver.supplies(guests, report, i) {
            summary.uncovered_dependencies += 1;
        }
    }
    for req in report.symbols() {
        if req.definition != Definition::Undefined
            || matches!(req.outcome, Outcome::NullSymbol | Outcome::ExactCandidate)
        {
            continue;
        }
        // Mirrors BindingPlan::strict_diagnostic and bind_services: a weak
        // function reference with a proven-absent scope resolves to zero; missing
        // providers and other weak references of the newer identity family with
        // a NOTYPE or function kind can bind to the resolver.
        let weak = req.outcome == Outcome::UnresolvedWeakPolicy;
        if weak && req.absence_scope.is_some() && req.source.kind == 2 {
            summary.absent_weak_symbols += 1;
            continue;
        }
        let bound = (req.outcome == Outcome::MissingProvider || weak)
            && matches!(req.source.kind, 0 | 2)
            && req
                .identity
                .filter(|i| i.family == NamespaceFamily::Newer)
                .is_some_and(|i| matches!(resolver.find(i), Ok(Some(_))));
        if bound {
            summary.resolver_symbols += 1;
            summary.weak_resolver_symbols += usize::from(weak);
        } else {
            summary.unresolved_symbols += 1;
        }
    }
    summary
}
/// Explicit future stack/TLS/other reservations. These are retained layout
/// declarations, not allocated backing. Later runtime placement must honor them.
pub struct Layout {
    base: GuestVa,
    reserved: Vec<ByteRange>,
    /// Base of the deferred-stop region; `Some` selects that diagnostic policy.
    deferred: Option<GuestVa>,
}
impl Layout {
    pub fn new(base: GuestVa, reserved: &[ByteRange]) -> Result<Self, Error> {
        if reserved.len() > 256 || !base.0.is_multiple_of(ENTRY_STRIDE) || base.0 == 0 {
            return Err(Error::Layout);
        }
        let mut owned = reserve(reserved.len()).map_err(|_| Error::Allocation)?;
        owned.extend_from_slice(reserved);
        owned.sort_unstable_by_key(|r| r.start());
        if owned
            .windows(2)
            .any(|p| p[0].start().0 + p[0].len() > p[1].start().0)
        {
            return Err(Error::Layout);
        }
        Ok(Self {
            base,
            reserved: owned,
            deferred: None,
        })
    }
    /// As [`Self::new`], and selects the deferred-stop diagnostic policy
    /// (docs/BOUNDED_STARTUP.md): missing dependencies are accepted as
    /// deferred, and each deferrable requirement row binds to its own entry
    /// at `stops + k * DEFERRED_STRIDE`. The region is never mapped. `stops`
    /// must be nonzero and page aligned; the linker checks that the region
    /// overlaps no module page, service entry or reservation.
    pub fn with_deferred_stops(
        base: GuestVa,
        reserved: &[ByteRange],
        stops: GuestVa,
    ) -> Result<Self, Error> {
        if stops.0 == 0 || !stops.0.is_multiple_of(DEFERRED_STRIDE) {
            return Err(Error::Layout);
        }
        let mut layout = Self::new(base, reserved)?;
        layout.deferred = Some(stops);
        Ok(layout)
    }
    pub fn reserved_regions(&self) -> &[ByteRange] {
        &self.reserved
    }
    /// The deferred-stop base when that policy is selected.
    pub fn deferred_stops(&self) -> Option<GuestVa> {
        self.deferred
    }
    /// The deferred-stop region for `rows` entries, checked against module
    /// pages, the service entries and every reservation. O(R + P).
    pub(super) fn deferred_range(
        &self,
        rows: usize,
        plan: &SparseProcessPlan<'_>,
        services: Option<ByteRange>,
    ) -> Result<Option<ByteRange>, Error> {
        let Some(base) = self.deferred else {
            return Ok(None);
        };
        if rows == 0 {
            return Ok(None);
        }
        if rows > MAX_DEFERRED {
            return Err(Error::Limit);
        }
        let range =
            ByteRange::new(base, rows as u64 * DEFERRED_STRIDE).map_err(|_| Error::Layout)?;
        let (start, end) = (range.start().0, range.start().0 + range.len());
        if end > 1 << 47 {
            return Err(Error::Layout);
        }
        let overlaps = |s: u64, e: u64| start < e && s < end;
        if services.is_some_and(|r| overlaps(r.start().0, r.start().0 + r.len()))
            || self
                .reserved
                .iter()
                .any(|r| overlaps(r.start().0, r.start().0 + r.len()))
            || plan
                .modules
                .iter()
                .any(|m| m.layout.pages.iter().any(|r| overlaps(r.start, r.end)))
        {
            return Err(Error::Layout);
        }
        Ok(Some(range))
    }
    pub(super) fn workspace(&self) -> usize {
        self.reserved.capacity() * size_of::<ByteRange>()
    }
    pub(super) fn range(
        &self,
        slots: usize,
        plan: &SparseProcessPlan<'_>,
    ) -> Result<Option<ByteRange>, Error> {
        if slots == 0 {
            return Ok(None);
        }
        if slots > MAX_ENTRIES {
            return Err(Error::Limit);
        }
        let range =
            ByteRange::new(self.base, slots as u64 * ENTRY_STRIDE).map_err(|_| Error::Layout)?;
        let end = range.start().0 + range.len();
        if end > 1 << 47 {
            return Err(Error::Layout);
        }
        let overlaps = |start, stop| self.base.0 < stop && start < end;
        if self
            .reserved
            .iter()
            .any(|r| overlaps(r.start().0, r.start().0 + r.len()))
            || plan
                .modules
                .iter()
                .any(|m| m.layout.pages.iter().any(|r| overlaps(r.start, r.end)))
        {
            return Err(Error::Layout);
        }
        Ok(Some(range))
    }
}
pub(super) fn unused_layout() -> Layout {
    Layout {
        base: GuestVa(16),
        reserved: Vec::new(),
        deferred: None,
    }
}
/// Borrowed token and its exact issuing catalog. Token alone carries no callable
/// authority; concrete catalogs additionally validate its generation.
pub struct Target<'a, R: Resolver> {
    pub(super) owner: &'a R,
    pub(super) token: R::Token,
}
impl<R: Resolver> Target<'_, R> {
    pub fn catalog(&self) -> &R {
        self.owner
    }
    pub fn token(&self) -> R::Token {
        self.token
    }
}
