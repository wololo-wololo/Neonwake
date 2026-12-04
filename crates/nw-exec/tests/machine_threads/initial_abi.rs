//! Initial-thread TCB admission (#140): only the psABI self word is a proven
//! TCB field. Every other emulator-written TCB/DTV word stops the run first.
use super::*;
use nw_exec::tls::Error as TlsError;

const UNPROVEN: Result<u64, Error> = Err(Error::Tls(TlsError::UnprovenTcb));
// mov rax, fs:[0]
const SELF: [u8; 9] = [0x64, 0x48, 0x8b, 0x04, 0x25, 0, 0, 0, 0];

fn with_ret(parts: &[&[u8]]) -> Vec<u8> {
    let mut code = parts.concat();
    code.push(0xc3);
    code
}

#[test]
fn only_the_self_word_and_static_tls_are_admitted_on_every_thread() {
    let cases: [(Vec<u8>, bool); 7] = [
        // The self word, directly and as the base of a static TLS read.
        (with_ret(&[&SELF]), true),
        (with_ret(&[&SELF, &[0x48, 0x8b, 0x40, 0xf0]]), true), // mov rax,[rax-16]
        // DTV pointer word through FS.
        (
            with_ret(&[&[0x64, 0x48, 0x8b, 0x04, 0x25, 8, 0, 0, 0]]),
            false,
        ),
        // Thread-library word through the self pointer.
        (with_ret(&[&SELF, &[0x48, 0x8b, 0x40, 0x10]]), false), // mov rax,[rax+16]
        // A narrower self-word read and a self-word write.
        (with_ret(&[&[0x64, 0x8b, 0x04, 0x25, 0, 0, 0, 0]]), false), // mov eax,fs:[0]
        (with_ret(&[&SELF, &[0x48, 0x89, 0x00]]), false),            // mov [rax],rax
        // A load straddling the top static TLS byte and the self word.
        (
            with_ret(&[&[0x64, 0x48, 0x8b, 0x04, 0x25, 0xfc, 0xff, 0xff, 0xff]]),
            false,
        ),
    ];
    for native in [false, true] {
        for (code, admitted) in &cases {
            let s = setup(code, native, 2);
            let a = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 1).unwrap();
            let b = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 2).unwrap();
            let tps = [a.tp().0, b.tp().0];
            for (t, tp) in [a, b].into_iter().zip(tps) {
                let result = t.run_machine(&s.machine, 100).result;
                if !admitted {
                    assert_eq!(result, UNPROVEN, "{code:x?}");
                } else if code.len() == SELF.len() + 1 {
                    assert_eq!(result, Ok(tp));
                } else {
                    assert_eq!(result, Ok(42));
                }
            }
            close(&s);
        }
    }
}

#[test]
fn a_created_thread_cannot_reach_another_threads_unproven_words() {
    // mov rax,[rdi]; ret: RDI names another live thread's TCB word.
    let code = [0x48, 0x8b, 0x07, 0xc3];
    for native in [false, true] {
        for (offset, admitted) in [(0, true), (8, false), (16, false), (24, false)] {
            let s = setup(&code, native, 2);
            // The owner later reads its own code bytes to finish.
            let mut own = request(s.pc);
            own.args[0] = Arg::Value(s.pc.0);
            let owner = GuestThread::start(&s.coordinator, &s.pool, &own, 1).unwrap();
            let target = owner.tp().0 + offset;
            let mut req = request(s.pc);
            req.args[0] = Arg::Value(target);
            let reader = GuestThread::start(&s.coordinator, &s.pool, &req, 2).unwrap();
            let result = reader.run_machine(&s.machine, 100).result;
            if admitted {
                assert_eq!(result, Ok(owner.tp().0));
            } else {
                assert_eq!(result, UNPROVEN);
            }
            assert_eq!(
                owner.run_machine(&s.machine, 100).result,
                Ok(u32::from_le_bytes(code) as u64)
            );
            close(&s);
        }
    }
}

#[test]
fn an_unproven_word_in_a_constructor_prevents_the_entry() {
    let mut code = vec![0x90; 64];
    code[..6].copy_from_slice(&[0xb8, 43, 0, 0, 0, 0xc3]);
    // Constructor: mov rax, fs:[16]; ret.
    let ctor = with_ret(&[&[0x64, 0x48, 0x8b, 0x04, 0x25, 16, 0, 0, 0]]);
    code[32..32 + ctor.len()].copy_from_slice(&ctor);
    for native in [false, true] {
        let s = setup(&code, native, 1);
        let mut life = make_lifecycle(&s, &[32]);
        let t = GuestThread::start(&s.coordinator, &s.pool, &request(s.pc), 0).unwrap();
        let out = t.run_initialized(&s.machine, &mut life, &every([0; 6]), 100);
        assert!(
            matches!(out, Err(nw_exec::init::Error::Failed(f)) if Err::<u64, _>(f.error) == UNPROVEN)
        );
        assert!(matches!(life.state(), nw_exec::init::State::InitFailed(_)));
        close(&s);
    }
}

