//! Checked classification of retained dynamic attribute records. Only the two
//! demonstrated library-attribute combinations are admitted; everything else is a
//! typed refusal. Admission relaxes no other gate and assigns no runtime meaning
//! to individual flag bits. See docs/ATTRIBUTE_WEAK_POLICY.md.
use super::linkage::{DeclarationKind, LinkageReport, NamespaceFamily};
use std::fmt;

/// Export-library attribute tag; the high 16 bits name a library export ID.
pub const EXPORT_LIBRARY: u64 = 0x6100_0017;
/// Import-library attribute tag; the high 16 bits name a library import ID.
pub const IMPORT_LIBRARY: u64 = 0x6100_0019;
/// The only admitted export-library flags (bits 0..15).
pub const EXPORT_FLAGS: u16 = 0x1;
/// The only admitted import-library flags (bits 0..15).
pub const IMPORT_FLAGS: u16 = 0x9;
const RESERVED: u64 = 0x0000_ffff_ffff_0000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// Module attribute, standard flag tags or any other retained tag.
    UnsupportedTag,
    /// Bits 16..47 of a library attribute are nonzero.
    ReservedBits,
    /// Flags other than the single admitted value for the direction.
    UnsupportedFlags,
    /// No library declaration of either direction has this ID.
    MissingLibrary,
    /// The ID names only a library of the other direction.
    DirectionConflict,
    /// Several same-direction library declarations share this ID.
    AmbiguousLibrary,
    /// The associated library declaration is not in the newer family.
    UnsupportedFamily,
    /// More than one attribute record names the same library.
    Duplicate,
    Limit,
    Allocation,
}
impl Error {
    /// Stable diagnostic reason code for this refusal.
    pub fn code(self) -> &'static str {
        match self {
            Self::UnsupportedTag => "attribute-tag-unsupported",
            Self::ReservedBits => "attribute-reserved-bits",
            Self::UnsupportedFlags => "attribute-flags-unsupported",
            Self::MissingLibrary => "attribute-library-missing",
            Self::DirectionConflict => "attribute-direction-conflict",
            Self::AmbiguousLibrary => "attribute-library-ambiguous",
            Self::UnsupportedFamily => "attribute-family-unsupported",
            Self::Duplicate => "attribute-duplicate",
            Self::Limit => "attribute-limit",
            Self::Allocation => "attribute-allocation",
        }
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}
impl std::error::Error for Error {}

/// The first refused record, by module and `Metadata::attributes()` index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Refusal {
    pub module_index: usize,
    pub attribute_index: usize,
    pub error: Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// Export-library flags 0x1. Binding is unchanged: exports stay exact-key.
    ExportLibrary,
    /// Import-library flags 0x9. Bit 0x8 is not exercised: a missing provider
    /// still refuses, and no import becomes optional.
    ImportLibrary,
}

/// One admitted record, retained as an unexercised typed obligation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Admitted {
    pub module_index: usize,
    pub attribute_index: usize,
    /// Index into `LinkageReport::declarations()`.
    pub declaration_index: usize,
    pub kind: Kind,
}

