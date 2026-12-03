//! Scalar-only extension boundary. The loader retains destination authority and
//! always leaves console/extension compatibility unverified.
use super::SparseProcessPlan;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Required,
    Limit,
    Allocation,
    Layout,
    Module,
    Relocation,
    UnsupportedProfile,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    DtpMod64,
    DtpOff64,
    TpOff64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Gate {
    PolicyUnverified,
}
/// A checked request, not a mutation capability. The original word is sampled
/// from private loaded storage before any relocation is applied.
#[derive(Clone, Copy, Debug)]
pub struct Request {
    pub kind: Kind,
    pub current_module: usize,
    pub defining_module: usize,
    pub symbol_offset: u64,
    pub addend: i64,
    pub old_word: u64,
}
/// Extensions may calculate only the admitted TLS scalar. They cannot select
/// write addresses or access private Memory. Implementing this safe trait does
/// not establish semantic readiness; the concrete adapter must prove its facts.
pub trait Resolver {
    /// Called once on the exact owned plan before guest storage exists. Account
    /// retained and temporary capacity before allocation within `workspace`.
    /// Return a conservative peak charge; the loader also checks it against cap.
    fn prepare(&mut self, plan: &SparseProcessPlan<'_>, workspace: usize) -> Result<usize, Error>;
    fn value(&self, request: Request) -> Result<u64, Error>;
}
pub struct NoTls;
impl Resolver for NoTls {
    fn prepare(&mut self, plan: &SparseProcessPlan<'_>, _: usize) -> Result<usize, Error> {
        if plan
            .modules()
            .iter()
            .any(|m| !m.metadata().tls().is_empty())
        {
            Err(Error::Required)
        } else {
            Ok(0)
        }
    }
    fn value(&self, _: Request) -> Result<u64, Error> {
        Err(Error::Required)
    }
}
/// Immutable post-relocation initialized bytes. Zero-fill remains described by
/// the retained source descriptor and exact adapter's static TLS plan.
pub struct Template {
    pub(super) module: usize,
    pub(super) address: nw_memory::GuestVa,
    pub(super) bytes: Vec<u8>,
}
impl Template {
    pub fn module_index(&self) -> usize {
        self.module
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}
