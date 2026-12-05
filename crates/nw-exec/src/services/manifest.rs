//! Strict, bounded private provider manifest (#128). It selects existing
//! implemented services by stable name and declares exact dependency coverage;
//! it never contains behavior. See docs/DEPENDENCY_COVERAGE.md for the syntax.
//!
//! Keys in a built `Catalog` are `'static`, so the manifest text must be too.
//! A caller that reads a manifest at run time leaks exactly one bounded buffer
//! (at most `MAX_MANIFEST_BYTES`) for the process lifetime: the catalog and its
//! linked image keep borrowing those bytes until the process exits.
mod system;
pub use system::{SystemManifestError, parse_system_modules};

use super::{
    MAX_NAME, MAX_PROVIDERS, ProviderKey, Registry, RegistryError, Service,
    catalog::{Catalog, Coverage, DataObject, ElfCoverage, GuestNeeded, ObjectValues},
};
use nw_loader::container::{linkage::is_nid, sparse::linked::services::Error};
use std::{fmt, ops::Range};

/// Largest accepted manifest, checked before any parsing or allocation.
pub const MAX_MANIFEST_BYTES: usize = 1 << 20;
/// Most lines, including comments and blank lines.
pub const MAX_MANIFEST_LINES: usize = 65_536;

/// Why one line was refused. Carries no manifest bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// A byte other than printable ASCII, space or tab (CR only before LF).
    Encoding,
    /// An unknown directive.
    Directive,
    /// Wrong number of fields for the directive.
    Arity,
    /// An unknown service or data object name.
    Service,
    /// An empty or overlong module, library or SONAME.
    Name,
    /// A version that is not `0x` followed by one to four hex digits.
    Version,
    /// A module identifier that is not `0x` followed by one to eight hex digits.
    Identifier,
    /// A NID that is not 11 identity-alphabet bytes.
    Nid,
    /// The same key, coverage, SONAME or association as an earlier line.
    Duplicate,
    /// A byte, line, entry or association limit.
    Limit,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManifestError {
    /// 1-based line number, or 0 for the whole-manifest byte limit.
    Line { line: usize, refusal: Refusal },
    /// The parsed manifest violated a catalog construction rule.
    Catalog(Error),
}
impl ManifestError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Line { .. } => "manifest-refused",
            Self::Catalog(_) => "catalog-refused",
        }
    }
}
impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Line { line, refusal } => {
                write!(f, "{} at line {line}: {refusal:?}", self.code())
            }
            Self::Catalog(e) => write!(f, "{}: {e:?}", self.code()),
        }
    }
}
impl std::error::Error for ManifestError {}

