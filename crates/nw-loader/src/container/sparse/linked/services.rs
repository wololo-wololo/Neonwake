//! Non-executing service entry identities. No host code pointer or memory access.
use super::{SparseProcessPlan, reserve};
use crate::container::binding::{DEFERRED_STRIDE, MAX_DEFERRED};
use crate::container::linkage::{Definition, Identity, LinkageReport, NamespaceFamily, Outcome};
use nw_memory::{ByteRange, GuestVa};

pub const MAX_ENTRIES: usize = 4096;
pub const ENTRY_STRIDE: u64 = 16;
/// Most object declarations one resolver may supply (docs/RUNTIME_DATA_IMPORTS.md).
pub const MAX_OBJECTS: usize = 64;
/// Most declared object bytes, including alignment padding, before page rounding.
pub const MAX_OBJECT_BYTES: u64 = 64 << 10;
/// Largest accepted object alignment.
pub const MAX_OBJECT_ALIGN: u64 = 4096;
/// One owned storage declaration in a resolver's object region. The loader lays
/// declarations out in index order and gives them no meaning: the resolver owns
/// the semantics and provenance of every initial byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ObjectDecl<'a> {
    pub size: u64,
    pub align: u64,
    pub init: ObjectInit<'a>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObjectInit<'a> {
    /// Exactly `size` initial bytes.
    Bytes(&'a [u8]),
    /// One little-endian guest pointer (`size` 8, alignment at least 8) to byte
    /// `offset` (below that declaration's size) of declaration `target` in the
    /// same region. Never a host address.
    Pointer { target: usize, offset: u64 },
}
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
    /// Object declarations in region order; none by default.
    fn object_count(&self) -> usize {
        0
    }
    /// Declaration `index`, or `None` outside `0..object_count()`.
    fn object(&self, _index: usize) -> Option<ObjectDecl<'_>> {
        None
    }
    /// The exported declaration for an exact identity of kind `OBJECT`. A
    /// resolver without objects exports none.
    fn find_object(&self, _identity: Identity<'_>) -> Result<Option<Self::Token>, Error> {
        Ok(None)
    }
    /// The declaration index of a token issued by `find_object` of this exact
    /// resolver. Tokens of another resolver or of a service refuse.
    fn object_index(&self, _token: Self::Token) -> Result<usize, Error> {
        Err(Error::Identity)
    }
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
    /// Of `resolver_symbols`, those whose token the caller's class accepts
    /// (see [`summarize_classified`]); 0 from [`summarize`].
    pub classified_resolver_symbols: usize,
    /// Strong `OBJECT` requirements without a guest candidate that the strict
    /// policy binds to a resolver object declaration.
    pub object_symbols: usize,
}
/// One pass over dependencies and symbols: O(D·s + S·f) for D dependency
/// records with `supplies` cost s and S symbols with `find` cost f. No
/// allocation; a `find` error counts the row as unresolved rather than failing.
pub fn summarize<R: Resolver>(
    report: &LinkageReport<'_>,
    resolver: &R,
    guests: &R::Guests<'_>,
) -> Summary {
    summarize_classified(report, resolver, guests, |_| false)
}
/// [`summarize`], also counting in `classified_resolver_symbols` each
/// resolver-bound requirement whose token `class` accepts. Same cost, plus
/// one `class` call per bound requirement.
pub fn summarize_classified<R: Resolver>(
    report: &LinkageReport<'_>,
    resolver: &R,
    guests: &R::Guests<'_>,
    mut class: impl FnMut(R::Token) -> bool,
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
        // Mirrors BindingPlan::bind_objects: strong missing objects only, with
        // a valid token and an importer size of 0 or exactly the declaration's.
        // A claimed object that the link would refuse counts as unresolved.
        if let Some(identity) = object_candidate(req)
            && let Ok(Some(token)) = resolver.find_object(identity)
        {
            let fits = resolver
                .object_index(token)
                .ok()
                .and_then(|slot| resolver.object(slot))
                .is_some_and(|d| req.source.size == 0 || req.source.size == d.size);
            if fits {
                summary.object_symbols += 1;
            } else {
                summary.unresolved_symbols += 1;
            }
            continue;
        }
        let bound = if (req.outcome == Outcome::MissingProvider || weak)
            && matches!(req.source.kind, 0 | 2)
        {
            req.identity
                .filter(|i| i.family == NamespaceFamily::Newer)
                .and_then(|i| resolver.find(i).ok().flatten())
        } else {
            None
        };
        if let Some(token) = bound {
            summary.resolver_symbols += 1;
            summary.classified_resolver_symbols += usize::from(class(token));
            summary.weak_resolver_symbols += usize::from(weak);
        } else {
            summary.unresolved_symbols += 1;
        }
    }
    summary
}
/// The exact identity of a strong, undefined `OBJECT` requirement that no
/// supplied guest provides, or `None`. Weak object references stay refused.
pub(in crate::container) fn object_candidate<'a>(
    req: &crate::container::linkage::SymbolRequirement<'a>,
) -> Option<Identity<'a>> {
    (req.definition == Definition::Undefined
        && req.outcome == Outcome::MissingProvider
        && req.source.kind == 1)
        .then_some(req.identity)
        .flatten()
        .filter(|i| i.family == NamespaceFamily::Newer)
}
/// A checked object region and the declarations used for its layout, binding,
/// and initialization.
pub(in crate::container) struct Region<'a> {
    pub range: ByteRange,
    pub offsets: Vec<u64>,
    pub declarations: Vec<ObjectDecl<'a>>,
}
/// Explicit future stack/TLS/other reservations. These are retained layout
/// declarations, not allocated backing. Later runtime placement must honor them.
pub struct Layout {
    base: GuestVa,
    reserved: Vec<ByteRange>,
    objects: Option<GuestVa>,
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
            objects: None,
            deferred: None,
        })
    }
    /// Select the explicit base of the resolver object region. It must be
    /// nonzero and `LAYOUT_PAGE` aligned; overlap is checked when linking,
    /// against module pages, reserved regions and the service entries.
    pub fn with_objects(mut self, base: GuestVa) -> Result<Self, Error> {
        if base.0 == 0 || !base.0.is_multiple_of(super::super::LAYOUT_PAGE) {
            return Err(Error::Layout);
        }
        self.objects = Some(base);
        Ok(self)
    }
    pub fn object_base(&self) -> Option<GuestVa> {
        self.objects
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
    /// pages, the service entries, the object region and every reservation.
    /// O(R + P).
    pub(super) fn deferred_range(
        &self,
        rows: usize,
        plan: &SparseProcessPlan<'_>,
        services: Option<ByteRange>,
        objects: Option<ByteRange>,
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
            || objects.is_some_and(|r| overlaps(r.start().0, r.start().0 + r.len()))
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
    /// Validate and lay out every resolver object declaration in index order.
    /// `Ok(None)` when the resolver declares none or no object base was
    /// selected; binding an object then refuses with `Layout`. O(J) for J
    /// declarations, with the count and byte caps checked before allocation.
    pub(super) fn objects<'r, R: Resolver>(
        &self,
        resolver: &'r R,
        count: usize,
        plan: &SparseProcessPlan<'_>,
        services: Option<ByteRange>,
    ) -> Result<Option<Region<'r>>, Error> {
        if count > MAX_OBJECTS {
            return Err(Error::Limit);
        }
        let Some(base) = self.objects.filter(|_| count > 0) else {
            return Ok(None);
        };
        let mut offsets = reserve(count).map_err(|_| Error::Allocation)?;
        let mut declarations = reserve(count).map_err(|_| Error::Allocation)?;
        let mut used = 0u64;
        for index in 0..count {
            let d = resolver.object(index).ok_or(Error::Identity)?;
            if d.size == 0 || !d.align.is_power_of_two() || d.align > MAX_OBJECT_ALIGN {
                return Err(Error::Layout);
            }
            match d.init {
                ObjectInit::Bytes(bytes) if bytes.len() as u64 == d.size => {}
                ObjectInit::Pointer { target, .. }
                    if d.size == 8 && d.align >= 8 && target != index && target < count => {}
                _ => return Err(Error::Layout),
            }
            let offset = used
                .checked_next_multiple_of(d.align)
                .filter(|o| *o <= MAX_OBJECT_BYTES)
                .ok_or(Error::Limit)?;
            used = offset
                .checked_add(d.size)
                .filter(|end| *end <= MAX_OBJECT_BYTES)
                .ok_or(Error::Limit)?;
            offsets.push(offset);
            declarations.push(d);
        }
        for declaration in &declarations {
            if let ObjectInit::Pointer { target, offset } = declaration.init
                && offset >= declarations[target].size
            {
                return Err(Error::Layout);
            }
        }
        let len = used.next_multiple_of(super::super::LAYOUT_PAGE);
        let range = ByteRange::new(base, len).map_err(|_| Error::Layout)?;
        let end = range.start().0 + range.len();
        if end > 1 << 47 {
            return Err(Error::Layout);
        }
        let overlaps = |start: u64, stop: u64| base.0 < stop && start < end;
        if self
            .reserved
            .iter()
            .chain(&services)
            .any(|r| overlaps(r.start().0, r.start().0 + r.len()))
            || plan
                .modules
                .iter()
                .any(|m| m.layout.pages.iter().any(|r| overlaps(r.start, r.end)))
        {
            return Err(Error::Layout);
        }
        Ok(Some(Region {
            range,
            offsets,
            declarations,
        }))
    }
}
pub(super) fn unused_layout() -> Layout {
    Layout {
        base: GuestVa(16),
        reserved: Vec::new(),
        objects: None,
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
