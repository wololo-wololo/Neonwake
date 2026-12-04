use super::*;
use nw_loader::container::{
    binding::Resolution,
    sparse::{
        Role,
        linked::{
            self,
            services::{Layout, Resolver},
            tls::NoTls,
        },
    },
    test_fixtures::*,
};
use nw_memory::GuestVa;

fn leak(text: String) -> &'static [u8] {
    Box::leak(text.into_bytes().into_boxed_slice())
}
const FILES: &str = "\
service FileOpen module 0x102 library 0x7 ABCDEFGHIJK
service FileClose module 0x102 library 0x7 BCDEFGHIJKL
service FileRead module 0x102 library 0x7 CDEFGHIJKLM
service FilePread module 0x102 library 0x7 DEFGHIJKLMN
service FileSeek module 0x102 library 0x7 EFGHIJKLMNO
service FileStat module 0x102 library 0x7 FGHIJKLMNOP
service PathStat module 0x102 library 0x7 GHIJKLMNOPQ
";
fn with_files(rest: &str) -> &'static [u8] {
    leak(format!("{FILES}{rest}"))
}
fn refused(text: &'static [u8]) -> (usize, Refusal) {
    match parse(text, 1 << 20) {
        Err(ManifestError::Line { line, refusal }) => (line, refusal),
        Err(e) => panic!("expected a line refusal, got {e:?}"),
        Ok(_) => panic!("expected a line refusal"),
    }
}

#[test]
fn every_service_has_one_stable_round_trip_name() {
    let mut names: Vec<_> = Service::each().map(|s| s.name()).collect();
    for s in Service::each() {
        assert_eq!(Service::from_name(s.name().as_bytes()), Some(s));
    }
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), Service::each().count());
    assert_eq!(Service::from_name(b"fileopen"), None);
    assert_eq!(Service::from_name(b"FileOpen "), None);
}

#[test]
fn accepted_manifest_links_both_namespaces_and_binds_the_selected_service() {
    // Comments, blank lines, tabs, runs of spaces and CRLF endings are accepted.
    let text = leak(format!(
        "# authored fixture\r\n\r\n{}module\tmodule  0x102\r\n   # indented comment\n\
         elf libmodule.so module 0x102\nguest-needed libcomp.so companion 0x1",
        FILES.replace('\n', "\r\n")
    ));
    let catalog = parse(text, 1 << 20).unwrap();
    assert_eq!(catalog.slots(), 7);
    let mut import = Spec::importer();
    import.attrs.clear();
    import.names.push((1, 0, 0, b"libmodule.so".to_vec()));
    let input = vec![bytes(&import, Role::Main)];
    let image = checked(&input)
        .link_diagnostic_with_services(
            Default::default(),
            NoTls,
            catalog,
            Layout::new(GuestVa(0x6000_0000), &[]).unwrap(),
        )
        .unwrap();
    let Resolution::Service { entry, .. } = image.bindings()[1] else {
        panic!("expected a service binding");
    };
    let target = image.service_target(entry).unwrap();
    assert_eq!(
        target.catalog().handler(target.token()),
        Ok(Service::FileOpen)
    );
    image.close().unwrap();
    // Without the elf line the same input stops at the DT_NEEDED.
    let text = with_files("module module 0x102\n");
    let input = vec![bytes(&import, Role::Main)];
    assert_eq!(
        checked(&input)
            .link_diagnostic_with_services(
                Default::default(),
                NoTls,
                parse(text, 1 << 20).unwrap(),
                Layout::new(GuestVa(0x6000_0000), &[]).unwrap(),
            )
            .unwrap_err()
            .cause,
        linked::Error::MissingDependency
    );
}

#[test]
fn empty_and_comment_only_manifests_build_an_empty_catalog() {
    for text in [&b""[..], b"\n", b"# nothing\n\n", b"   \t\n"] {
        assert_eq!(parse(text, 1 << 20).unwrap().slots(), 0);
    }
}

