//! #136: the first-launch user calls from real guest instructions, on the
//! Model and Host memory backends. The authored sequence has the shape of
//! the decoded call sites: a splash call with unrelated argument registers,
//! initialization with a null record, the initial user into a 4-byte
//! static, and the user list into a zeroed 16-byte record. Every result is
//! saved, although those sites ignore it.
use super::*;
use nw_exec::services::input::{Local, Profile};

const SERVICES: [Service; 4] = [
    Service::SplashHide,
    Service::UserInitialize,
    Service::UserInitial,
    Service::UserList,
];
const USERS: [(u32, u8); 4] = [(0x1000_0007, 1), (0x22, 0), (0x33, 3), (0x44, 2)];
/// The initial-user destination: 4-byte aligned, not 8-byte aligned.
const USER: u64 = 0x44;
const LIST: u64 = 0x50;
const RESULTS: u64 = 0x100;

fn prologue(data: u64) -> Code {
    let mut asm = Code::default();
    asm.begin();
    asm.imm(7, 2); // argc-like value
    asm.imm(6, data); // argv-like pointer
    asm.call(0);
    asm.save_rax(data + RESULTS);
    asm.emit(&[0x31, 0xff]); // xor edi,edi
    asm.call(1);
    asm.save_rax(data + RESULTS + 8);
    asm.imm(7, data + USER);
    asm.call(2);
    asm.save_rax(data + RESULTS + 16);
    asm.imm(7, data + LIST);
    asm.call(3);
    asm.save_rax(data + RESULTS + 24);
    asm.end();
    asm
}

fn initial() -> Vec<u8> {
    let mut initial = vec![0xa5; PAGE as usize];
    initial[USER as usize..USER as usize + 4].fill(0);
    initial[LIST as usize..LIST as usize + 16].fill(0);
    initial
}

#[test]
fn first_launch_user_calls_answer_the_profile_on_both_backends() {
    for native in [false, true] {
        let s = Setup::new(native, 1, SERVICES.len(), &initial(), |_, data, _| {
            prologue(data)
        });
        let mut dispatcher = s.dispatcher(&SERVICES, false);
        dispatcher.set_local(Local::new(Profile::new(&USERS).unwrap(), None));
        assert_eq!(s.run(dispatcher, RUN), Ok(0), "native {native}");
        s.done(None);
        let mut results = [0; 32];
        s.read(RESULTS, &mut results);
        assert_eq!(results, [0; 32], "every call answers 0");
        let mut user = [0; 12];
        s.read(USER, &mut user);
        assert_eq!(user[..4], 0x1000_0007u32.to_le_bytes());
        assert_eq!(user[4..], [0xa5; 8], "exactly 4 bytes written");
        let mut list = [0; 20];
        s.read(LIST, &mut list);
        let ids: Vec<u32> = list[..16]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        assert_eq!(ids, USERS.map(|(id, _)| id));
        assert_eq!(list[16..], [0xa5; 4], "exactly 16 bytes written");
    }
}

#[test]
fn an_unproven_list_slot_ends_the_session_on_both_backends() {
    for native in [false, true] {
        for n in 0..USERS.len() {
            let s = Setup::new(native, 1, SERVICES.len(), &initial(), |_, data, _| {
                prologue(data)
            });
            let mut dispatcher = s.dispatcher(&SERVICES, false);
            dispatcher.set_local(Local::new(Profile::new(&USERS[..n]).unwrap(), None));
            let refused = Error::UnsupportedProfile;
            assert_eq!(s.run(dispatcher, RUN), Err(refused), "native {native}, {n}");
            s.done(Some(refused));
            let mut list = [0; 16];
            s.read(LIST, &mut list);
            assert_eq!(list, [0; 16], "a refused list writes nothing");
            // With no user the initial-user call is the refused one;
            // otherwise the list call is. A refused call saves no result.
            let unset = u64::from_le_bytes([0xa5; 8]);
            assert_eq!(s.word(RESULTS + 16) == unset, n == 0);
            assert_eq!(s.word(RESULTS + 24), unset);
        }
    }
}

/// The device calls in the shape of the decoded sites: initialization,
/// one open per user with type 0, index 0 and null parameters, a state
/// read into a 128-byte record, then (optionally) the controller
/// information call, then the shutdown closes: the open handle, then the
/// -1 of a never-opened slot. Argument bits above each 32-bit int are set,
/// as a caller may leave them.
mod pad {
    use super::*;
    use nw_exec::services::input::{CONNECTED, Controls, Fixture, NEUTRAL, Sample, Step};

