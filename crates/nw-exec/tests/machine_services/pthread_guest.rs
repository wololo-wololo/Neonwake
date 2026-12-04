//! Authored guest code for the pthread startup adapters (docs/PTHREAD_ADAPTER.md):
//! every call is a real `call r11` from guest instructions, and every answer
//! is the RAX the guest stored. Expected values are written from the
//! documented contract, not computed with the services' own helpers.
use super::*;

const SERVICES: [Service; 13] = [
    Service::KernelMutexAttrInit,
    Service::KernelMutexAttrDestroy,
    Service::KernelMutexAttrSetType,
    Service::KernelMutexAttrGetType,
    Service::KernelMutexInit,
    Service::KernelMutexDestroy,
    Service::KernelMutexLock,
    Service::KernelMutexTrylock,
    Service::KernelMutexUnlock,
    Service::PosixMutexLock,
    Service::PosixMutexUnlock,
    Service::PosixCondBroadcast,
    Service::ErrnoLocation,
];
const ATTR_INIT: u32 = 0;
const ATTR_DESTROY: u32 = 1;
const ATTR_SET: u32 = 2;
const ATTR_GET: u32 = 3;
const INIT: u32 = 4;
const DESTROY: u32 = 5;
const LOCK: u32 = 6;
const TRYLOCK: u32 = 7;
const UNLOCK: u32 = 8;
const POSIX_LOCK: u32 = 9;
const POSIX_UNLOCK: u32 = 10;
const BROADCAST: u32 = 11;
const ERRNO: u32 = 12;
/// Bound to a diagnostic trap: the absent condition wait.
const COND_WAIT: u32 = SERVICES.len() as u32;

// Data-page slots, each followed by an untouched 0xa5 guard word.
const ATTR: u64 = 0x100;
const MUTEX: u64 = 0x110;
const CHECKED: u64 = 0x120;
const STATIC0: u64 = 0x130;
const STATIC1: u64 = 0x140;
const ATTR2: u64 = 0x150;
const UNNAMED: u64 = 0x160;
const TYPE1: u64 = 0x170;
const TYPE2: u64 = 0x178;
const TYPE3: u64 = 0x180;
const COND0: u64 = 0x190;
const COND1: u64 = 0x1a0;
const ERRNO_AT: u64 = 0x1b0;
const MARK: u64 = 0x1c0;
const NAME: u64 = 0x200; // "fixture\0"
const UNTERMINATED: u64 = 0x300; // 0xa5 for more than the 256-byte cap
const RECORDS: u64 = 0x800;
/// A zero (static-initializer) slot inside the read-only code page.
const ROM: u64 = 0x3000;
/// Not mapped: between the code/data pages and the thread pool.
const HOLE: u64 = 0x80000;
const GUARD: u8 = 0xa5;
const SENTINEL: u32 = 0x5eed_0bad;

/// The kernel adapter's signed 32-bit SCE status, sign-extended into RAX.
const fn status(errno: u64) -> u64 {
    0xffff_ffff_8002_0000 | errno
}
const EPERM: u64 = 1;
const EDEADLK: u64 = 11;
const EFAULT: u64 = 14;
const EBUSY: u64 = 16;
const EINVAL: u64 = 22;

struct Step {
    what: &'static str,
    import: u32,
    args: [u64; 3],
    rax: u64,
}
/// A step whose missing trailing arguments are zero.
fn step(what: &'static str, import: u32, given: &[u64], rax: u64) -> Step {
    let mut args = [0; 3];
    args[..given.len()].copy_from_slice(given);
    Step {
        what,
        import,
        args,
        rax,
    }
}

struct At {
    data: u64,
    rom: u64,
    /// The last four mapped bytes before an unmapped page.
    truncated: u64,
    hole: u64,
}
impl At {
    fn new(base: u64) -> Self {
        Self {
            data: base + PAGE,
            rom: base + ROM,
            truncated: base + 3 * PAGE - 4,
            hole: base + HOLE,
        }
    }
    fn d(&self, offset: u64) -> u64 {
        self.data + offset
    }
}

