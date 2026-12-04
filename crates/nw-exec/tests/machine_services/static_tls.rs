use super::*;

const TLS: Service = Service::StaticTlsGetAddr;
const MARKER: u64 = 0x1122_3344_5566_7788;

fn pair(module: u64, offset: u64) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&module.to_le_bytes());
    bytes[8..].copy_from_slice(&offset.to_le_bytes());
    bytes
}

#[test]
fn static_tls_guest_calls_return_canonical_addresses_and_values() {
    for native in [false, true] {
        for calls in [1, 8, 64] {
            let mut initial = vec![0; PAGE as usize];
            // Unaligned input read through the other canonical alias.
            initial[1..17].copy_from_slice(&pair(1, 0));
            let s = Setup::new(native, 1, 1, &initial, |_, data, alias| {
                let mut asm = Code::default();
                asm.begin();
                for i in 0..calls {
                    asm.imm(7, alias + 1);
                    asm.call(0);
                    asm.save_rax(data + 0x100 + i * 8);
                    asm.emit(&[0x48, 0x8b, 0x00]); // mov rax,[rax]
                    asm.save_rax(data + 0x800 + i * 8);
                }
                asm.end();
                asm
            });
            assert_eq!(s.run(s.dispatcher(&[TLS], false), RUN), Ok(42));
            for i in 0..calls {
                assert_eq!(s.word(0x100 + i * 8), s.base + 0x100000 + 3 * PAGE);
                assert_eq!(s.word(0x800 + i * 8), 42);
            }
            s.done(None);
        }
    }
}

#[test]
fn static_tls_pair_crosses_two_canonical_mappings_and_honors_offset() {
    for native in [false, true] {
        let mut initial = vec![0; PAGE as usize];
        initial[PAGE as usize - 8..].copy_from_slice(&1u64.to_le_bytes());
        initial[..8].copy_from_slice(&7u64.to_le_bytes());
        let s = Setup::new(native, 1, 1, &initial, |_, data, _| {
            let mut asm = Code::default();
            asm.begin();
            asm.imm(7, data + PAGE - 8);
            asm.call(0);
            asm.end();
            asm
        });
        assert_eq!(
            s.run(s.dispatcher(&[TLS], false), RUN),
            Ok(s.base + 0x100000 + 3 * PAGE + 7)
        );
        s.done(None);
    }
}

#[test]
fn static_tls_invalid_pair_and_module_fail_before_guest_continuation() {
    use nw_exec::tls::Error as TlsError;
    for native in [false, true] {
        for (module, offset, pointer, error) in [
            (0, 0, 0, Error::Tls(TlsError::StaleModule)),
            (2, 0, 0, Error::Tls(TlsError::StaleModule)),
            (u64::MAX, 0, 0, Error::Tls(TlsError::StaleModule)),
            (1, 8, 0, Error::Tls(TlsError::AddressRange)),
            (1, u64::MAX, 0, Error::Tls(TlsError::AddressRange)),
            (1, 0, 1, Error::UnsupportedProfile), // null
            (1, 0, 2, Error::UnsupportedProfile), // unmapped
            (1, 0, 3, Error::UnsupportedProfile), // truncated after first word
            (1, 0, 4, Error::UnsupportedProfile), // wrapping pointer
        ] {
            let mut initial = vec![0; PAGE as usize];
            initial[..16].copy_from_slice(&pair(module, offset));
            let s = Setup::new(native, 1, 1, &initial, |_, data, _| {
                let mut asm = Code::default();
                asm.begin();
                asm.imm(
                    7,
                    match pointer {
                        0 => data,
                        1 => 0,
                        2 => data + 3 * PAGE,
                        3 => data + 2 * PAGE - 8,
                        _ => u64::MAX - 7,
                    },
                );
                asm.call(0);
                asm.imm(0, MARKER);
                asm.save_rax(data + 32);
                asm.end();
                asm
            });
            assert_eq!(
                s.run(s.dispatcher(&[TLS], false), RUN),
                Err(error),
                "native={native}, module={module}, offset={offset}, pointer={pointer}"
            );
            assert_eq!(s.word(32), 0);
            s.done(Some(error));
        }
    }
}