/// A service copying or checking a guest pointer is refused on the same
/// words, before any byte moves, while a reserved thread's own block write
/// still fills them.
#[test]
fn service_copies_refuse_unproven_words_and_created_blocks_still_start() {
    for native in [false, true] {
        let mut other = None;
        let s = setup_before_start(&[0xc3], native, 2, &[], |memory, base| {
            other = Some(pool(memory, base.0 + 0x80_0000, 1));
        });
        let other = other.unwrap();
        let q = s.coordinator.quiesce(Duration::from_secs(3)).unwrap();
        let mut sealed = s.coordinator.seal(q).map_err(|e| e.1).unwrap();
        let t =
            GuestThread::start_reserved(&s.coordinator, &mut sealed, &s.pool, &request(s.pc), 1)
                .unwrap();
        let tp = t.tp().0;
        let tls = Err(Error::Tls(TlsError::UnprovenTcb));
        let copies = s
            .coordinator
            .service(&mut sealed, |a| {
                let mut word = [0; 8];
                Ok([
                    a.read(GuestVa(tp), &mut word)
                        .map(|()| u64::from_le_bytes(word)),
                    a.read(GuestVa(tp + 8), &mut word).map(|()| 0),
                    a.read(GuestVa(tp - 4), &mut word).map(|()| 0),
                    a.write(GuestVa(tp + 16), &[1; 8]).map(|()| 0),
                    a.write(GuestVa(tp), &[1; 8]).map(|()| 0),
                    // A service checks outputs before writing any: the check
                    // refuses what the write would, so no partial result.
                    a.check(GuestVa(tp), 8, false).map(|()| 1),
                    a.check(GuestVa(tp), 8, true).map(|()| 0),
                    a.check(GuestVa(tp + 16), 8, false).map(|()| 0),
                    a.check(GuestVa(tp - 16), 8, true).map(|()| 2),
                    a.write(GuestVa(tp - 16), &7u64.to_le_bytes()).map(|()| 7),
                ])
            })
            .unwrap();
        let expected = [Ok(tp), tls, tls, tls, tls, Ok(1), tls, tls, Ok(2), Ok(7)];
        assert_eq!(copies, expected);
        let created =
            GuestThread::start_reserved(&s.coordinator, &mut sealed, &s.pool, &request(s.pc), 2)
                .unwrap();
        // A second pool would bring other words: one guard per session.
        assert!(matches!(
            GuestThread::start_reserved(&s.coordinator, &mut sealed, &other, &request(s.pc), 3),
            Err(Error::StaleCapability)
        ));
        s.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
        assert_eq!(created.run_machine(&s.machine, 10).result, Ok(0));
        assert_eq!(t.run_machine(&s.machine, 10).result, Ok(0));
        close(&s);
        other.lock().unwrap().close().unwrap();
    }
}

/// The companion caller contract is unproven, so the runner must not derive
/// constructor registers from the entry's argument block: a constructor sees
/// exactly the supplied values (zero stays zero, never an envp pointer).
#[test]
fn constructors_receive_only_supplied_registers_never_the_entry_block() {
    use nw_exec::tls::ArgBlock;
    let mut code = vec![0x90; 96];
    // Entry: rax = fs:[-16] + (envp[0][0] << 32), with envp from its RSI.
    let main = [
        0x64, 0x48, 0x8b, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff, // mov rax,fs:[-16]
        0x48, 0x8b, 0x0e, // mov rcx,[rsi]
        0x0f, 0xb6, 0x09, // movzx ecx,byte [rcx]
        0x48, 0xc1, 0xe1, 0x20, // shl rcx,32
        0x48, 0x01, 0xc8, // add rax,rcx
        0xc3,
    ];
    code[..main.len()].copy_from_slice(&main);
    // Constructor: mov fs:[-16],rdx; ret.
    let ctor = [0x64, 0x48, 0x89, 0x14, 0x25, 0xf0, 0xff, 0xff, 0xff, 0xc3];
    code[64..64 + ctor.len()].copy_from_slice(&ctor);
    for native in [false, true] {
        for supplied in [[0u64; 6], [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]] {
            let s = setup(&code, native, 1);
            let mut life = make_lifecycle(&s, &[64]);
            let req = EntryRequest {
                target: s.pc,
                kind: EntryKind::Call,
                args: [
                    Arg::Argv,
                    Arg::Envp,
                    Arg::Envp,
                    Arg::Value(0),
                    Arg::Value(0),
                    Arg::Value(0),
                ],
                block: Some(ArgBlock {
                    argv: &[b"a"],
                    envp: &[b"E=1"],
                    auxv: &[],
                }),
            };
            let t = GuestThread::start(&s.coordinator, &s.pool, &req, 0).unwrap();
            assert_ne!(t.entry().args[2], supplied[2]);
            let out = t
                .run_initialized(&s.machine, &mut life, &every(supplied), 100)
                .unwrap();
            assert_eq!(out.result, Ok((u64::from(b'E') << 32) + supplied[2]));
            close(&s);
        }
    }
}
