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