#[test]
fn static_tls_created_threads_are_isolated_and_join_publishes_actual_value() {
    let services = [TLS, Service::ThreadCreate, Service::ThreadJoin];
    for native in [false, true] {
        let s = Setup::new(native, 2, services.len(), &pair(1, 0), |base, data, _| {
            let mut asm = Code::default();
            asm.begin();
            asm.imm(7, data);
            asm.call(0);
            asm.save_rax(data + 32);
            asm.imm(2, 73);
            asm.emit(&[0x48, 0x89, 0x10]); // root TLS=73
            asm.imm(7, base + 256);
            asm.imm(6, data);
            asm.imm(2, 0);
            asm.call(1);
            asm.emit(&[0x48, 0x89, 0xc7]);
            asm.imm(6, data + 48);
            asm.call(2);
            asm.load_rax(data + 32);
            asm.emit(&[0x48, 0x8b, 0x00]);
            asm.end();
            asm.at(256);
            asm.begin();
            // Child RDI carries pair pointer from ThreadCreate.
            asm.call(0);
            asm.save_rax(data + 40);
            asm.emit(&[0x48, 0x8b, 0x00]);
            asm.end();
            asm
        });
        assert_eq!(s.run(s.dispatcher(&services, false), RUN), Ok(73));
        assert_eq!(s.word(48), 42);
        assert_eq!(s.word(32), s.base + 0x100000 + 3 * PAGE);
        assert_eq!(s.word(40), s.base + 0x100000 + 7 * PAGE);
        s.done(None);
    }
}

#[test]
fn static_tls_constructor_and_entry_share_the_same_live_thread() {
    use nw_exec::{
        init::{InitCaps, InitModule, Lifecycle, State},
        services::{InitializedEntry, run_initialized_machine_session},
    };
    use nw_loader::container::{
        dynamic::Initialization,
        sparse::{ModulePlacement, Role},
    };
    for native in [false, true] {
        let s = Setup::new(native, 1, 1, &pair(1, 0), |_, data, _| {
            let mut asm = Code::default();
            asm.begin();
            asm.imm(7, data);
            asm.call(0);
            asm.save_rax(data + 40);
            asm.emit(&[0x48, 0x8b, 0x00]);
            asm.end();
            asm.at(128);
            asm.begin();
            asm.imm(7, data);
            asm.call(0);
            asm.save_rax(data + 32);
            asm.imm(2, MARKER);
            asm.emit(&[0x48, 0x89, 0x10]);
            asm.end();
            asm
        });
        let records = [Initialization {
            tag: 12,
            address: s.base + 128,
            values: vec![],
        }];
        let modules = [InitModule {
            placement: ModulePlacement {
                ordinal: 0,
                role: Role::Main,
                bias: 0,
            },
            needed: &[],
            records: &records,
        }];
        let mut lifecycle = Lifecycle::new(&modules, &s.memory, InitCaps::MAX, |_| true).unwrap();
        assert_eq!(
            run_initialized_machine_session(
                &s.machine,
                &s.coordinator,
                s.dispatcher(&[TLS], false),
                &s.pool,
                InitializedEntry {
                    entry: s.entry(),
                    lifecycle: &mut lifecycle,
                    profiles: &[Some(nw_exec::init::CallerProfile::unchecked([0; 6])); 2]
                },
                RUN
            ),
            Ok(MARKER)
        );
        assert_eq!(lifecycle.state(), State::Initialized);
        assert_eq!(s.word(32), s.base + 0x100000 + 3 * PAGE);
        assert_eq!(s.word(32), s.word(40));
        s.done(None);
    }
}