fn initial() -> Vec<u8> {
    let mut page = vec![GUARD; PAGE as usize];
    for slot in [ATTR, MUTEX, CHECKED, STATIC0, ATTR2, COND0] {
        page[slot as usize..][..8].fill(0);
    }
    page[STATIC1 as usize..][..8].copy_from_slice(&1u64.to_le_bytes());
    page[COND1 as usize..][..8].copy_from_slice(&1u64.to_le_bytes());
    page[NAME as usize..][..8].copy_from_slice(b"fixture\0");
    page
}

/// `errno = SENTINEL`; each step's call and stored RAX; the final errno word
/// after them; then, when `tail` is set, a call to it and a MARK store that
/// must never run.
fn program(at: &At, steps: &[Step], tail: Option<u32>) -> Code {
    let mut asm = Code::default();
    asm.begin();
    asm.call(ERRNO);
    asm.save_rax(at.d(ERRNO_AT));
    asm.imm(2, u64::from(SENTINEL));
    asm.emit(&[0x89, 0x10]); // mov [rax],edx
    for (index, step) in steps.iter().enumerate() {
        for (reg, value) in [7, 6, 2].into_iter().zip(step.args) {
            asm.imm(reg, value);
        }
        asm.call(step.import);
        asm.save_rax(at.d(RECORDS + 8 * index as u64));
    }
    asm.load_rax(at.d(ERRNO_AT));
    asm.emit(&[0x8b, 0x00]); // mov eax,[rax]
    asm.save_rax(at.d(RECORDS + 8 * steps.len() as u64));
    if let Some(import) = tail {
        asm.imm(7, at.d(COND0));
        asm.imm(6, at.d(STATIC1));
        asm.call(import);
        asm.imm(0, 1);
        asm.save_rax(at.d(MARK));
    }
    asm.imm(0, 0);
    asm.end();
    asm.at(ROM as usize);
    asm.emit(&[0; 8]);
    asm
}

/// Runs the program of `steps` on both canonical backends, checks every
/// stored answer, the unchanged errno word and the read-only slot, then
/// hands the finished setup and step count to `check`.
fn run(
    steps: fn(&At) -> Vec<Step>,
    tail: Option<u32>,
    expected: Result<u64, Error>,
    mut check: impl FnMut(&Setup, usize),
) {
    for native in [false, true] {
        let s = Setup::new(native, 1, SERVICES.len(), &initial(), |base, _, _| {
            let at = At::new(base);
            program(&at, &steps(&at), tail)
        });
        let at = At::new(s.base);
        let list = steps(&at);
        assert_eq!(
            s.run(s.dispatcher(&SERVICES, tail.is_some()), RUN),
            expected,
            "native {native}"
        );
        s.done(expected.err());
        let answers: Vec<_> = (0u64..)
            .zip(&list)
            .map(|(i, step)| (step.what, s.word(RECORDS + 8 * i)))
            .collect();
        let wanted: Vec<_> = list.iter().map(|step| (step.what, step.rax)).collect();
        assert_eq!(answers, wanted, "native {native}");
        // Neither convention writes errno, success or failure.
        let errno = s.word(RECORDS + 8 * list.len() as u64);
        assert_eq!(errno, u64::from(SENTINEL), "native {native}");
        let mut rom = [0xff; 8];
        s.memory.read_exact(GuestVa(at.rom), &mut rom).unwrap();
        assert_eq!(rom, [0; 8], "native {native}");
        check(&s, list.len());
    }
}

