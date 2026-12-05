//! Explicit activation configuration is qualified against the retained catalog.
use super::*;

fn fixture(calls: &[(usize, u32)]) -> (Temp, Temp) {
    let mut spec = Spec::importer();
    spec.attrs.clear();
    spec.symbols.clear();
    spec.relocs.clear();
    let mut manifest = String::from(
        "module module 0x102\nmodule another 0x1\nservice ThreadSelf another 0x1 lib 0x1 threadself0\n",
    );
    for (i, service) in ["SystemModuleLoad", "SystemModuleUnload"]
        .iter()
        .enumerate()
    {
        let nid = format!("activation{i}");
        let mut sym = Sym::import();
        sym.name = format!("{nid}#B#C").into_bytes();
        spec.symbols.push(sym);
        spec.relocs.push((7, i as u32 + 1));
        manifest.push_str(&format!(
            "service {service} module 0x102 library 0x7 {nid}\n"
        ));
    }
    let slots = import_slots(&spec, &Extras::default());
    let mut code = vec![0x48, 0x83, 0xec, 0x28];
    for &(slot, id) in calls {
        code.push(0xbf);
        code.extend_from_slice(&id.to_le_bytes());
        code.extend_from_slice(&[0x49, 0xbb]);
        code.extend_from_slice(&slots[slot].to_le_bytes());
        code.extend_from_slice(&[
            0x4d, 0x8b, 0x1b, 0x41, 0xff, 0xd3, 0x48, 0x85, 0xc0, 0x74, 2, 0x0f, 0x0b,
        ]);
    }
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0x31, 0xc0, 0xc3]);
    (
        Temp::new(&bytes_with(
            &spec,
            Role::Main,
            &[],
            &Extras {
                code,
                ..Default::default()
            },
        )),
        Temp::new(manifest.as_bytes()),
    )
}

#[test]
fn system_modules_explicit_mapping_balances_and_refuses_unqualified_operations() {
    for (calls, mapping, reason) in [
        (
            vec![(0, 7), (0, 7), (1, 7), (1, 7)],
            Some("system-module 0x7 module 0x102\n"),
            "entry-returned",
        ),
        (vec![(0, 7)], None, "module-unqualified"),
        (
            vec![(0, 8)],
            Some("system-module 0x7 module 0x102\n"),
            "module-unqualified",
        ),
        (
            vec![(1, 7)],
            Some("system-module 0x7 module 0x102\n"),
            "module-retirement-refused",
        ),
        (
            vec![(0, 7)],
            Some("system-module 0x7 module 0x103\n"),
            "module-table-uncovered",
        ),
        (
            vec![(0, 7)],
            Some("system-module 0x7 missing 0x102\n"),
            "module-table-uncovered",
        ),
        (
            vec![(0, 7)],
            Some("system-module 0x7 module 0x102\nsystem-module 0x7 another 0x1\n"),
            "module-table-duplicate-id",
        ),
    ] {
        let (input, providers) = fixture(&calls);
        let mapping = mapping.map(|s| Temp::new(s.as_bytes()));
        let mut args = vec![
            "--deferred-stops".as_ref(),
            "--providers".as_ref(),
            providers.0.as_os_str(),
        ];
        if let Some(mapping) = &mapping {
            args.extend(["--system-modules".as_ref(), mapping.0.as_os_str()]);
        }
        args.push(input.0.as_os_str());
        let text = report(&args);
        assert!(text.contains(&format!("\"reason\":\"{reason}\"")), "{text}");
        let selected = if mapping.is_some() {
            "explicit"
        } else {
            "none"
        };
        assert!(
            text.contains(&format!("\"system_modules\":\"{selected}\"")),
            "{text}"
        );
        assert!(
            text.contains(r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#),
            "{text}"
        );
    }
}
