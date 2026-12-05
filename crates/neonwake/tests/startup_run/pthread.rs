//! Authored guest code binding the pthread startup adapters through a public
//! provider manifest (docs/PTHREAD_ADAPTER.md). The guest checks each answer
//! itself and traps (`ud2`) on any other value, so only a full pass reaches
//! `entry-returned`. Passing this fixture is not a title launch.
use super::*;

/// Bound services, in import order; the import after them is never bound.
/// The catalog admits each family only whole.
const SERVICES: [&str; 10] = [
    "KernelMutexAttrInit",
    "KernelMutexAttrSetType",
    "KernelMutexAttrDestroy",
    "KernelMutexAttrGetType",
    "KernelMutexInit",
    "KernelMutexLock",
    "KernelMutexTrylock",
    "KernelMutexUnlock",
    "KernelMutexDestroy",
    "PosixCondBroadcast",
];
const ATTR_INIT: usize = 0;
const ATTR_SET: usize = 1;
const ATTR_DESTROY: usize = 2;
const ATTR_GET: usize = 3;
const INIT: usize = 4;
const LOCK: usize = 5;
const TRYLOCK: usize = 6;
const UNLOCK: usize = 7;
const DESTROY: usize = 8;
const BROADCAST: usize = 9;
/// An absent condition wait: no provider is bound for it.
const COND_WAIT: usize = SERVICES.len();

// Stack slots below the 0x48-byte frame.
const ATTR: u8 = 0x10;
const MUTEX: u8 = 0x18;
const COND: u8 = 0x20;
const STATIC: u8 = 0x28;
const TYPE: u8 = 0x30;

/// The kernel status low dword; `cmp rax,imm32` sign-extends it, so the
/// guest checks the full signed 64-bit RAX.
const fn status(errno: u32) -> u32 {
    0x8002_0000 | errno
}
const EPERM: u32 = status(1);
const EDEADLK: u32 = status(11);
const EBUSY: u32 = status(16);
const EINVAL: u32 = status(22);

enum Arg {
    Zero,
    Slot(u8),
    Value(u32),
}

struct Guest<'a> {
    code: Vec<u8>,
    slots: &'a [u64],
}
impl Guest<'_> {
    /// Calls import `index` with up to three arguments and traps unless RAX
    /// is `expect` sign-extended.
    fn call(&mut self, index: usize, args: &[Arg], expect: u32) {
        self.set_args(args);
        self.invoke(index);
        self.code.extend_from_slice(&[0x48, 0x3d]); // cmp rax,imm32
        self.code.extend_from_slice(&expect.to_le_bytes());
        self.code.extend_from_slice(&[0x74, 2, 0x0f, 0x0b]); // je +2; ud2
    }
    fn set_args(&mut self, args: &[Arg]) {
        for (arg, reg) in args.iter().zip([7u8, 6, 2]) {
            match *arg {
                Arg::Zero => self.code.extend_from_slice(&[0x31, 0xc0 | reg << 3 | reg]),
                Arg::Slot(at) => {
                    self.code
                        .extend_from_slice(&[0x48, 0x8d, 0x44 | reg << 3, 0x24, at])
                }
                Arg::Value(value) => {
                    self.code.push(0xb8 + reg);
                    self.code.extend_from_slice(&value.to_le_bytes());
                }
            }
        }
    }
    fn invoke(&mut self, index: usize) {
        self.code.extend_from_slice(&[0x49, 0xbb]); // mov r11,slot
        self.code
            .extend_from_slice(&self.slots[index].to_le_bytes());
        self.code
            .extend_from_slice(&[0x4d, 0x8b, 0x1b, 0x41, 0xff, 0xd3]); // mov r11,[r11]; call r11
    }
}

