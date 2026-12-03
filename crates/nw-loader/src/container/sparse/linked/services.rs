//! Non-executing service entry identities. No host code pointer or memory access.
use super::{SparseProcessPlan, reserve};
use crate::container::linkage::{Declaration, Identity, LinkageReport};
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
    fn slots(&self) -> usize;
    fn workspace_bound(&self) -> usize;
    fn find(&self, identity: Identity<'_>) -> Result<Option<Self::Token>, Error>;
    fn index(&self, token: Self::Token) -> Result<usize, Error>;
    fn supplies(&self, declaration: &Declaration<'_>) -> bool;
    /// Validate the complete supplied guest set against the catalog's ownership
    /// policy. This is separate from looking up a missing symbol.
    fn check_guests(&self, report: &LinkageReport<'_>) -> Result<(), Error>;
}
pub struct NoServices;
impl Resolver for NoServices {
    type Token = ();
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
    fn supplies(&self, _: &Declaration<'_>) -> bool {
        false
    }
    fn check_guests(&self, _: &LinkageReport<'_>) -> Result<(), Error> {
        Ok(())
    }
}
/// Explicit future stack/TLS/other reservations. These are retained layout
/// declarations, not allocated backing. Later runtime placement must honor them.
pub struct Layout {
    base: GuestVa,
    reserved: Vec<ByteRange>,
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
        })
    }
    pub fn reserved_regions(&self) -> &[ByteRange] {
        &self.reserved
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