/// The data page outside the answer records, with the opaque live handle
/// words at `live` checked as such and then taken as they are.
fn assert_page(s: &Setup, records: usize, changed: &[(u64, &[u8])], live: &[u64]) {
    let mut expected = initial();
    for &(offset, bytes) in changed {
        expected[offset as usize..][..bytes.len()].copy_from_slice(bytes);
    }
    let mut actual = vec![0; PAGE as usize];
    s.read(0, &mut actual);
    for &slot in live {
        let id = s.word(slot);
        assert!(id > 2, "a live slot holds an opaque handle, not {id:#x}");
        expected[slot as usize..][..8].copy_from_slice(&id.to_le_bytes());
    }
    let skip = |e: &mut [u8], at: u64, len: usize| {
        let at = at as usize;
        e[at..at + len].copy_from_slice(&actual[at..at + len]);
    };
    skip(&mut expected, ERRNO_AT, 8);
    skip(&mut expected, RECORDS, 8 * (records + 1));
    // Every refused call, including the truncated tail word, left its slot
    // and its neighbours exactly as authored.
    let first = actual.iter().zip(&expected).position(|(a, e)| a != e);
    assert_eq!(first, None, "first changed data-page byte");
}

fn kernel_steps(at: &At) -> Vec<Step> {
    let d = |offset| at.d(offset);
    vec![
        // Attributes: default type, a set, refused sets that must keep it,
        // a refused output.
        step("attr init", ATTR_INIT, &[d(ATTR)], 0),
        step("attr default type", ATTR_GET, &[d(ATTR), d(TYPE1)], 0),
        // An `int` argument is the low half of its register.
        step(
            "attr recursive",
            ATTR_SET,
            &[d(ATTR), 0xdead_beef_0000_0002],
            0,
        ),
        step("attr type 5", ATTR_SET, &[d(ATTR), 5], status(EINVAL)),
        step(
            "attr type -1",
            ATTR_SET,
            &[d(ATTR), u64::MAX],
            status(EINVAL),
        ),
        step("attr get recursive", ATTR_GET, &[d(ATTR), d(TYPE2)], 0),
        step(
            "attr get to rom",
            ATTR_GET,
            &[d(ATTR), at.rom],
            status(EFAULT),
        ),
        step("attr get to null", ATTR_GET, &[d(ATTR), 0], status(EFAULT)),
        // Two mapped bytes cannot hold the four-byte type.
        step(
            "attr get to tail",
            ATTR_GET,
            &[d(ATTR), at.truncated + 2],
            status(EFAULT),
        ),
        // A mutex created from it outlives the attribute.
        step("init from attr", INIT, &[d(MUTEX), d(ATTR)], 0),
        step("attr destroy", ATTR_DESTROY, &[d(ATTR)], 0),
        step(
            "attr destroyed",
            ATTR_GET,
            &[d(ATTR), d(TYPE3)],
            status(EINVAL),
        ),
        step(
            "attr destroy again",
            ATTR_DESTROY,
            &[d(ATTR)],
            status(EINVAL),
        ),
        // Recursive depth three, two unlocks, still held, final unlock.
        step("rec lock 1", LOCK, &[d(MUTEX)], 0),
        step("rec lock 2", LOCK, &[d(MUTEX)], 0),
        step("rec trylock 3", TRYLOCK, &[d(MUTEX)], 0),
        step("rec destroy held 3", DESTROY, &[d(MUTEX)], status(EBUSY)),
        step("rec unlock 3", UNLOCK, &[d(MUTEX)], 0),
        step("rec unlock 2", UNLOCK, &[d(MUTEX)], 0),
        step("rec destroy held 1", DESTROY, &[d(MUTEX)], status(EBUSY)),
        step("rec unlock 1", UNLOCK, &[d(MUTEX)], 0),
        step("rec unlock unowned", UNLOCK, &[d(MUTEX)], status(EPERM)),
        step("rec destroy", DESTROY, &[d(MUTEX)], 0),
        step("destroyed lock", LOCK, &[d(MUTEX)], status(EINVAL)),
        step("destroyed trylock", TRYLOCK, &[d(MUTEX)], status(EINVAL)),
        step("destroyed unlock", UNLOCK, &[d(MUTEX)], status(EINVAL)),
        step("destroyed destroy", DESTROY, &[d(MUTEX)], status(EINVAL)),
        // A named default (error-checking) mutex.
        step("checked init", INIT, &[d(CHECKED), 0, d(NAME)], 0),
        step("checked lock", LOCK, &[d(CHECKED)], 0),
        step("checked self-lock", LOCK, &[d(CHECKED)], status(EDEADLK)),
        step("checked trylock", TRYLOCK, &[d(CHECKED)], status(EBUSY)),
        step("checked unlock", UNLOCK, &[d(CHECKED)], 0),
        step("checked unlock again", UNLOCK, &[d(CHECKED)], status(EPERM)),
        step("checked destroy", DESTROY, &[d(CHECKED)], 0),
        // Static slots: unlock refuses without initializing; locking does.
        step("static0 unlock", UNLOCK, &[d(STATIC0)], status(EPERM)),
        step("static0 destroy", DESTROY, &[d(STATIC0)], 0),
        step("static0 trylock", TRYLOCK, &[d(STATIC0)], 0),
        step("static0 self-lock", LOCK, &[d(STATIC0)], status(EDEADLK)),
        step("static0 unlock", UNLOCK, &[d(STATIC0)], 0),
        step("static0 destroy", DESTROY, &[d(STATIC0)], 0),
        step("static1 unlock", UNLOCK, &[d(STATIC1)], status(EPERM)),
        step("static1 lock", LOCK, &[d(STATIC1)], 0),
        step("static1 self-lock", LOCK, &[d(STATIC1)], status(EDEADLK)),
        step("static1 unlock", UNLOCK, &[d(STATIC1)], 0),
        // A live attribute handle is not a mutex handle.
        step("attr2 init", ATTR_INIT, &[d(ATTR2)], 0),
        step("attr as mutex", LOCK, &[d(ATTR2)], status(EINVAL)),
        step("attr2 destroy", ATTR_DESTROY, &[d(ATTR2)], 0),
        // Null, read-only, truncated and unmapped slots.
        step("attr init null", ATTR_INIT, &[0], status(EINVAL)),
        step("attr init rom", ATTR_INIT, &[at.rom], status(EFAULT)),
        step("attr init tail", ATTR_INIT, &[at.truncated], status(EFAULT)),
        step(
            "attr set tail",
            ATTR_SET,
            &[at.truncated, 2],
            status(EFAULT),
        ),
        step("attr destroy rom", ATTR_DESTROY, &[at.rom], status(EFAULT)),
        step("init null", INIT, &[0], status(EINVAL)),
        step("init rom", INIT, &[at.rom], status(EFAULT)),
        step("init tail", INIT, &[at.truncated], status(EFAULT)),
        step("init hole", INIT, &[at.hole], status(EFAULT)),
        step(
            "init tail attr",
            INIT,
            &[d(UNNAMED), at.truncated],
            status(EFAULT),
        ),
        step(
            "init stale attr",
            INIT,
            &[d(UNNAMED), d(ATTR)],
            status(EINVAL),
        ),
        step(
            "init long name",
            INIT,
            &[d(UNNAMED), 0, d(UNTERMINATED)],
            status(EINVAL),
        ),
        step("lock null", LOCK, &[0], status(EINVAL)),
        step("lock rom static", LOCK, &[at.rom], status(EFAULT)),
        step("trylock rom static", TRYLOCK, &[at.rom], status(EFAULT)),
        step("lock tail", LOCK, &[at.truncated], status(EFAULT)),
        step("lock hole", LOCK, &[at.hole], status(EFAULT)),
        step("unlock tail", UNLOCK, &[at.truncated], status(EFAULT)),
        step("destroy tail", DESTROY, &[at.truncated], status(EFAULT)),
        step("destroy null", DESTROY, &[0], status(EINVAL)),
    ]
}