/// The module and manifest. With `wait`, the guest ends holding a mutex in
/// an unbound condition wait instead of returning.
fn fixture(wait: bool) -> (Temp, Temp) {
    let mut spec = Spec::importer();
    spec.attrs.clear();
    spec.symbols.clear();
    spec.relocs.clear();
    let mut manifest = String::new();
    for i in 0..=SERVICES.len() {
        let nid = format!("PTH{i:08}");
        spec.symbols.push(Sym {
            name: format!("{nid}#B#C").into_bytes(),
            ..Sym::import()
        });
        spec.relocs.push((7, (i + 1) as u32));
        if let Some(service) = SERVICES.get(i) {
            manifest.push_str(&format!(
                "service {service} module 0x102 library 0x7 {nid}\n"
            ));
        }
    }
    let slots = import_slots(&spec, &Extras::default());
    let mut g = Guest {
        code: vec![0x48, 0x83, 0xec, 0x48], // sub rsp,0x48: an aligned frame
        slots: &slots,
    };
    for at in [ATTR, MUTEX, COND, STATIC] {
        g.code
            .extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, at, 0, 0, 0, 0]); // mov qword [rsp+at],0
    }
    use Arg::{Slot, Value, Zero};
    // A recursive attribute that a refused type update keeps, a mutex from
    // it, then the attribute destroyed.
    g.call(ATTR_INIT, &[Slot(ATTR)], 0);
    g.call(ATTR_SET, &[Slot(ATTR), Value(2)], 0);
    g.call(ATTR_SET, &[Slot(ATTR), Value(9)], EINVAL);
    g.call(ATTR_GET, &[Slot(ATTR), Slot(TYPE)], 0);
    g.code
        .extend_from_slice(&[0x83, 0x7c, 0x24, TYPE, 2, 0x74, 2, 0x0f, 0x0b]); // cmp dword [rsp+TYPE],2; je +2; ud2
    g.call(INIT, &[Slot(MUTEX), Slot(ATTR), Zero], 0);
    g.call(ATTR_DESTROY, &[Slot(ATTR)], 0);
    g.call(ATTR_SET, &[Slot(ATTR), Value(2)], EINVAL);
    // Depth two, a refused destroy, the final unlock, then a stale handle.
    g.call(LOCK, &[Slot(MUTEX)], 0);
    g.call(TRYLOCK, &[Slot(MUTEX)], 0);
    g.call(DESTROY, &[Slot(MUTEX)], EBUSY);
    g.call(UNLOCK, &[Slot(MUTEX)], 0);
    g.call(UNLOCK, &[Slot(MUTEX)], 0);
    g.call(UNLOCK, &[Slot(MUTEX)], EPERM);
    g.call(DESTROY, &[Slot(MUTEX)], 0);
    g.call(LOCK, &[Slot(MUTEX)], EINVAL);
    // A static slot initializes lazily as an error-checking mutex.
    g.call(UNLOCK, &[Slot(STATIC)], EPERM);
    g.call(TRYLOCK, &[Slot(STATIC)], 0);
    g.call(LOCK, &[Slot(STATIC)], EDEADLK);
    g.call(LOCK, &[Zero], EINVAL);
    // Broadcast with no waiter: lazily initialized, then known; POSIX
    // answers a positive errno.
    g.call(BROADCAST, &[Slot(COND)], 0);
    g.call(BROADCAST, &[Slot(COND)], 0);
    g.call(BROADCAST, &[Zero], 22);
    if wait {
        g.set_args(&[Slot(COND), Slot(STATIC)]);
        g.invoke(COND_WAIT);
    } else {
        g.call(UNLOCK, &[Slot(STATIC)], 0);
        g.call(DESTROY, &[Slot(STATIC)], 0);
    }
    g.code
        .extend_from_slice(&[0x48, 0x83, 0xc4, 0x48, 0x31, 0xc0, 0xc3]); // add rsp; xor eax,eax; ret
    let input = Temp::new(&bytes_with(
        &spec,
        Role::Main,
        &[],
        &Extras {
            code: g.code,
            ..Default::default()
        },
    ));
    (input, Temp::new(manifest.as_bytes()))
}