#[test]
fn malformed_lines_refuse_with_their_line_number_only() {
    let long = "x".repeat(MAX_NAME + 1);
    let cases: Vec<(String, usize, Refusal)> = vec![
        (
            "module a 0x1\nmodule b\u{e9} 0x1\n".into(),
            2,
            Refusal::Encoding,
        ),
        ("# caf\u{e9}\n".into(), 1, Refusal::Encoding),
        ("module a\r 0x1\n".into(), 1, Refusal::Encoding),
        // A CR is accepted only immediately before LF, not at end of input.
        ("module a 0x1\r".into(), 1, Refusal::Encoding),
        (
            "module a 0x1\r\nmodule b 0x1\r".into(),
            2,
            Refusal::Encoding,
        ),
        ("module a 0x1\r\r\n".into(), 1, Refusal::Encoding),
        ("module a 0x1\0\n".into(), 1, Refusal::Encoding),
        ("\n\nmodules a 0x1\n".into(), 3, Refusal::Directive),
        ("Module a 0x1\n".into(), 1, Refusal::Directive),
        (
            "service FileOpn m 0x1 l 0x1 ABCDEFGHIJK\n".into(),
            1,
            Refusal::Service,
        ),
        (format!("module {long} 0x1\n"), 1, Refusal::Name),
        (
            format!("service FileOpen m 0x1 {long} 0x1 ABCDEFGHIJK\n"),
            1,
            Refusal::Name,
        ),
        (format!("elf {long} m 0x1\n"), 1, Refusal::Name),
        (format!("guest-needed s {long} 0x1\n"), 1, Refusal::Name),
        ("module a 0x\n".into(), 1, Refusal::Version),
        ("module a 102\n".into(), 1, Refusal::Version),
        ("module a 0X102\n".into(), 1, Refusal::Version),
        ("module a 0x12345\n".into(), 1, Refusal::Version),
        ("module a 0xg\n".into(), 1, Refusal::Version),
        ("module a -0x1\n".into(), 1, Refusal::Version),
        (
            "service FileOpen m 0x1 l 0x10000 ABCDEFGHIJK\n".into(),
            1,
            Refusal::Version,
        ),
        (
            "service FileOpen m 0x1 l 0x1 ABCDEFGHIJ\n".into(),
            1,
            Refusal::Nid,
        ),
        (
            "service FileOpen m 0x1 l 0x1 ABCDEFGHIJ#\n".into(),
            1,
            Refusal::Nid,
        ),
        ("service FileOpen m 0x1 l 0x1\n".into(), 1, Refusal::Arity),
        (
            "service FileOpen m 0x1 l 0x1 ABCDEFGHIJK x\n".into(),
            1,
            Refusal::Arity,
        ),
        ("module a 0x1 # trailing\n".into(), 1, Refusal::Arity),
        ("module a\n".into(), 1, Refusal::Arity),
        ("elf a.so\n".into(), 1, Refusal::Arity),
        ("elf a.so m 0x1 n\n".into(), 1, Refusal::Arity),
        ("guest-needed a.so m\n".into(), 1, Refusal::Arity),
        ("guest-needed a.so m 0x1 x\n".into(), 1, Refusal::Arity),
    ];
    for (text, line, refusal) in cases {
        assert_eq!(refused(leak(text.clone())), (line, refusal), "{text:?}");
    }
}

#[test]
fn duplicates_refuse_at_the_earliest_repeating_line() {
    for (text, line) in [
        (
            "service FileOpen m 0x1 l 0x1 ABCDEFGHIJK\n# c\nservice FileClose m 0x1 l 0x1 ABCDEFGHIJK\n",
            3,
        ),
        (
            "module b 0x1\nmodule a 0x1\nmodule b 0x2\nmodule b 0x1\nmodule a 0x1\n",
            4,
        ),
        ("elf a.so m 0x1\nelf b.so m 0x1\nelf a.so n 0x2\n", 3),
        ("elf a.so m 0x1 n 0x1 m 0x1\n", 1),
        ("guest-needed a.so m 0x1\n\nguest-needed a.so n 0x1\n", 3),
    ] {
        assert_eq!(
            refused(leak(text.into())),
            (line, Refusal::Duplicate),
            "{text}"
        );
    }
    // Equal names in different directives or versions are not duplicates.
    assert!(
        parse(
            with_files(
                "module module 0x102\nelf module module 0x102\nguest-needed m.so module 0x103\n"
            ),
            1 << 20
        )
        .is_ok()
    );
}

#[test]
fn limits_refuse_before_entry_storage() {
    let mut big = vec![b'#'; MAX_MANIFEST_BYTES + 1];
    big[MAX_MANIFEST_BYTES] = b'\n';
    assert_eq!(
        refused(Box::leak(big.into_boxed_slice())),
        (0, Refusal::Limit)
    );
    assert_eq!(
        refused(leak("\n".repeat(MAX_MANIFEST_LINES) + "module a 0x1")),
        (MAX_MANIFEST_LINES + 1, Refusal::Limit)
    );
    let modules: String = (0..=MAX_PROVIDERS)
        .map(|i| format!("module m{i} 0x1\n"))
        .collect();
    assert_eq!(refused(leak(modules)), (MAX_PROVIDERS + 1, Refusal::Limit));
    let services: String = (0..=MAX_PROVIDERS)
        .map(|i| format!("service PosixClockGettime m{i} 0x1 lib 0x1 ABCDEFGHIJK\n"))
        .collect();
    assert_eq!(refused(leak(services)), (MAX_PROVIDERS + 1, Refusal::Limit));
    let elfs: String = (0..=MAX_PROVIDERS)
        .map(|i| format!("elf s{i}.so m 0x1\n"))
        .collect();
    assert_eq!(refused(leak(elfs)), (MAX_PROVIDERS + 1, Refusal::Limit));
    let guests: String = (0..=MAX_PROVIDERS)
        .map(|i| format!("guest-needed s{i}.so m 0x1\n"))
        .collect();
    assert_eq!(refused(leak(guests)), (MAX_PROVIDERS + 1, Refusal::Limit));
    let wide = format!("elf a.so{}\n", " m 0x1".repeat(MAX_PROVIDERS + 1));
    assert_eq!(refused(leak(wide)), (1, Refusal::Limit));
    // Exactly the byte cap is admitted.
    let mut exact = vec![b'#'; MAX_MANIFEST_BYTES];
    exact[MAX_MANIFEST_BYTES - 1] = b'\n';
    assert!(parse(Box::leak(exact.into_boxed_slice()), 1 << 20).is_ok());
}

