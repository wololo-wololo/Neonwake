use super::*;

#[test]
fn lzcnt_register_widths_aliases_counts_and_defined_flags() {
    for native in [false, true] {
        for width in [2, 4, 8] {
            for alias in [false, true] {
                let mut code = vec![0xf3];
                if width == 2 {
                    code.push(0x66);
                }
                if width == 8 {
                    code.push(0x48);
                }
                code.extend_from_slice(&[0x0f, 0xbd, if alias { 0xc0 } else { 0xc1 }]);
                let s = setup(&code, native, &[]);
                let mut p = s.c.enter().unwrap();
                let bits = width * 8;
                for bit in 0..=bits {
                    let value = if bit == bits { 0 } else { 1u64 << bit };
                    for flags in [2, 0xcd7] {
                        let mut r = Registers {
                            rip: s.base,
                            flags,
                            ..Default::default()
                        };
                        r.gpr.fill(u64::MAX);
                        r.gpr[usize::from(!alias)] = value;
                        let before = r;
                        let count = if value == 0 { bits } else { bits - bit - 1 } as u64;
                        s.machine.step(&mut p, &mut r).unwrap();
                        let mut expected = before;
                        expected.gpr[0] = if width == 2 {
                            (before.gpr[0] & !0xffff) | count
                        } else {
                            count
                        };
                        expected.rip += code.len() as u64;
                        // OF/SF/AF/PF are undefined; the model deterministically preserves them.
                        expected.flags =
                            (flags & !0x41) | u64::from(value == 0) | (u64::from(count == 0) << 6);
                        assert_eq!(r, expected, "width={width} bit={bit} alias={alias}");
                    }
                }
                p.exit();
                close(&s);
            }
        }
    }
}

#[test]
fn lzcnt_memory_source_fault_preserves_all_registers() {
    for native in [false, true] {
        for width in [2, 4, 8] {
            let mut code = vec![0xf3];
            if width == 2 {
                code.push(0x66);
            }
            if width == 8 {
                code.push(0x48);
            }
            code.extend_from_slice(&[0x0f, 0xbd, 7]); // destination rax, source [rdi]
            let s = setup(&code, native, &[]);
            let mut p = s.c.enter().unwrap();
            let mut r = Registers {
                rip: s.base,
                flags: 0xcd7,
                ..Default::default()
            };
            r.gpr[7] = s.base + 0x10001;
            p.write(GuestVa(r.gpr[7]), &1u64.to_le_bytes()).unwrap();
            s.machine.step(&mut p, &mut r).unwrap();
            assert_eq!(r.gpr[0], width as u64 * 8 - 1);
            r.rip = s.base;
            r.gpr[7] = s.base + 0x40000 - 1; // source crosses into a hole
            let before = r;
            let error = s.machine.step(&mut p, &mut r).unwrap_err();
            assert_ne!(error, Error::UnsupportedInstruction);
            assert_eq!(r, before);
            p.exit();
            close(&s);
        }
    }
}