    const SERVICES: [Service; 5] = [
        Service::InputInitialize,
        Service::InputOpen,
        Service::InputRead,
        Service::InputClose,
        Service::InputInformation,
    ];
    const USER: u32 = 0x22;
    const STATE: u64 = 0x200;
    const INFO: u64 = 0x300;
    /// The decoded record size and connected-byte offset, written out
    /// rather than taken from the constants under test.
    const RECORD: usize = 0x80;
    const FLAG: usize = 0x4c;
    const HIGH: u64 = 0xdead_beef_0000_0000;
    /// FreeBSD EBADF (9) and EOPNOTSUPP (45), negated in 64-bit RAX.
    const EBADF: u64 = -9i64 as u64;
    const EOPNOTSUPP: u64 = -45i64 as u64;

    fn prologue(data: u64, information: bool) -> Code {
        let mut asm = Code::default();
        asm.begin();
        asm.call(0);
        asm.save_rax(data + RESULTS);
        asm.imm(7, HIGH | u64::from(USER));
        asm.imm(6, HIGH); // type 0
        asm.imm(2, HIGH); // index 0
        asm.imm(1, 0); // null parameters
        asm.call(1);
        asm.save_rax(data + RESULTS + 8);
        asm.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
        asm.imm(6, data + STATE);
        asm.call(2);
        asm.save_rax(data + RESULTS + 16);
        if information {
            asm.load_rax(data + RESULTS + 8);
            asm.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
            asm.imm(6, data + INFO);
            asm.call(4);
            asm.save_rax(data + RESULTS + 32);
        }
        asm.load_rax(data + RESULTS + 8);
        asm.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
        asm.call(3);
        asm.save_rax(data + RESULTS + 24);
        asm.imm(7, HIGH | u64::from(u32::MAX)); // -1: a never-opened slot
        asm.call(3);
        asm.save_rax(data + RESULTS + 40);
        asm.end();
        asm
    }

    /// The six saved results: init, open, read, close, information, close(-1).
    fn results(s: &Setup) -> [u64; 6] {
        std::array::from_fn(|i| s.word(RESULTS + 8 * i as u64))
    }

    fn local(steps: &[Step]) -> Local {
        Local::new(
            Profile::new(&[(USER, 0)]).unwrap(),
            Some(Box::new(Fixture::new(steps).unwrap())),
        )
    }

    fn connected_at_first_read() -> [Step; 1] {
        let controls = Controls {
            buttons: 1,
            sticks: [0; 4],
            triggers: [255; 2],
        };
        [Step {
            port: 0,
            at: 0,
            sample: Sample::Connected {
                controls,
                focused: true,
            },
        }]
    }

    #[test]
    fn pad_calls_deliver_only_the_connected_byte_on_both_backends() {
        let unfocused = [Step {
            port: 0,
            at: 0,
            sample: Sample::Connected {
                controls: NEUTRAL,
                focused: false,
            },
        }];
        let cases: [(&[Step], u8); 3] = [
            (&connected_at_first_read(), CONNECTED),
            (&unfocused, CONNECTED),
            (&[], 0),
        ];
        for native in [false, true] {
            for (steps, want) in cases {
                let s = Setup::new(
                    native,
                    1,
                    SERVICES.len(),
                    &[0xa5; PAGE as usize],
                    |_, data, _| prologue(data, false),
                );
                let mut dispatcher = s.dispatcher(&SERVICES, false);
                dispatcher.set_local(local(steps));
                assert_eq!(
                    s.run(dispatcher, RUN),
                    Ok(EBADF),
                    "native {native}: the last RAX"
                );
                s.done(None);
                let unset = u64::from_le_bytes([0xa5; 8]);
                assert_eq!(results(&s), [0, 1, 0, 0, unset, EBADF]);
                let mut state = [0; RECORD + 8];
                s.read(STATE, &mut state);
                assert_eq!(state[RECORD..], [0xa5; 8], "nothing past the record");
                let flag = std::mem::take(&mut state[FLAG]);
                assert_eq!(flag, want, "native {native}");
                assert_eq!(state[..RECORD], [0; RECORD], "every other byte zero");
            }
        }
    }

    #[test]
    fn controller_information_answers_an_error_and_the_session_goes_on_on_both_backends() {
        for native in [false, true] {
            let s = Setup::new(
                native,
                1,
                SERVICES.len(),
                &[0xa5; PAGE as usize],
                |_, data, _| prologue(data, true),
            );
            let mut dispatcher = s.dispatcher(&SERVICES, false);
            dispatcher.set_local(local(&connected_at_first_read()));
            assert_eq!(
                s.run(dispatcher, RUN),
                Ok(EBADF),
                "native {native}: the last RAX"
            );
            s.done(None);
            let mut info = [0; 16];
            s.read(INFO, &mut info);
            assert_eq!(info, [0xa5; 16], "the information call writes nothing");
            assert_eq!(results(&s), [0, 1, 0, 0, EOPNOTSUPP, EBADF]);
        }
    }
}