#[test]
fn kernel_mutex_adapters_from_guest_code_keep_state_and_answer_sce_status() {
    run(kernel_steps, None, Ok(0), |s, steps| {
        assert_page(
            s,
            steps,
            &[
                (ATTR, &[0; 8]),
                (MUTEX, &2u64.to_le_bytes()),
                (CHECKED, &2u64.to_le_bytes()),
                (STATIC0, &2u64.to_le_bytes()),
                (ATTR2, &[0; 8]),
                (TYPE1, &1u32.to_le_bytes()),
                (TYPE2, &2u32.to_le_bytes()),
            ],
            &[STATIC1],
        );
    });
}

fn posix_steps(at: &At) -> Vec<Step> {
    let d = |offset| at.d(offset);
    vec![
        // POSIX answers are positive errno values; the slot state is shared
        // with the kernel adapter.
        step("posix unlock static", POSIX_UNLOCK, &[d(STATIC0)], EPERM),
        step("posix lock static", POSIX_LOCK, &[d(STATIC0)], 0),
        step("posix self-lock", POSIX_LOCK, &[d(STATIC0)], EDEADLK),
        step("kernel trylock held", TRYLOCK, &[d(STATIC0)], status(EBUSY)),
        step("mutex as condition", BROADCAST, &[d(STATIC0)], EINVAL),
        step("kernel destroy held", DESTROY, &[d(STATIC0)], status(EBUSY)),
        step("posix unlock", POSIX_UNLOCK, &[d(STATIC0)], 0),
        step("posix unlock unowned", POSIX_UNLOCK, &[d(STATIC0)], EPERM),
        step("kernel destroy", DESTROY, &[d(STATIC0)], 0),
        step("posix lock destroyed", POSIX_LOCK, &[d(STATIC0)], EINVAL),
        step(
            "posix unlock destroyed",
            POSIX_UNLOCK,
            &[d(STATIC0)],
            EINVAL,
        ),
        step("posix lock null", POSIX_LOCK, &[0], EINVAL),
        step("posix lock rom static", POSIX_LOCK, &[at.rom], EFAULT),
        step("posix lock tail", POSIX_LOCK, &[at.truncated], EFAULT),
        step("posix lock hole", POSIX_LOCK, &[at.hole], EFAULT),
        step("posix unlock tail", POSIX_UNLOCK, &[at.truncated], EFAULT),
        // Broadcast with no waiter: lazy static init, then a known handle.
        step("broadcast static", BROADCAST, &[d(COND0)], 0),
        step("broadcast again", BROADCAST, &[d(COND0)], 0),
        step("broadcast destroyed", BROADCAST, &[d(COND1)], EINVAL),
        step("broadcast null", BROADCAST, &[0], EINVAL),
        step("broadcast rom static", BROADCAST, &[at.rom], EFAULT),
        step("broadcast tail", BROADCAST, &[at.truncated], EFAULT),
        step("broadcast hole", BROADCAST, &[at.hole], EFAULT),
        step("condition as mutex", POSIX_LOCK, &[d(COND0)], EINVAL),
    ]
}

#[test]
fn posix_mutex_and_broadcast_from_guest_code_answer_positive_errno() {
    run(posix_steps, None, Ok(0), |s, steps| {
        assert_page(s, steps, &[(STATIC0, &2u64.to_le_bytes())], &[COND0]);
    });
}

/// No condition-wait service is admitted: a guest that reaches one stops the
/// session; nothing after it runs and nothing reports success.
#[test]
fn an_unbound_condition_wait_after_a_broadcast_stops_instead_of_succeeding() {
    let error = Error::MissingImport;
    let wait_steps = |at: &At| {
        let mut steps = posix_steps(at);
        steps.push(step("hold wait mutex", POSIX_LOCK, &[at.d(STATIC1)], 0));
        steps
    };
    run(wait_steps, Some(COND_WAIT), Err(error), |s, steps| {
        assert_eq!(s.word(MARK), u64::from_le_bytes([GUARD; 8]));
        assert_page(
            s,
            steps,
            &[(STATIC0, &2u64.to_le_bytes())],
            &[COND0, STATIC1],
        );
    });
}
