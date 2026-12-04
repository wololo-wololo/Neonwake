use super::*;

#[test]
fn launcher_memory_services_reserve_map_access_and_unmap_canonical_storage() {
    for unmap in [false, true] {
        let services = [
            "DirectAllocate",
            "DirectAllocateMain",
            "DirectRelease",
            "DirectSize",
            "VirtualReserve",
            "DirectMap",
            "DirectMapTyped",
            "FlexibleMap",
            "FlexibleMapNamed",
            "MemoryUnmap",
            "MemoryProtect",
            "MemoryTypeProtect",
            "VirtualQuery",
        ];
        let mut spec = Spec::importer();
        spec.attrs.clear();
        spec.symbols.clear();
        spec.relocs.clear();
        let mut manifest = String::new();
        for (i, service) in services.iter().enumerate() {
            let nid = format!("MEM{i:08}");
            spec.symbols.push(Sym {
                name: format!("{nid}#B#C").into_bytes(),
                ..Sym::import()
            });
            spec.relocs.push((7, (i + 1) as u32));
            manifest.push_str(&format!(
                "service {service} module 0x102 library 0x7 {nid}\n"
            ));
        }
        let probe = bytes_with(&spec, Role::Main, &[], &Extras::default());
        let plan = SparseProcessPlan::new(
            &[ModuleInput {
                bytes: &probe,
                placement: ModulePlacement {
                    ordinal: 0,
                    role: Role::Main,
                    bias: BIAS,
                },
            }],
            Backend::Model,
            Default::default(),
        )
        .unwrap();
        let slots: Vec<_> = plan.modules()[0]
            .metadata()
            .relocations()
            .iter()
            .map(|r| BIAS + r.target)
            .collect();
        let mut code = vec![0x48, 0x83, 0xec, 0x68]; // private stack slots
        code.extend_from_slice(&[0x48, 0xc7, 0x04, 0x24, 0, 0, 0, 0]); // zero placement hint
        let invoke = |code: &mut Vec<u8>, index: usize| {
            code.extend_from_slice(&[0x49, 0xbb]);
            code.extend_from_slice(&slots[index].to_le_bytes());
            code.extend_from_slice(&[0x4d, 0x8b, 0x1b, 0x41, 0xff, 0xd3]);
            code.extend_from_slice(&[0x85, 0xc0, 0x74, 2, 0x0f, 0x0b]); // status zero or trap
        };
        code.extend_from_slice(&[
            0x48, 0x89, 0xe7, // rdi = address slot
            0xbe, 0, 0x40, 0, 0, // length = one guest page
            0x31, 0xd2, // flags = 0
            0xb9, 0, 0x40, 0, 0, // alignment = one guest page
        ]);
        invoke(&mut code, 4);
        code.extend_from_slice(&[
            0x48, 0x89, 0xe7, 0xbe, 0, 0x40, 0, 0, 0xba, 3, 0, 0, 0, // CPU read/write
            0xb9, 0x10, 0, 0, 0, // fixed: replace the reservation
        ]);
        invoke(&mut code, 7);
        code.extend_from_slice(&[
            0x48, 0x8b, 0x3c, 0x24, // mapped address
            0xc6, 7, 0x5a, 0x80, 0x3f, 0x5a, 0x74, 2, 0x0f, 0x0b, 0xbe, 0, 0x40, 0, 0,
        ]);
        if unmap {
            invoke(&mut code, 9);
        }
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x68, 0xc3]);
        let input = Temp::new(&bytes_with(
            &spec,
            Role::Main,
            &[],
            &Extras {
                code,
                ..Default::default()
            },
        ));
        let manifest = Temp::new(manifest.as_bytes());
        let text = report(&[
            "--deferred-stops".as_ref(),
            "--providers".as_ref(),
            manifest.0.as_os_str(),
            input.0.as_os_str(),
        ]);
        assert!(text.contains(r#""class":"entry-returned""#), "{text}");
        assert!(
            text.contains(r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#),
            "{text}"
        );
    }
}
