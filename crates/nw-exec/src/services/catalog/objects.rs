//! Qualified data objects a catalog owns (#130). Their semantics and sources
//! are in docs/RUNTIME_DATA_IMPORTS.md. The catalog never invents an initial
//! value: every byte comes from an explicit caller input.
use super::super::{MAX_NAME, ProviderKey};
use nw_loader::container::{
    linkage::is_nid,
    sparse::linked::services::{Error, ObjectDecl, ObjectInit},
};

/// Size of the stack-protector guard: FreeBSD's `long __stack_chk_guard[8]`.
pub const GUARD_BYTES: usize = 64;
/// Longest accepted explicit `argv[0]`, before taking its basename.
pub const MAX_ARGV0: usize = 4096;

/// A data object kind with an established semantic source.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum DataObject {
    /// The process stack-protector guard: 64 writable bytes, 8-byte aligned,
    /// filled from an explicit random source with a nonzero first word.
    StackGuard,
    /// The BSD process-name pointer: one writable guest pointer to the
    /// NUL-terminated basename of an explicit `argv[0]` in the same region.
    ProcessName,
}
impl DataObject {
    pub const ALL: [Self; 2] = [Self::StackGuard, Self::ProcessName];
    /// The stable manifest name, which is the variant name.
    pub fn name(self) -> &'static str {
        match self {
            Self::StackGuard => "StackGuard",
            Self::ProcessName => "ProcessName",
        }
    }
    pub fn from_name(name: &[u8]) -> Option<Self> {
        Self::ALL.into_iter().find(|o| o.name().as_bytes() == name)
    }
}

/// Explicit initial values. Absent values refuse the objects that need them;
/// nothing is defaulted, zero-filled or derived from names or inputs.
#[derive(Clone, Copy, Debug, Default)]
pub struct ObjectValues<'a> {
    /// Random guard bytes from a source the caller records. The first
    /// eight bytes must not all be zero (FreeBSD treats a zero word as unset).
    pub guard: Option<&'a [u8; GUARD_BYTES]>,
    /// The process's explicit `argv[0]`. The process name is the part after
    /// its last `/`, as the FreeBSD CRT sets it; it must contain no NUL.
    pub argv0: Option<&'a [u8]>,
}

/// The catalog's validated objects: exported declarations in key order, then
/// the internal name string when a process-name object exists.
pub(super) struct Objects {
    keys: Vec<(ProviderKey<'static>, DataObject)>,
    guard: [u8; GUARD_BYTES],
    /// The basename followed by one NUL; empty without a process-name object.
    name: Vec<u8>,
}
impl Default for Objects {
    fn default() -> Self {
        Self {
            keys: Vec::new(),
            guard: [0; GUARD_BYTES],
            name: Vec::new(),
        }
    }
}
impl Objects {
    /// O(K log K) for K <= 2 entries plus O(A) for an `argv0` of A bytes.
    /// Refusals: `Limit` for too many entries or an overlong `argv0`;
    /// `Identity` for an invalid key or a second identity of one kind or key;
    /// `Unsupported` for a missing, zero-word or NUL-containing initial value.
    pub(super) fn new(
        entries: &[(ProviderKey<'static>, DataObject)],
        values: ObjectValues<'_>,
    ) -> Result<Self, Error> {
        if entries.len() > DataObject::ALL.len() {
            return Err(Error::Limit);
        }
        let mut keys = super::reserve(entries.len())?;
        keys.extend_from_slice(entries);
        if keys.iter().any(|(k, _)| {
            !(1..=MAX_NAME).contains(&k.module.len())
                || !(1..=MAX_NAME).contains(&k.library.len())
                || !is_nid(k.nid)
        }) {
            return Err(Error::Identity);
        }
        keys.sort_unstable_by_key(|(_, o)| *o);
        if keys.windows(2).any(|p| p[0].1 == p[1].1) {
            return Err(Error::Identity);
        }
        keys.sort_unstable_by_key(|(k, _)| *k);
        if keys.windows(2).any(|p| p[0].0 == p[1].0) {
            return Err(Error::Identity);
        }
        let mut objects = Self {
            keys,
            ..Self::default()
        };
        for &(_, object) in &objects.keys {
            match object {
                DataObject::StackGuard => {
                    let guard = values.guard.ok_or(Error::Unsupported)?;
                    if guard[..8] == [0; 8] {
                        return Err(Error::Unsupported);
                    }
                    objects.guard = *guard;
                }
                DataObject::ProcessName => {
                    let argv0 = values.argv0.ok_or(Error::Unsupported)?;
                    if argv0.len() > MAX_ARGV0 {
                        return Err(Error::Limit);
                    }
                    if argv0.contains(&0) {
                        return Err(Error::Unsupported);
                    }
                    let start = argv0.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
                    let base = &argv0[start..];
                    objects.name = super::reserve(base.len() + 1)?;
                    objects.name.extend_from_slice(base);
                    objects.name.push(0);
                }
            }
        }
        Ok(objects)
    }
    /// Accounted bytes of the owned tables and the name string.
    pub(super) fn workspace(&self) -> usize {
        self.keys.capacity() * size_of::<(ProviderKey<'static>, DataObject)>()
            + self.name.capacity()
    }
    pub(super) fn exported(&self) -> usize {
        self.keys.len()
    }
    pub(super) fn count(&self) -> usize {
        self.keys.len() + usize::from(!self.name.is_empty())
    }
    pub(super) fn decl(&self, index: usize) -> Option<ObjectDecl<'_>> {
        let name_slot = self.keys.len();
        if index == name_slot && !self.name.is_empty() {
            return Some(ObjectDecl {
                size: self.name.len() as u64,
                align: 1,
                init: ObjectInit::Bytes(&self.name),
            });
        }
        Some(match self.keys.get(index)?.1 {
            DataObject::StackGuard => ObjectDecl {
                size: GUARD_BYTES as u64,
                align: 8,
                init: ObjectInit::Bytes(&self.guard),
            },
            DataObject::ProcessName => ObjectDecl {
                size: 8,
                align: 8,
                init: ObjectInit::Pointer {
                    target: name_slot,
                    offset: 0,
                },
            },
        })
    }
    /// The slot of an exact key; `VersionMismatch` when only another version
    /// of the same module, library and NID exists. O(K) for K <= 2 entries.
    pub(super) fn find(&self, key: ProviderKey<'_>) -> Result<Option<usize>, Error> {
        match self.keys.binary_search_by(|(k, _)| k.cmp(&key)) {
            Ok(slot) => Ok(Some(slot)),
            Err(_)
                if self.keys.iter().any(|(k, _)| {
                    (k.module, k.library, k.nid) == (key.module, key.library, key.nid)
                }) =>
            {
                Err(Error::VersionMismatch)
            }
            Err(_) => Ok(None),
        }
    }
    /// Whether this exact key names an object. Used for guest conflicts.
    pub(super) fn claims(&self, key: ProviderKey<'_>) -> bool {
        self.find(key).is_ok_and(|s| s.is_some())
    }
    pub(super) fn object(&self, slot: usize) -> Option<DataObject> {
        self.keys.get(slot).map(|(_, o)| *o)
    }
}

#[cfg(test)]
mod tests;