#[test]
fn catalog_rules_still_apply_after_parsing() {
    for (rest, error) in [
        ("module absent 0x1\n", Error::Identity),
        ("module module 0x103\n", Error::Identity),
        ("elf a.so module 0x102\n", Error::Identity),
        (
            "module module 0x102\nelf a.so module 0x102\nguest-needed a.so c 0x1\n",
            Error::Conflict,
        ),
        (
            "module module 0x102\nguest-needed a.so module 0x102\n",
            Error::Conflict,
        ),
    ] {
        assert_eq!(
            parse(with_files(rest), 1 << 20).err(),
            Some(ManifestError::Catalog(error)),
            "{rest}"
        );
    }
    let partial = leak(FILES.lines().skip(1).map(|l| format!("{l}\n")).collect());
    assert_eq!(
        parse(partial, 1 << 20).err(),
        Some(ManifestError::Catalog(Error::Ownership))
    );
    assert_eq!(
        parse(with_files(""), 16).err(),
        Some(ManifestError::Catalog(Error::Limit))
    );
}

#[test]
fn parsing_scales_to_the_entry_limit() {
    // One singleton clock family and its coverage per module scope.
    for scopes in [64, 512, MAX_PROVIDERS] {
        let text: String = (0..scopes)
            .map(|i| {
                format!(
                    "service PosixClockGettime m{i} 0x1 library 0x1 ABCDEFGHIJK\nmodule m{i} 0x1\n"
                )
            })
            .collect();
        assert!(text.len() <= MAX_MANIFEST_BYTES);
        let bytes = text.len();
        let begin = std::time::Instant::now();
        let catalog = parse(leak(text), 64 << 20).unwrap();
        assert_eq!(catalog.slots(), scopes);
        eprintln!(
            "manifest growth scopes={scopes} bytes={bytes} workspace={} elapsed_us={}",
            catalog.workspace_bound(),
            begin.elapsed().as_micros()
        );
    }
}

#[test]
fn object_directives_select_qualified_objects_with_explicit_values() {
    use crate::services::catalog::{DataObject, GUARD_BYTES, ObjectValues};
    for object in DataObject::ALL {
        assert_eq!(
            DataObject::from_name(object.name().as_bytes()),
            Some(object)
        );
    }
    assert_eq!(DataObject::from_name(b"stackguard"), None);
    let guard = [0x11; GUARD_BYTES];
    let values = ObjectValues {
        guard: Some(&guard),
        argv0: Some(b"/x/run"),
    };
    let text = with_files(
        "object StackGuard module 0x102 library 0x7 HIJKLMNOPQR\n\
         object\tProcessName module 0x102 library 0x7 IJKLMNOPQRS\n",
    );
    let catalog = parse_with(text, 1 << 20, values).unwrap();
    assert_eq!(catalog.object_count(), 3);
    // The same text without explicit values is refused, never defaulted.
    assert_eq!(
        parse(text, 1 << 20).err(),
        Some(ManifestError::Catalog(
            nw_loader::container::sparse::linked::services::Error::Unsupported
        ))
    );
    // Objects alone build a catalog with no services.
    let alone = leak("object StackGuard module 0x102 library 0x7 HIJKLMNOPQR\n".into());
    assert_eq!(
        parse_with(alone, 1 << 20, values).unwrap().object_count(),
        1
    );
    for (text, line, refusal) in [
        (
            with_files("object Unknown module 0x102 library 0x7 HIJKLMNOPQR\n"),
            8,
            Refusal::Service,
        ),
        (
            with_files("object FileOpen module 0x102 library 0x7 HIJKLMNOPQR\n"),
            8,
            Refusal::Service,
        ),
        (
            with_files("service StackGuard module 0x102 library 0x7 HIJKLMNOPQR\n"),
            8,
            Refusal::Service,
        ),
        (
            with_files("object StackGuard module 0x102 library 0x7\n"),
            8,
            Refusal::Arity,
        ),
        (
            with_files("object StackGuard module 0x102 library 0x7 HIJKLMNOPQR x\n"),
            8,
            Refusal::Arity,
        ),
        (
            with_files("object StackGuard module 0x102 library 0x7 short\n"),
            8,
            Refusal::Nid,
        ),
        // A service and an object never share one key.
        (
            with_files("object StackGuard module 0x102 library 0x7 ABCDEFGHIJK\n"),
            8,
            Refusal::Duplicate,
        ),
    ] {
        match parse_with(text, 1 << 20, values) {
            Err(ManifestError::Line {
                line: l,
                refusal: r,
            }) => assert_eq!((l, r), (line, refusal)),
            other => panic!("expected a line refusal, got {:?}", other.map(|_| ())),
        }
    }
}