/// Admitted records of a whole supplied set, in module and record order.
#[derive(Debug)]
pub struct AttributePlan {
    admitted: Vec<Admitted>,
}
impl AttributePlan {
    /// O(D log D + A log D) time for D library declarations and A records; O(D + A)
    /// memory. Both are bounded by the preflight's declaration limit (16,384).
    pub fn check(report: &LinkageReport<'_>) -> Result<Self, Refusal> {
        let refuse = |module_index, attribute_index, error| Refusal {
            module_index,
            attribute_index,
            error,
        };
        let total = report
            .plan()
            .modules()
            .iter()
            .try_fold(0usize, |sum, m| {
                sum.checked_add(m.metadata().attributes().len())
            })
            .filter(|&n| n <= super::linkage::MAX_DECLARATIONS)
            .ok_or_else(|| refuse(0, 0, Error::Limit))?;
        if total == 0 {
            return Ok(Self {
                admitted: Vec::new(),
            });
        }
        let mut admitted = Vec::new();
        admitted
            .try_reserve_exact(total)
            .map_err(|_| refuse(0, 0, Error::Allocation))?;
        // (module, direction, id, declaration) for every library declaration.
        let mut libraries = Vec::new();
        libraries
            .try_reserve_exact(report.declarations().len())
            .map_err(|_| refuse(0, 0, Error::Allocation))?;
        for (i, d) in report.declarations().iter().enumerate() {
            if matches!(
                d.kind,
                DeclarationKind::LibraryExport | DeclarationKind::LibraryImport
            ) {
                libraries.push((d.module_index, d.kind, d.id, i));
            }
        }
        libraries.sort_unstable();
        // One flag per library declaration: a second record refuses at once.
        let mut seen = Vec::new();
        seen.try_reserve_exact(libraries.len())
            .map_err(|_| refuse(0, 0, Error::Allocation))?;
        seen.resize(libraries.len(), false);
        let find = |module, kind, id| {
            let lo = libraries.partition_point(|&(m, k, i, _)| (m, k, i) < (module, kind, id));
            let hi = libraries.partition_point(|&(m, k, i, _)| (m, k, i) <= (module, kind, id));
            lo..hi
        };
        for (module_index, m) in report.plan().modules().iter().enumerate() {
            for (attribute_index, a) in m.metadata().attributes().iter().enumerate() {
                let refuse = |error| refuse(module_index, attribute_index, error);
                let (kind, other, flags, declaration_kind) = match a.tag {
                    EXPORT_LIBRARY => (
                        DeclarationKind::LibraryExport,
                        DeclarationKind::LibraryImport,
                        EXPORT_FLAGS,
                        Kind::ExportLibrary,
                    ),
                    IMPORT_LIBRARY => (
                        DeclarationKind::LibraryImport,
                        DeclarationKind::LibraryExport,
                        IMPORT_FLAGS,
                        Kind::ImportLibrary,
                    ),
                    _ => return Err(refuse(Error::UnsupportedTag)),
                };
                if a.value & RESERVED != 0 {
                    return Err(refuse(Error::ReservedBits));
                }
                let id = (a.value >> 48) as u16;
                let range = find(module_index, kind, id);
                let slot = match range.len() {
                    1 => range.start,
                    0 if find(module_index, other, id).is_empty() => {
                        return Err(refuse(Error::MissingLibrary));
                    }
                    0 => return Err(refuse(Error::DirectionConflict)),
                    _ => return Err(refuse(Error::AmbiguousLibrary)),
                };
                let declaration_index = libraries[slot].3;
                if report.declarations()[declaration_index].family != NamespaceFamily::Newer {
                    return Err(refuse(Error::UnsupportedFamily));
                }
                if a.value as u16 != flags {
                    return Err(refuse(Error::UnsupportedFlags));
                }
                if std::mem::replace(&mut seen[slot], true) {
                    return Err(refuse(Error::Duplicate));
                }
                admitted.push(Admitted {
                    module_index,
                    attribute_index,
                    declaration_index,
                    kind: declaration_kind,
                });
            }
        }
        Ok(Self { admitted })
    }
    /// Conservative accounted capacity `check` may reserve for this report.
    pub fn workspace_bound(report: &LinkageReport<'_>) -> usize {
        let total: usize = report
            .plan()
            .modules()
            .iter()
            .map(|m| m.metadata().attributes().len())
            .sum();
        if total == 0 {
            return 0;
        }
        report.declarations().len()
            * (size_of::<(usize, DeclarationKind, u16, usize)>() + size_of::<bool>())
            + total * size_of::<Admitted>()
    }
    /// Admitted attribute records in module and record order.
    pub fn admitted(&self) -> &[Admitted] {
        &self.admitted
    }
    /// Accounted vector capacity in bytes, not allocator/RSS cost.
    pub fn workspace(&self) -> usize {
        self.admitted.capacity() * size_of::<Admitted>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::{
        linkage::LinkageReport,
        sparse::Role,
        test_fixtures::{LIB_IN, Spec, bytes, checked, pair},
    };

    const IMPORT: u64 = 1 << 48 | 0x9;
    const EXPORT: u64 = 1 << 48 | 0x1;

    fn check_buffers(buffers: &[Vec<u8>]) -> Result<Vec<(usize, Kind, Vec<u8>)>, Refusal> {
        let plan = checked(buffers);
        let report = LinkageReport::new(&plan, Default::default()).unwrap();
        let bound = AttributePlan::workspace_bound(&report);
        AttributePlan::check(&report).map(|p| {
            assert!(p.workspace() <= bound);
            p.admitted()
                .iter()
                .map(|a| {
                    let d = &report.declarations()[a.declaration_index];
                    assert_eq!(d.module_index, a.module_index);
                    (a.module_index, a.kind, d.name.to_vec())
                })
                .collect()
        })
    }
    fn check(importer: &[(u64, u64)], provider: &[(u64, u64)]) -> Result<Vec<Kind>, Refusal> {
        let mut a = Spec::importer();
        a.attrs = importer.to_vec();
        let mut b = Spec::provider();
        b.attrs = provider.to_vec();
        check_buffers(&pair(&a, &b)).map(|v| v.into_iter().map(|(_, k, _)| k).collect())
    }
    fn refusal(
        module_index: usize,
        attribute_index: usize,
        error: Error,
    ) -> Result<Vec<Kind>, Refusal> {
        Err(Refusal {
            module_index,
            attribute_index,
            error,
        })
    }

    #[test]
    fn exactly_the_two_demonstrated_combinations_are_admitted() {
        let admitted = {
            let mut a = Spec::importer();
            a.attrs = vec![(IMPORT_LIBRARY, IMPORT)];
            let mut b = Spec::provider();
            b.attrs = vec![(EXPORT_LIBRARY, EXPORT)];
            check_buffers(&pair(&a, &b)).unwrap()
        };
        assert_eq!(
            admitted,
            vec![
                (0, Kind::ImportLibrary, b"library".to_vec()),
                (1, Kind::ExportLibrary, b"library".to_vec())
            ]
        );
        // Absent records keep the prior behaviour; nothing is admitted or refused.
        assert_eq!(check(&[], &[]), Ok(vec![]));
        assert_eq!(
            check(&[(IMPORT_LIBRARY, IMPORT)], &[]),
            Ok(vec![Kind::ImportLibrary])
        );
    }

    #[test]
    fn unknown_tags_bits_and_flag_combinations_refuse() {
        // Module attribute and standard flag tags are never admitted.
        // Inspection groups records by tag, so the index follows tag order.
        for tag in [0x6100_0011, 16, 24, 30, 0x6fff_fffb] {
            assert_eq!(
                check(&[(IMPORT_LIBRARY, IMPORT), (tag, 0)], &[]),
                refusal(0, usize::from(tag > IMPORT_LIBRARY), Error::UnsupportedTag),
                "{tag:#x}"
            );
        }
        for bit in 16..48 {
            assert_eq!(
                check(&[(IMPORT_LIBRARY, IMPORT | 1 << bit)], &[]),
                refusal(0, 0, Error::ReservedBits),
                "{bit}"
            );
            assert_eq!(
                check(&[], &[(EXPORT_LIBRARY, EXPORT | 1 << bit)]),
                refusal(1, 0, Error::ReservedBits),
                "{bit}"
            );
        }
        // Every single-bit change, zero flags and the other direction's value.
        for flags in (0..16).map(|b| 1u64 << b).chain([0, 0x1f, 0xffff]) {
            if IMPORT_FLAGS as u64 ^ flags != IMPORT_FLAGS as u64 {
                assert_eq!(
                    check(
                        &[(IMPORT_LIBRARY, 1 << 48 | (IMPORT_FLAGS as u64 ^ flags))],
                        &[]
                    ),
                    refusal(0, 0, Error::UnsupportedFlags),
                    "import {flags:#x}"
                );
            }
            if EXPORT_FLAGS as u64 ^ flags != EXPORT_FLAGS as u64 {
                assert_eq!(
                    check(
                        &[],
                        &[(EXPORT_LIBRARY, 1 << 48 | (EXPORT_FLAGS as u64 ^ flags))]
                    ),
                    refusal(1, 0, Error::UnsupportedFlags),
                    "export {flags:#x}"
                );
            }
        }
        assert_eq!(
            check(&[(IMPORT_LIBRARY, 1 << 48 | 0x1)], &[]),
            refusal(0, 0, Error::UnsupportedFlags)
        );
        assert_eq!(
            check(&[], &[(EXPORT_LIBRARY, 1 << 48 | 0x9)]),
            refusal(1, 0, Error::UnsupportedFlags)
        );
    }

    #[test]
    fn association_conflicts_refuse_at_the_first_offending_record() {
        // Orphan ID in either direction.
        assert_eq!(
            check(&[(IMPORT_LIBRARY, 5 << 48 | 0x9)], &[]),
            refusal(0, 0, Error::MissingLibrary)
        );
        assert_eq!(
            check(&[], &[(EXPORT_LIBRARY, 5 << 48 | 0x1)]),
            refusal(1, 0, Error::MissingLibrary)
        );
        // An ID that names only a library of the other direction.
        assert_eq!(
            check(&[], &[(IMPORT_LIBRARY, IMPORT)]),
            refusal(1, 0, Error::DirectionConflict)
        );
        assert_eq!(
            check(&[(EXPORT_LIBRARY, EXPORT)], &[]),
            refusal(0, 0, Error::DirectionConflict)
        );
        // Two records for one library, even with equal values, refuse at the
        // second record, before a later record of another refused kind.
        assert_eq!(
            check(&[(IMPORT_LIBRARY, IMPORT), (IMPORT_LIBRARY, IMPORT)], &[]),
            refusal(0, 1, Error::Duplicate)
        );
        assert_eq!(
            check(
                &[
                    (IMPORT_LIBRARY, IMPORT),
                    (IMPORT_LIBRARY, IMPORT),
                    (0x6fff_fffb, 0)
                ],
                &[]
            ),
            refusal(0, 1, Error::Duplicate)
        );
        // An earlier module's refusal is reported before a later module's.
        assert_eq!(
            check(&[(IMPORT_LIBRARY, 5 << 48 | 0x9)], &[(0x6100_0011, 0)]),
            refusal(0, 0, Error::MissingLibrary)
        );
        // Two same-direction declarations sharing an ID (here legacy and newer)
        // are refused by inspection before classification; `AmbiguousLibrary`
        // stays a defensive refusal. A legacy-only library is an unsupported family.
        let mut a = Spec::importer();
        a.attrs = vec![(IMPORT_LIBRARY, IMPORT)];
        a.names.push((0x6100_0015, 1, 7, b"library".to_vec()));
        let mixed = bytes(&a, Role::Main);
        assert!(
            crate::container::sparse::SparseProcessPlan::new(
                &[crate::container::sparse::ModuleInput {
                    bytes: &mixed,
                    placement: crate::container::sparse::ModulePlacement {
                        ordinal: 0,
                        role: Role::Main,
                        bias: 0,
                    },
                }],
                nw_memory::Backend::Model,
                Default::default(),
            )
            .is_err()
        );
        let mut a = Spec::importer();
        a.attrs = vec![(IMPORT_LIBRARY, IMPORT)];
        for n in &mut a.names {
            if n.0 == LIB_IN {
                n.0 = 0x6100_0015;
            }
        }
        assert_eq!(
            check_buffers(&[bytes(&a, Role::Main)]).unwrap_err().error,
            Error::UnsupportedFamily
        );
        // Zero attributes with non-empty declarations reserve zero workspace.
        let mut no_attrs = Spec::importer();
        no_attrs.attrs.clear();
        let no_attrs_buf = [bytes(&no_attrs, Role::Main)];
        let plan = checked(&no_attrs_buf);
        let report = LinkageReport::new(&plan, Default::default()).unwrap();
        assert!(!report.declarations().is_empty());
        assert_eq!(AttributePlan::workspace_bound(&report), 0);
        let empty = AttributePlan::check(&report).unwrap();
        assert!(empty.admitted().is_empty());
        assert_eq!(empty.workspace(), 0);
        // Multiple distinct valid library declarations and records in one module.
        let mut multi = Spec::importer();
        multi.names.push((LIB_IN, 2, 7, b"otherlib".to_vec()));
        multi.attrs = vec![(IMPORT_LIBRARY, IMPORT), (IMPORT_LIBRARY, 2 << 48 | 0x9)];
        assert_eq!(
            check_buffers(&[bytes(&multi, Role::Main)]).unwrap(),
            vec![
                (0, Kind::ImportLibrary, b"library".to_vec()),
                (0, Kind::ImportLibrary, b"otherlib".to_vec()),
            ]
        );
    }
}
