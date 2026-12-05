//! Explicit activation IDs for the exact retained provider catalog.
use super::{ManifestError, Refusal, lines, name, refuse, reserve, tokens, version};
use crate::services::{
    catalog::{Catalog, Coverage},
    modules::{MAX_SYSTEM_MODULES, ModuleError, SystemModule, SystemModules},
};

/// Redacted syntax or exact-catalog qualification failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SystemManifestError {
    Syntax(ManifestError),
    Table(ModuleError),
}
impl SystemManifestError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Syntax(_) => "system-modules-manifest-refused",
            Self::Table(e) => e.code(),
        }
    }
}
impl From<ManifestError> for SystemManifestError {
    fn from(e: ManifestError) -> Self {
        Self::Syntax(e)
    }
}

/// Parse `system-module 0xID module-name 0xVERSION` records and qualify them
/// against this exact catalog. No image loading or implicit ID defaults.
/// Two passes cap bytes, lines and entries before allocating.
/// `O(B + S log S + S log C)` time, O(S) temporary storage; names have the manifest name cap.
/// As for the provider manifest, callers retain one bounded static buffer.
pub fn parse_system_modules(
    text: &'static [u8],
    catalog: &Catalog,
) -> Result<SystemModules, SystemManifestError> {
    if text.len() > super::MAX_MANIFEST_BYTES {
        return Err(refuse(0, Refusal::Limit).into());
    }
    let mut count = 0;
    for (line, bytes) in lines(text) {
        if line > super::MAX_MANIFEST_LINES {
            return Err(refuse(line, Refusal::Limit).into());
        }
        if !bytes
            .iter()
            .all(|&b| b == b'\t' || (b' '..=b'~').contains(&b))
        {
            return Err(refuse(line, Refusal::Encoding).into());
        }
        match tokens(bytes).next() {
            None => continue,
            Some(t) if t.starts_with(b"#") => continue,
            Some(b"system-module") => {}
            _ => return Err(refuse(line, Refusal::Directive).into()),
        }
        count += 1;
        if count > MAX_SYSTEM_MODULES {
            return Err(refuse(line, Refusal::Limit).into());
        }
    }
    let mut entries = reserve(count)?;
    for (line, bytes) in lines(text) {
        let mut fields = tokens(bytes);
        if fields.next().filter(|t| !t.starts_with(b"#")).is_none() {
            continue;
        }
        let mut next = || fields.next().ok_or(refuse(line, Refusal::Arity));
        let digits = next()?
            .strip_prefix(b"0x")
            .filter(|d| (1..=8).contains(&d.len()))
            .ok_or(refuse(line, Refusal::Identifier))?;
        let id = digits.iter().try_fold(0u32, |n, &b| {
            (b as char)
                .to_digit(16)
                .map(|d| (n << 4) | d)
                .ok_or(refuse(line, Refusal::Identifier))
        })?;
        let module = name(next()?, line)?;
        let version = version(next()?, line)?;
        if fields.next().is_some() {
            return Err(refuse(line, Refusal::Arity).into());
        }
        entries.push(SystemModule {
            id,
            coverage: Coverage { module, version },
        });
    }
    SystemModules::new(catalog, &entries).map_err(SystemManifestError::Table)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn catalog() -> Catalog {
        super::super::parse(
            b"module test 0x1\nservice ThreadSelf test 0x1 lib 0x1 service0000\n",
            1 << 20,
        )
        .unwrap()
    }
    #[test]
    fn system_module_manifest_exact_coverage_and_syntax() {
        let c = catalog();
        let mut t =
            parse_system_modules(b"# IDs\r\nsystem-module 0xFFFFFFFF test 0x1\r\n", &c).unwrap();
        assert!(t.issued_by(&c));
        assert!(t.load(u32::MAX).is_ok());
        assert!(t.unload(u32::MAX).is_ok());
        assert!(t.load(0).is_err());
        for text in [
            b"system-module 7 test 0x1".as_slice(),
            b"system-module 0x100000000 test 0x1",
            b"system-module 0xG test 0x1",
            b"system-module 0x1 test 1",
            b"system-module 0x1 test",
            b"system-module 0x1 test 0x1 extra",
            b"other 0x1 test 0x1",
            b"system-module 0x1 test 0x1\r",
            b"#\x80",
        ] {
            assert!(
                matches!(
                    parse_system_modules(text, &c),
                    Err(SystemManifestError::Syntax(_))
                ),
                "{text:?}"
            );
        }
        assert!(matches!(
            parse_system_modules(b"system-module 0x1 test 0x2", &c),
            Err(SystemManifestError::Table(ModuleError::Uncovered(0)))
        ));
        assert!(matches!(
            parse_system_modules(
                b"system-module 0x1 test 0x1\nsystem-module 0x2 test 0x1",
                &c
            ),
            Err(SystemManifestError::Table(ModuleError::DuplicateCoverage(
                ..
            )))
        ));
    }
    #[test]
    fn system_module_manifest_growth_at_three_sizes() {
        for size in [1usize, 64, MAX_SYSTEM_MODULES] {
            let mut providers = String::new();
            let mut text = String::new();
            for i in 0..size {
                providers.push_str(&format!(
                    "module mod-{i:04X} 0x1\nservice ThreadSelf mod-{i:04X} 0x1 lib 0x1 service0000\n"
                ));
                text.push_str(&format!(
                    "system-module 0x{:08X} mod-{i:04X} 0x1\n",
                    size - i
                ));
            }
            let bytes = text.len();
            let c = super::super::parse(providers.into_bytes().leak(), 1 << 24).unwrap();
            let mut table = parse_system_modules(text.into_bytes().leak(), &c).unwrap();
            assert!(table.issued_by(&c));
            for id in 1..=size as u32 {
                table.load(id).unwrap();
                assert_eq!(table.activations(id), Some(1));
                table.unload(id).unwrap();
                assert_eq!(table.activations(id), Some(0));
            }
            assert_eq!(table.activations(size as u32 + 1), None);
            assert_eq!(bytes, size * 38);
            println!("system manifest: {size} entries, {bytes} bytes, two bounded scans");
        }
    }
    #[test]
    fn system_module_manifest_caps_precede_table_allocation() {
        let c = catalog();
        for text in [
            vec![b' '; super::super::MAX_MANIFEST_BYTES + 1],
            vec![b'\n'; super::super::MAX_MANIFEST_LINES + 1],
            b"system-module 0x1 test 0x1\n".repeat(MAX_SYSTEM_MODULES + 1),
        ] {
            assert!(matches!(
                parse_system_modules(text.leak(), &c),
                Err(SystemManifestError::Syntax(ManifestError::Line {
                    refusal: Refusal::Limit,
                    ..
                }))
            ));
        }
    }
}