fn refuse(line: usize, refusal: Refusal) -> ManifestError {
    ManifestError::Line { line, refusal }
}
/// Lines split on LF and numbered from 1; a final LF does not start another
/// line. One CR immediately before an LF is removed. A CR at the end of a final
/// line without LF is kept, so the encoding check refuses it.
fn lines(text: &'static [u8]) -> impl Iterator<Item = (usize, &'static [u8])> {
    let body = text.strip_suffix(b"\n").unwrap_or(text);
    let unterminated = body.len() == text.len();
    let end = body.as_ptr_range().end;
    body.split(|&b| b == b'\n')
        .filter(move |_| !text.is_empty())
        .enumerate()
        .map(move |(i, line)| {
            let last = line.as_ptr_range().end == end;
            let line = if last && unterminated {
                line
            } else {
                line.strip_suffix(b"\r").unwrap_or(line)
            };
            (i + 1, line)
        })
}
fn tokens(line: &'static [u8]) -> impl Iterator<Item = &'static [u8]> {
    line.split(|&b| b == b' ' || b == b'\t')
        .filter(|t| !t.is_empty())
}
fn name(token: &'static [u8], line: usize) -> Result<&'static [u8], ManifestError> {
    if (1..=MAX_NAME).contains(&token.len()) {
        Ok(token)
    } else {
        Err(refuse(line, Refusal::Name))
    }
}
fn version(token: &[u8], line: usize) -> Result<u16, ManifestError> {
    let digits = token
        .strip_prefix(b"0x")
        .filter(|d| (1..=4).contains(&d.len()))
        .ok_or(refuse(line, Refusal::Version))?;
    digits.iter().try_fold(0u16, |n, &b| {
        let digit = (b as char)
            .to_digit(16)
            .ok_or(refuse(line, Refusal::Version))?;
        // At most four digits, so this cannot overflow.
        Ok(n << 4 | digit as u16)
    })
}
fn reserve<T>(count: usize) -> Result<Vec<T>, ManifestError> {
    super::catalog::reserve(count).map_err(ManifestError::Catalog)
}
/// The earliest line that repeats an earlier entry with an equal key. Sorts in
/// place by (key, line); O(n log n) comparisons, no allocation.
fn duplicate<T, K: Ord>(
    entries: &mut [T],
    key: impl Fn(&T) -> K,
    line: impl Fn(&T) -> usize,
) -> Result<(), ManifestError> {
    entries.sort_unstable_by(|a, b| key(a).cmp(&key(b)).then(line(a).cmp(&line(b))));
    match entries
        .windows(2)
        .filter(|p| key(&p[0]) == key(&p[1]))
        .map(|p| line(&p[1]))
        .min()
    {
        Some(at) => Err(refuse(at, Refusal::Duplicate)),
        None => Ok(()),
    }
}

/// Parse and build a catalog. O(B + N log N) for B manifest bytes and N
/// entries, with names bounded by MAX_NAME bytes per comparison; O(N + A)
/// memory for A ELF associations. The byte cap is checked first; one
/// allocation-free counting pass checks line, entry and association caps before
/// any entry storage is reserved. `workspace` bounds the catalog's own charge.
pub fn parse(text: &'static [u8], workspace: usize) -> Result<Catalog, ManifestError> {
    parse_with(text, workspace, ObjectValues::default())
}
/// As `parse`, with the explicit initial values that `object` directives need
/// (docs/RUNTIME_DATA_IMPORTS.md). An `object` line whose value is absent
/// refuses with `ManifestError::Catalog(Error::Unsupported)`.
pub fn parse_with(
    text: &'static [u8],
    workspace: usize,
    values: ObjectValues<'_>,
) -> Result<Catalog, ManifestError> {
    if text.len() > MAX_MANIFEST_BYTES {
        return Err(refuse(0, Refusal::Limit));
    }
    // Pass 1: encoding, directives and counts only.
    let (mut services, mut modules, mut elf, mut guests, mut associations) = (0, 0, 0, 0, 0usize);
    for (line, bytes) in lines(text) {
        if line > MAX_MANIFEST_LINES {
            return Err(refuse(line, Refusal::Limit));
        }
        if !bytes
            .iter()
            .all(|&b| b == b'\t' || (b' '..=b'~').contains(&b))
        {
            return Err(refuse(line, Refusal::Encoding));
        }
        let mut fields = tokens(bytes);
        let count = match fields.next() {
            None => continue,
            Some(t) if t.starts_with(b"#") => continue,
            Some(b"service" | b"object") => &mut services,
            Some(b"module") => &mut modules,
            Some(b"guest-needed") => &mut guests,
            Some(b"elf") => {
                // Pairs after the SONAME; arity is checked in pass 2.
                associations = associations
                    .checked_add(fields.count().saturating_sub(1) / 2)
                    .ok_or_else(|| refuse(line, Refusal::Limit))?;
                &mut elf
            }
            Some(_) => return Err(refuse(line, Refusal::Directive)),
        };
        *count += 1;
        if *count > MAX_PROVIDERS || associations > MAX_PROVIDERS {
            return Err(refuse(line, Refusal::Limit));
        }
    }
    let mut keys = reserve(services)?;
    let mut coverage = reserve(modules)?;
    let mut sonames: Vec<(&'static [u8], Range<usize>, usize)> = reserve(elf)?;
    let mut pairs = reserve(associations)?;
    let mut needed = reserve(guests)?;
    // Pass 2: exact fields.
    for (line, bytes) in lines(text) {
        let mut fields = tokens(bytes);
        let Some(directive) = fields.next().filter(|t| !t.starts_with(b"#")) else {
            continue;
        };
        let mut next = || fields.next().ok_or(refuse(line, Refusal::Arity));
        match directive {
            b"service" | b"object" => {
                let kind = next()?;
                let service = if directive == b"service" {
                    Kind::Service(Service::from_name(kind).ok_or(refuse(line, Refusal::Service))?)
                } else {
                    Kind::Object(DataObject::from_name(kind).ok_or(refuse(line, Refusal::Service))?)
                };
                let module = name(next()?, line)?;
                let module_version = version(next()?, line)?;
                let library = name(next()?, line)?;
                let library_version = version(next()?, line)?;
                let nid = next()?;
                if !is_nid(nid) {
                    return Err(refuse(line, Refusal::Nid));
                }
                let key = ProviderKey {
                    module,
                    library,
                    nid,
                    module_version,
                    library_version,
                };
                keys.push((key, service, line));
            }
            b"module" => {
                let module = name(next()?, line)?;
                let version = version(next()?, line)?;
                coverage.push((Coverage { module, version }, line));
            }
            b"guest-needed" => {
                let soname = name(next()?, line)?;
                let module = name(next()?, line)?;
                let version = version(next()?, line)?;
                needed.push((
                    GuestNeeded {
                        soname,
                        module,
                        version,
                    },
                    line,
                ));
            }
            // Pass 1 admitted only five directives; this is `elf`.
            _ => {
                let soname = name(next()?, line)?;
                let start = pairs.len();
                while let Some(module) = fields.next() {
                    let module = name(module, line)?;
                    let version =
                        version(fields.next().ok_or(refuse(line, Refusal::Arity))?, line)?;
                    pairs.push((Coverage { module, version }, line));
                }
                if pairs.len() == start {
                    return Err(refuse(line, Refusal::Arity));
                }
                sonames.push((soname, start..pairs.len(), line));
                continue;
            }
        }
        if fields.next().is_some() {
            return Err(refuse(line, Refusal::Arity));
        }
    }
    duplicate(&mut keys, |(k, _, _)| *k, |e| e.2)?;
    duplicate(&mut coverage, |(c, _)| (c.module, c.version), |e| e.1)?;
    duplicate(&mut needed, |(g, _)| g.soname, |e| e.1)?;
    // Associations sort within each entry's own range, so ranges stay valid.
    for (_, range, line) in &sonames {
        duplicate(
            &mut pairs[range.clone()],
            |(c, _)| (c.module, c.version),
            |_| *line,
        )?;
    }
    duplicate(&mut sonames, |(s, _, _)| *s, |e| e.2)?;

    // Services and objects share one key space, so a repeated key above is a
    // duplicate whichever directive each line used.
    let object_lines = keys
        .iter()
        .filter(|(_, kind, _)| matches!(kind, Kind::Object(_)))
        .count();
    let mut objects = reserve(object_lines)?;
    objects.extend(keys.iter().filter_map(|&(key, kind, _)| match kind {
        Kind::Object(object) => Some((key, object)),
        Kind::Service(_) => None,
    }));
    let mut providers = reserve(keys.len() - object_lines)?;
    providers.extend(keys.iter().filter_map(|&(key, kind, _)| match kind {
        Kind::Service(service) => Some(service.provider(key)),
        Kind::Object(_) => None,
    }));
    let registry = Registry::new(&providers).map_err(|e| {
        ManifestError::Catalog(match e {
            RegistryError::TooManyProviders => Error::Limit,
            RegistryError::Allocation => Error::Allocation,
            _ => Error::Identity,
        })
    })?;
    drop(providers);
    let mut handlers = reserve(keys.len() - objects.len())?;
    handlers.extend(keys.iter().filter_map(|&(key, kind, _)| match kind {
        Kind::Service(service) => Some((key, service)),
        Kind::Object(_) => None,
    }));
    drop(keys);
    let mut associated = reserve(pairs.len())?;
    associated.extend(pairs.iter().map(|&(c, _)| c));
    drop(pairs);
    let mut elf = reserve(sonames.len())?;
    elf.extend(sonames.iter().map(|(soname, range, _)| ElfCoverage {
        soname,
        modules: &associated[range.clone()],
    }));
    let mut declared = reserve(coverage.len())?;
    declared.extend(coverage.iter().map(|&(c, _)| c));
    drop(coverage);
    let mut guest = reserve(needed.len())?;
    guest.extend(needed.iter().map(|&(g, _)| g));
    drop(needed);
    Catalog::new(registry, &handlers, &declared, &elf, &guest, workspace)
        .and_then(|catalog| {
            if objects.is_empty() {
                Ok(catalog)
            } else {
                catalog.with_objects(&objects, values, workspace)
            }
        })
        .map_err(ManifestError::Catalog)
}
/// What one `service` or `object` line selects.
#[derive(Clone, Copy)]
enum Kind {
    Service(Service),
    Object(DataObject),
}

#[cfg(test)]
mod tests;
