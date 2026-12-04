use super::{
    Declaration, DeclarationKind, Error, NamespaceFamily, Outcome,
    cost::{Owned, Work},
};
use std::cmp::Ordering;

pub(super) fn declaration(tag: u64) -> (NamespaceFamily, DeclarationKind) {
    use DeclarationKind::*;
    match tag {
        0x6100_0043 => (NamespaceFamily::Newer, ModuleExport),
        0x6100_0045 => (NamespaceFamily::Newer, ModuleImport),
        0x6100_0047 => (NamespaceFamily::Newer, LibraryExport),
        0x6100_0049 => (NamespaceFamily::Newer, LibraryImport),
        0x6100_000d => (NamespaceFamily::Legacy, ModuleExport),
        0x6100_000f => (NamespaceFamily::Legacy, ModuleImport),
        0x6100_0013 => (NamespaceFamily::Legacy, LibraryExport),
        0x6100_0015 => (NamespaceFamily::Legacy, LibraryImport),
        1 => (NamespaceFamily::Elf, Needed),
        14 => (NamespaceFamily::Elf, Soname),
        _ => (NamespaceFamily::Other, OriginalFilename),
    }
}
fn digit(b: u8) -> Option<u16> {
    Some(match b {
        b'A'..=b'Z' => u16::from(b - b'A'),
        b'a'..=b'z' => u16::from(b - b'a') + 26,
        b'0'..=b'9' => u16::from(b - b'0') + 52,
        b'+' => 62,
        b'-' => 63,
        _ => return None,
    })
}
pub(super) fn id(s: &[u8]) -> Option<u16> {
    if s.is_empty() || s.len() > 3 || (s.len() > 1 && s[0] == b'A') {
        return None;
    }
    s.iter()
        .try_fold(0u16, |n, &c| n.checked_mul(64)?.checked_add(digit(c)?))
}
/// Whether `s` is a NID as the newer namespace profile requires: exactly 11
/// bytes of the identity alphabet. Shared so providers cannot declare a NID
/// that no decoded identity could ever carry.
pub fn is_nid(s: &[u8]) -> bool {
    s.len() == 11 && s.iter().all(|&b| digit(b).is_some())
}
pub(super) fn scoped(s: &[u8]) -> Option<(&[u8], u16, u16)> {
    if !(15..=19).contains(&s.len()) || s[11] != b'#' || !is_nid(&s[..11]) {
        return None;
    }
    let mut fields = s[12..].split(|&b| b == b'#');
    let lib = id(fields.next()?)?;
    let module = id(fields.next()?)?;
    if fields.next().is_some() {
        return None;
    }
    Some((&s[..11], lib, module))
}
#[derive(Clone, Copy)]
pub struct Identity<'a> {
    pub family: NamespaceFamily,
    pub module: &'a [u8],
    pub library: &'a [u8],
    pub nid: &'a [u8],
    pub kind: u8,
    pub module_version: u16,
    pub library_version: u16,
    // Supplied-set name ranks: equal ranks iff equal name bytes, in byte order.
    module_rank: u32,
    library_rank: u32,
}
impl Identity<'_> {
    /// Supplied-set module/library name ranks and versions of this identity.
    pub(super) fn scope(&self) -> (u32, u16, u32, u16) {
        (
            self.module_rank,
            self.module_version,
            self.library_rank,
            self.library_version,
        )
    }
    // All shortened keys are prefixes of the full sort key.
    pub(super) fn compare(self, b: Self, mode: Match, w: &mut Work) -> Result<Ordering, Error> {
        let family = self.family.cmp(&b.family);
        if !family.is_eq() {
            return Ok(family);
        }
        let names = (self.module_rank, self.library_rank).cmp(&(b.module_rank, b.library_rank));
        if !names.is_eq() {
            return Ok(names);
        }
        let nid = w.compare(self.nid, b.nid)?;
        if !nid.is_eq() {
            return Ok(nid);
        }
        if mode == Match::WithoutKind {
            return Ok(Ordering::Equal);
        }
        let kind = self.kind.cmp(&b.kind);
        if !kind.is_eq() || mode == Match::WithoutVersions {
            return Ok(kind);
        }
        Ok((self.module_version, self.library_version).cmp(&(b.module_version, b.library_version)))
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Match {
    Exact,
    WithoutVersions,
    WithoutKind,
}
pub(super) fn decode<'a>(
    name: &'a [u8],
    module: usize,
    kind: u8,
    defined: bool,
    declarations: &[Declaration<'a>],
    index: &Owned<(usize, u32)>,
) -> Result<Identity<'a>, Outcome> {
    let (nid, lib, mid) = scoped(name).ok_or(Outcome::UnsupportedIdentity)?;
    let lookup = |kind, id| {
        index
            .binary_search_by_key(&(module, kind, id), |&(i, _)| {
                let d = &declarations[i];
                (d.module_index, d.kind, d.id)
            })
            .ok()
            .map(|i| (&declarations[index[i].0], index[i].1))
    };
    let (mk, lk) = if defined {
        (
            DeclarationKind::ModuleExport,
            DeclarationKind::LibraryExport,
        )
    } else {
        (
            DeclarationKind::ModuleImport,
            DeclarationKind::LibraryImport,
        )
    };
    let (m, module_rank) = lookup(mk, mid).ok_or(Outcome::MissingDeclaration)?;
    let (l, library_rank) = lookup(lk, lib).ok_or(Outcome::MissingDeclaration)?;
    if m.family != NamespaceFamily::Newer || l.family != NamespaceFamily::Newer {
        return Err(Outcome::UnsupportedFamily);
    }
    Ok(Identity {
        family: NamespaceFamily::Newer,
        module: m.name,
        library: l.name,
        nid,
        kind,
        module_version: m.version,
        library_version: l.version,
        module_rank,
        library_rank,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_u16_id_round_trips_an_independent_minimal_oracle() {
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+-";
        for value in 0..=u16::MAX {
            let mut n = usize::from(value);
            let mut encoded = Vec::new();
            loop {
                encoded.push(alphabet[n % 64]);
                n /= 64;
                if n == 0 {
                    break;
                }
            }
            encoded.reverse();
            assert_eq!(id(&encoded), Some(value));
            let mut nonminimal = vec![b'A'];
            nonminimal.extend_from_slice(&encoded);
            assert_eq!(id(&nonminimal), None);
        }
        assert_eq!(id(b"P--"), Some(u16::MAX));
        assert_eq!(id(b"QAA"), None);
        assert_eq!(
            scoped(b"ABCDEFGHIJK#A#P--"),
            Some((b"ABCDEFGHIJK".as_slice(), 0, u16::MAX))
        );
    }
}