#[test]
fn pthread_adapters_run_from_guest_code_and_tear_down_cleanly() {
    for (wait, outcome) in [
        (false, r#""class":"entry-returned""#),
        // The condition wait is not a service: the run stops at the call
        // with the mutex still held, and nothing reports success.
        (
            true,
            r#""stage":"run","class":"deferred-import","reason":"missing-import""#,
        ),
    ] {
        let (input, manifest) = fixture(wait);
        let text = report(&[
            "--deferred-stops".as_ref(),
            "--providers".as_ref(),
            manifest.0.as_os_str(),
            input.0.as_os_str(),
        ]);
        for field in [
            outcome,
            r#""initialization_complete":true,"entry_started":true"#,
            r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#,
        ] {
            assert!(text.contains(field), "{field} in {text}");
        }
    }
}

#[test]
fn affinity_query_runs_only_with_explicit_cpu_topology() {
    let services = [
        "KernelThreadAttrInit",
        "KernelThreadAttrDestroy",
        "KernelThreadAttrGetAffinity",
        "ThreadSelf",
        "KernelThreadAttrGet",
    ];
    for (cpus, mask) in [(0, 0u64), (1, 1), (6, 63), (64, u64::MAX)] {
        let mut spec = Spec::importer();
        spec.attrs.clear();
        spec.symbols.clear();
        spec.relocs.clear();
        let mut manifest = String::new();
        for (i, service) in services.iter().enumerate() {
            let nid = format!("AFF{i:08}");
            spec.symbols.push(Sym {
                name: format!("{nid}#B#C").into_bytes(),
                ..Sym::import()
            });
            spec.relocs.push((7, (i + 1) as u32));
            manifest.push_str(&format!(
                "service {service} module 0x102 library 0x7 {nid}\n"
            ));
        }
        let slots = import_slots(&spec, &Extras::default());
        let mut g = Guest {
            code: vec![0x48, 0x83, 0xec, 0x48],
            slots: &slots,
        };
        g.call(0, &[Arg::Slot(ATTR)], 0);
        for snapshot in [false, true] {
            if snapshot {
                g.invoke(3); // self
                g.code
                    .extend_from_slice(&[0x48, 0x89, 0xc7, 0x48, 0x8d, 0x74, 0x24, ATTR]);
                g.invoke(4); // snapshot into attr
            }
            // Eight-byte canaries on both sides of the output.
            for at in [0x28, 0x30, 0x38] {
                g.code
                    .extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, at, 0x5a, 0x5a, 0x5a, 0x5a]);
            }
            g.call(2, &[Arg::Slot(ATTR), Arg::Slot(0x30)], 0);
            g.code.extend_from_slice(&[0x48, 0xb8]);
            g.code.extend_from_slice(&mask.to_le_bytes());
            g.code
                .extend_from_slice(&[0x48, 0x39, 0x44, 0x24, 0x30, 0x74, 2, 0x0f, 0x0b]);
            for at in [0x28, 0x38] {
                g.code.extend_from_slice(&[
                    0x48, 0x81, 0x7c, 0x24, at, 0x5a, 0x5a, 0x5a, 0x5a, 0x74, 2, 0x0f, 0x0b,
                ]);
            }
        }
        g.call(1, &[Arg::Slot(ATTR)], 0);
        g.call(2, &[Arg::Slot(ATTR), Arg::Slot(0x30)], EINVAL);
        g.code
            .extend_from_slice(&[0x48, 0x83, 0xc4, 0x48, 0x31, 0xc0, 0xc3]);
        let input = Temp::new(&bytes_with(
            &spec,
            Role::Main,
            &[],
            &Extras {
                code: g.code,
                ..Default::default()
            },
        ));
        let manifest = Temp::new(manifest.as_bytes());
        let count = cpus.to_string();
        let mut args = vec![
            "--deferred-stops".as_ref(),
            "--providers".as_ref(),
            manifest.0.as_os_str(),
        ];
        if cpus != 0 {
            args.extend([
                std::ffi::OsStr::new("--guest-cpus"),
                std::ffi::OsStr::new(&count),
            ]);
        }
        args.push(input.0.as_os_str());
        let text = report(&args);
        assert!(
            text.contains(&format!("\"guest_cpu_count\":{cpus}")),
            "{text}"
        );
        assert!(
            text.contains(if cpus == 0 {
                r#""reason":"unsupported-profile""#
            } else {
                r#""class":"entry-returned""#
            }),
            "{text}"
        );
        assert!(
            text.contains(r#""pool_cleanup_failed":false,"storage_cleanup_failed":false"#),
            "{text}"
        );
    }
}
