//! Authored guest programs that call the memory services (#131) through
//! real Machine instructions and the canonical coordinator. Addresses,
//! sizes and memory types are synthetic.
use super::*;
use nw_exec::services::{
    ERROR_BASE, MAP_FIXED, QUERY_INFO_LEN,
    vm::{PAGE as VM_PAGE, Vm, VmConfig},
};

const ARENA_OFFSET: u64 = 0x80_0000;
const ARENA_LEN: u64 = 0x40_0000;
const DIRECT: u64 = 0x10_0000;
const SERVICES: [Service; 13] = [
    Service::DirectAllocate,
    Service::DirectAllocateMain,
    Service::DirectRelease,
    Service::DirectSize,
    Service::VirtualReserve,
    Service::DirectMap,
    Service::DirectMapTyped,
    Service::FlexibleMap,
    Service::FlexibleMapNamed,
    Service::MemoryUnmap,
    Service::MemoryProtect,
    Service::MemoryTypeProtect,
    Service::VirtualQuery,
];
fn id(service: Service) -> u32 {
    SERVICES.iter().position(|s| *s == service).unwrap() as u32
}
/// A console error result as the guest sees it in RAX (sign-extended).
fn err_code(errno: Errno) -> u64 {
    i64::from((ERROR_BASE | errno.0 as u32) as i32) as u64
}

impl Code {
    /// Loads `value` into any of the first ten integer registers.
    fn reg(&mut self, reg: u8, value: u64) {
        if reg < 8 {
            self.imm(reg, value);
        } else {
            self.emit(&[0x49, 0xb8 + reg - 8]);
            self.emit(&value.to_le_bytes());
        }
    }
    /// Calls `service` with up to six register arguments (rdi, rsi, rdx,
    /// rcx, r8, r9) and stores RAX at `result`.
    fn service(&mut self, service: Service, args: &[u64], result: u64) {
        const REGS: [u8; 6] = [7, 6, 2, 1, 8, 9];
        for (&reg, &value) in REGS.iter().zip(args) {
            self.reg(reg, value);
        }
        if args.len() > 6 {
            // The seventh argument is on the stack above the return address.
            self.imm(0, args[6]);
            self.emit(&[0x50]); // push rax
        }
        self.call(id(service));
        if args.len() > 6 {
            self.emit(&[0x48, 0x83, 0xc4, 8]); // add rsp,8
        }
        self.save_rax(result);
    }
    /// Stores `value` at `address`.
    fn store(&mut self, address: u64, value: u64) {
        self.imm(0, value);
        self.save_rax(address);
    }
    /// Copies the word at `from` to `to`.
    fn copy(&mut self, from: u64, to: u64) {
        self.load_rax(from);
        self.save_rax(to);
    }
}

fn config(base: u64) -> VmConfig {
    VmConfig {
        direct_size: DIRECT,
        flexible_size: 0x4_0000,
        arena: GuestVa(base + ARENA_OFFSET),
        arena_len: ARENA_LEN,
    }
}

impl Setup {
    fn memory_session(&self, vm: Vm) -> Result<u64, Error> {
        self.run(self.dispatcher(&SERVICES, false).with_memory(vm), RUN)
    }
    fn vm(&self) -> Vm {
        Vm::new(self.memory.clone(), config(self.base)).unwrap()
    }
}

/// Data page words: 0x00 physical offset, 0x08 reservation, 0x10 and 0x18
/// the first and second mapping, 0x20 flexible mapping, 0x100.. call
/// results, 0x180 the value read back, 0x200 the query record, 0x300 a name.
/// The second mapping of the same physical pages reads what the first
/// wrote: one canonical backing outlives its mappings until release.
#[test]
fn guest_allocates_maps_remaps_queries_unmaps_and_releases_one_backing() {
    let mut initial = vec![0; 0x308];
    initial[0x300..0x305].copy_from_slice(b"heap\0");
    let s = Setup::new(false, 1, SERVICES.len(), &initial, |base, data, _| {
        let arena = base + ARENA_OFFSET;
        let r = |i: u64| data + 0x100 + 8 * i;
        let rw = 0x3;
        let mut code = Code::default();
        code.begin();
        code.service(Service::DirectSize, &[], r(0));
        code.service(
            Service::DirectAllocate,
            &[0, DIRECT, 0x10000, 0x10000, 3, data],
            r(1),
        );
        // A reservation at the arena's lowest hole, then a fixed map inside it.
        code.service(Service::VirtualReserve, &[data + 8, 0x20000, 0, 0], r(2));
        code.copy(data + 8, data + 0x10);
        code.load_rax(data);
        code.emit(&[0x49, 0x89, 0xc0]); // mov r8,rax: the physical offset
        code.reg(7, data + 0x10);
        code.reg(6, 0x10000);
        code.reg(2, rw);
        code.reg(1, u64::from(MAP_FIXED));
        code.reg(9, 0);
        code.call(id(Service::DirectMap));
        code.save_rax(r(3));
        // Write through the first mapping, then unmap it and the rest of
        // the reservation.
        code.load_rax(data + 0x10);
        code.emit(&[0x48, 0x89, 0xc1]); // mov rcx,rax
        code.imm(0, 0x1122_3344_5566_7788);
        code.emit(&[0x48, 0x89, 0x81]); // mov [rcx+0xc000],rax
        code.emit(&0xc000u32.to_le_bytes());
        code.service(Service::MemoryUnmap, &[arena, 0x20000], r(4));
        // Map the upper half again, typed -1 (keep), anywhere; read it.
        code.service(
            Service::DirectMapTyped,
            &[data + 0x18, 0x8000, u64::MAX, 0x13, 0, 0x8000, 0],
            r(5),
        );
        code.load_rax(data + 0x18);
        code.emit(&[0x48, 0x8b, 0x80]); // mov rax,[rax+0x4000]
        code.emit(&0x4000u32.to_le_bytes());
        code.save_rax(data + 0x180);
        code.load_rax(data + 0x18);
        code.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
        code.reg(6, 0);
        code.reg(2, data + 0x200);
        code.reg(1, QUERY_INFO_LEN);
        code.call(id(Service::VirtualQuery));
        code.save_rax(r(6));
        // Read-only, then unmap and release the backing.
        code.load_rax(data + 0x18);
        code.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
        code.reg(6, 0x8000);
        code.reg(2, 0x1);
        code.call(id(Service::MemoryProtect));
        code.save_rax(r(7));
        code.load_rax(data + 0x18);
        code.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
        code.reg(6, 0x8000);
        code.call(id(Service::MemoryUnmap));
        code.save_rax(r(8));
        code.service(Service::DirectRelease, &[0, 0x10000], r(9));
        // Guest-visible errors: unaligned length, null page, empty hole.
        code.service(
            Service::DirectAllocate,
            &[0, DIRECT, 0x1000, 0, 3, data],
            r(10),
        );
        code.service(Service::MemoryUnmap, &[0, VM_PAGE], r(11));
        code.service(
            Service::VirtualQuery,
            &[arena, 0, data + 0x200, QUERY_INFO_LEN],
            r(12),
        );
        // A named flexible mapping, written by the guest.
        code.service(
            Service::FlexibleMapNamed,
            &[data + 0x20, 0x8000, rw, 0, data + 0x300],
            r(13),
        );
        code.load_rax(data + 0x20);
        code.emit(&[0x48, 0x89, 0xc1]); // mov rcx,rax
        code.imm(0, 0x5a5a);
        code.emit(&[0x48, 0x89, 0x01]); // mov [rcx],rax
        code.imm(0, 0x77);
        code.end();
        code
    });
    let before = s.memory.allocated_bytes().unwrap();
    assert_eq!(s.memory_session(s.vm()), Ok(0x77));
    let arena = s.base + ARENA_OFFSET;
    let results: Vec<_> = (0..14).map(|i| s.word(0x100 + 8 * i)).collect();
    assert_eq!(
        results,
        [
            DIRECT,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            err_code(Errno::EINVAL),
            err_code(Errno::EINVAL),
            err_code(Errno::EACCES),
            0,
        ]
    );
    assert_eq!(s.word(0), 0, "lowest physical offset");
    assert_eq!(s.word(8), arena, "reservation at the lowest hole");
    assert_eq!(s.word(0x18), arena, "second mapping at the freed hole");
    assert_eq!(s.word(0x180), 0x1122_3344_5566_7788, "one backing");
    let mut record = [0u8; QUERY_INFO_LEN as usize];
    s.read(0x200, &mut record);
    let field = |at: usize| u64::from_le_bytes(record[at..at + 8].try_into().unwrap());
    assert_eq!(
        (field(0), field(8), field(16)),
        (arena, arena + 0x8000, 0x8000)
    );
    assert_eq!(&record[24..33], &[0x13, 0, 0, 0, 3, 0, 0, 0, 0x12]);
    assert_eq!(&record[33..38], b"anon\0");
    // Only the flexible mapping remains: the direct backing was freed.
    let flexible = s.word(0x20);
    assert_eq!(flexible, arena);
    let mut word = [0; 8];
    s.memory.read_exact(GuestVa(flexible), &mut word).unwrap();
    assert_eq!(u64::from_le_bytes(word), 0x5a5a);
    assert_eq!(s.memory.allocated_bytes().unwrap(), before + 0x8000);
    for at in [arena + 0x10000, arena + 0x20000] {
        assert_eq!(
            s.memory.read_exact(GuestVa(at), &mut word),
            Err(nw_memory::Error::OutOfBounds)
        );
    }
    s.done(None);
}

/// Each program makes one call outside the qualified subset, then stores a
/// marker. The session stops at the call: the marker is never written and
/// canonical memory is unchanged.
#[test]
fn unqualified_calls_stop_the_session_before_any_change() {
    type Case = fn(u64, u64, &mut Code);
    let cases: [(&str, Case); 10] = [
        ("unqualified map flag", |_, data, c| {
            c.service(
                Service::FlexibleMap,
                &[data + 8, 0x8000, 3, 0x1000],
                data + 0x100,
            )
        }),
        ("unmap outside the arena", |_, data, c| {
            c.service(Service::MemoryUnmap, &[data, VM_PAGE], data + 0x100)
        }),
        ("protect the code page", |base, _, c| {
            c.service(
                Service::MemoryProtect,
                &[base, VM_PAGE, 1],
                base + PAGE + 0x100,
            )
        }),
        ("release never allocated", |_, data, c| {
            c.service(Service::DirectRelease, &[0, VM_PAGE], data + 0x100)
        }),
        ("map a never-allocated physical range", |_, data, c| {
            c.service(
                Service::DirectMap,
                &[data + 8, VM_PAGE, 3, 0, 0, 0],
                data + 0x100,
            )
        }),
        ("execute protection", |base, data, c| {
            let arena = base + ARENA_OFFSET;
            c.service(Service::MemoryProtect, &[arena, VM_PAGE, 5], data + 0x100)
        }),
        ("unfixed nonzero hint", |base, data, c| {
            c.store(data + 8, base + ARENA_OFFSET);
            c.service(
                Service::VirtualReserve,
                &[data + 8, VM_PAGE, 0, 0],
                data + 0x100,
            )
        }),
        ("fixed map with a null address", |_, data, c| {
            let fixed = u64::from(MAP_FIXED);
            c.service(
                Service::VirtualReserve,
                &[data + 8, VM_PAGE, fixed, 0],
                data + 0x100,
            )
        }),
        ("record size", |base, data, c| {
            let arena = base + ARENA_OFFSET;
            c.service(
                Service::VirtualQuery,
                &[arena, 0, data + 0x200, 64],
                data + 0x100,
            )
        }),
        ("unterminated name", |_, data, c| {
            c.store(data + 0x300, u64::MAX);
            c.store(data + 0x308, u64::MAX);
            c.store(data + 0x310, u64::MAX);
            c.store(data + 0x318, u64::MAX);
            c.service(
                Service::FlexibleMapNamed,
                &[data + 8, 0x8000, 3, 0, data + 0x300],
                data + 0x100,
            )
        }),
    ];
    for (name, case) in cases {
        let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
            let mut code = Code::default();
            code.begin();
            code.store(data + 0x100, 0xdead);
            case(base, data, &mut code);
            code.store(data + 0x108, 0x1);
            code.end();
            code
        });
        let before = s.memory.allocated_bytes().unwrap();
        let mappings = s.memory.snapshot_mappings(64).unwrap().entries().len();
        assert_eq!(
            s.memory_session(s.vm()),
            Err(Error::UnsupportedProfile),
            "{name}"
        );
        assert_eq!((s.word(0x100), s.word(0x108)), (0xdead, 0), "{name}");
        assert_eq!(s.memory.allocated_bytes().unwrap(), before, "{name}");
        assert_eq!(
            s.memory.snapshot_mappings(64).unwrap().entries().len(),
            mappings,
            "{name}"
        );
        s.done(Some(Error::UnsupportedProfile));
    }
}

/// A double release, a map of a released range and an overlapping
/// no-overwrite map: the first two stop the session; the third is ENOMEM.
#[test]
fn released_and_double_released_ranges_are_refused() {
    for (map_after_release, expected) in [(false, 0), (true, 1)] {
        let s = Setup::new(false, 1, SERVICES.len(), &[], |_, data, _| {
            let mut code = Code::default();
            code.begin();
            code.service(
                Service::DirectAllocateMain,
                &[VM_PAGE, 0, 3, data],
                data + 0x100,
            );
            code.service(Service::DirectRelease, &[0, VM_PAGE], data + 0x108);
            if map_after_release {
                code.service(
                    Service::DirectMap,
                    &[data + 8, VM_PAGE, 3, 0, 0, 0],
                    data + 0x110,
                );
            } else {
                code.service(Service::DirectRelease, &[0, VM_PAGE], data + 0x110);
            }
            code.store(data + 0x118, 1);
            code.end();
            code
        });
        let before = s.memory.allocated_bytes().unwrap();
        assert_eq!(s.memory_session(s.vm()), Err(Error::UnsupportedProfile));
        assert_eq!(
            (s.word(0x100), s.word(0x108), s.word(0x110), s.word(0x118)),
            (0, 0, 0, 0),
            "{expected}"
        );
        assert_eq!(s.memory.allocated_bytes().unwrap(), before);
        s.done(Some(Error::UnsupportedProfile));
    }
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        let arena = base + ARENA_OFFSET;
        let flags = u64::from(MAP_FIXED | nw_exec::services::MAP_NO_OVERWRITE);
        let mut code = Code::default();
        code.begin();
        code.store(data + 8, arena);
        code.store(data + 0x10, arena + VM_PAGE);
        let fixed = u64::from(MAP_FIXED);
        code.service(
            Service::FlexibleMap,
            &[data + 8, 2 * VM_PAGE, 3, fixed],
            data + 0x100,
        );
        code.service(
            Service::FlexibleMap,
            &[data + 0x10, VM_PAGE, 3, flags],
            data + 0x108,
        );
        code.imm(0, 0);
        code.end();
        code
    });
    let before = s.memory.allocated_bytes().unwrap();
    assert_eq!(s.memory_session(s.vm()), Ok(0));
    assert_eq!((s.word(0x100), s.word(0x108)), (0, err_code(Errno::ENOMEM)));
    assert_eq!(s.word(0x10), s.base + ARENA_OFFSET + VM_PAGE, "unchanged");
    // The refused second backing was freed; the first stays mapped.
    assert_eq!(
        s.memory.allocated_bytes().unwrap(),
        before + 2 * VM_PAGE as usize
    );
    s.done(None);
}

/// An output pointer that faults stops the session and allocates nothing;
/// a Vm over another address space and a native port are refused.
#[test]
fn faulting_outputs_foreign_services_and_native_ports_are_refused() {
    let s = Setup::new(false, 1, SERVICES.len(), &[], |_, data, _| {
        let mut code = Code::default();
        code.begin();
        code.service(
            Service::DirectAllocateMain,
            &[VM_PAGE, 0, 3, 0x10],
            data + 0x100,
        );
        code.end();
        code
    });
    let before = s.memory.allocated_bytes().unwrap();
    let error = s.memory_session(s.vm()).unwrap_err();
    assert_eq!(s.memory.allocated_bytes().unwrap(), before);
    assert_eq!(s.word(0x100), 0);
    s.done(Some(error));

    let s = Setup::new(false, 1, SERVICES.len(), &[], |_, data, _| {
        let mut code = Code::default();
        code.begin();
        code.service(Service::DirectSize, &[], data + 0x100);
        code.end();
        code
    });
    let foreign = Memory::with_backend(1 << 20, Backend::Model);
    let vm = Vm::new(foreign, config(s.base)).unwrap();
    assert_eq!(s.memory_session(vm), Err(Error::StaleCapability));
    assert_eq!(s.word(0x100), 0);
    s.done(Some(Error::StaleCapability));

    // A native port lends exact pointers, so topology never changes under
    // it: queries and allocation work, the first map stops the session.
    let s = Setup::new(true, 1, SERVICES.len(), &[], |base, data, _| {
        let mut code = Code::default();
        code.begin();
        code.service(Service::DirectSize, &[], data + 0x100);
        code.service(
            Service::DirectAllocateMain,
            &[VM_PAGE, 0, 3, data],
            data + 0x108,
        );
        code.store(data + 8, base + ARENA_OFFSET);
        code.service(
            Service::DirectMap,
            &[data + 8, VM_PAGE, 3, u64::from(MAP_FIXED), 0, 0],
            data + 0x110,
        );
        code.store(data + 0x118, 1);
        code.end();
        code
    });
    let before = s.memory.snapshot_mappings(64).unwrap().entries().len();
    assert_eq!(s.memory_session(s.vm()), Err(Error::UnsupportedProfile));
    assert_eq!(
        (s.word(0x100), s.word(0x108), s.word(0x110), s.word(0x118)),
        (DIRECT, 0, 0, 0)
    );
    assert_eq!(
        s.memory.snapshot_mappings(64).unwrap().entries().len(),
        before
    );
    s.done(Some(Error::UnsupportedProfile));
}

/// A map whose output word lies in the range it replaces would have to be
/// undone if the write faulted: it stops the session before any change.
#[test]
fn output_inside_the_changed_range_stops_before_the_change() {
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        let arena = base + ARENA_OFFSET;
        let fixed = u64::from(MAP_FIXED);
        let mut code = Code::default();
        code.begin();
        code.store(data + 8, arena);
        code.service(
            Service::FlexibleMap,
            &[data + 8, VM_PAGE, 3, fixed],
            data + 0x100,
        );
        // The new mapping's first word is the next call's in/out address.
        code.store(arena, arena);
        code.service(
            Service::FlexibleMap,
            &[arena, VM_PAGE, 3, fixed],
            data + 0x108,
        );
        code.store(data + 0x110, 1);
        code.end();
        code
    });
    let before = s.memory.allocated_bytes().unwrap();
    assert_eq!(s.memory_session(s.vm()), Err(Error::UnsupportedProfile));
    assert_eq!((s.word(0x100), s.word(0x108), s.word(0x110)), (0, 0, 0));
    // The first mapping and its bytes are intact; the second backing was
    // never kept.
    let mut word = [0; 8];
    let arena = s.base + ARENA_OFFSET;
    s.memory.read_exact(GuestVa(arena), &mut word).unwrap();
    assert_eq!(u64::from_le_bytes(word), arena);
    assert_eq!(
        s.memory.allocated_bytes().unwrap(),
        before + VM_PAGE as usize
    );
    s.done(Some(Error::UnsupportedProfile));
}

/// A flexible map refused by the native port frees the backing it made.
#[test]
fn native_refusal_frees_the_flexible_backing() {
    let s = Setup::new(true, 1, SERVICES.len(), &[], |base, data, _| {
        let mut code = Code::default();
        code.begin();
        code.store(data + 8, base + ARENA_OFFSET);
        let fixed = u64::from(MAP_FIXED);
        code.service(
            Service::FlexibleMap,
            &[data + 8, VM_PAGE, 3, fixed],
            data + 0x100,
        );
        code.store(data + 0x108, 1);
        code.end();
        code
    });
    let before = s.memory.allocated_bytes().unwrap();
    assert_eq!(s.memory_session(s.vm()), Err(Error::UnsupportedProfile));
    assert_eq!((s.word(0x100), s.word(0x108)), (0, 0));
    assert_eq!(s.memory.allocated_bytes().unwrap(), before);
    s.done(Some(Error::UnsupportedProfile));
}

/// Typed maps keep the allocation's memory type: asking for another type
/// would retype every alias, which is unmeasured, so the session stops with
/// the allocation unmapped.
#[test]
fn typed_map_with_another_memory_type_stops_the_session() {
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        let fixed = u64::from(MAP_FIXED);
        let mut code = Code::default();
        code.begin();
        code.service(
            Service::DirectAllocateMain,
            &[VM_PAGE, 0, 3, data],
            data + 0x100,
        );
        code.store(data + 8, base + ARENA_OFFSET);
        code.service(
            Service::DirectMapTyped,
            &[data + 8, VM_PAGE, 4, 3, fixed, 0, 0],
            data + 0x108,
        );
        code.store(data + 0x110, 1);
        code.end();
        code
    });
    let mappings = s.memory.snapshot_mappings(64).unwrap().entries().len();
    assert_eq!(s.memory_session(s.vm()), Err(Error::UnsupportedProfile));
    assert_eq!((s.word(0x100), s.word(0x108), s.word(0x110)), (0, 0, 0));
    assert_eq!(s.word(8), s.base + ARENA_OFFSET, "no address written");
    assert_eq!(
        s.memory.snapshot_mappings(64).unwrap().entries().len(),
        mappings
    );
    s.done(Some(Error::UnsupportedProfile));
}

/// A second mapping of pages that are already mapped succeeds in one public
/// console report and is EBUSY without an aliasing call in emulators: the
/// session stops with the first mapping and its bytes intact.
#[test]
fn second_mapping_of_mapped_pages_stops_the_session() {
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        let arena = base + ARENA_OFFSET;
        let fixed = u64::from(MAP_FIXED);
        let mut code = Code::default();
        code.begin();
        code.service(
            Service::DirectAllocateMain,
            &[0x8000, 0, 3, data],
            data + 0x100,
        );
        code.store(data + 8, arena);
        code.service(
            Service::DirectMap,
            &[data + 8, 0x8000, 3, fixed, 0, 0],
            data + 0x108,
        );
        code.store(arena + VM_PAGE, 0x99);
        code.store(data + 0x10, arena + 0x10000);
        code.service(
            Service::DirectMap,
            &[data + 0x10, VM_PAGE, 3, fixed, VM_PAGE, 0],
            data + 0x110,
        );
        code.store(data + 0x118, 1);
        code.end();
        code
    });
    assert_eq!(s.memory_session(s.vm()), Err(Error::UnsupportedProfile));
    assert_eq!(
        (s.word(0x100), s.word(0x108), s.word(0x110), s.word(0x118)),
        (0, 0, 0, 0)
    );
    let arena = s.base + ARENA_OFFSET;
    assert_eq!(s.word(0x10), arena + 0x10000, "no address written");
    let mut word = [0; 8];
    s.memory
        .read_exact(GuestVa(arena + VM_PAGE), &mut word)
        .unwrap();
    assert_eq!(u64::from_le_bytes(word), 0x99);
    assert_eq!(
        s.memory.read_exact(GuestVa(arena + 0x10000), &mut word),
        Err(nw_memory::Error::OutOfBounds)
    );
    s.done(Some(Error::UnsupportedProfile));
}

/// Another owner pins the mapping table, as a GPU submission's frozen
/// snapshot does when it runs outside a GPU phase. A flexible map then
/// changes nothing, frees its backing and stops the session with `Busy`,
/// not as a failed edit (docs/AUDIT_175_FIXES.md). The coordinator's own GPU
/// phase ends before services run, so it never causes this.
#[test]
fn a_map_while_another_owner_pins_the_table_stops_cleanly_with_busy() {
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        let mut code = Code::default();
        code.begin();
        code.store(data + 8, base + ARENA_OFFSET);
        code.service(
            Service::FlexibleMap,
            &[data + 8, VM_PAGE, 3, u64::from(MAP_FIXED)],
            data + 0x100,
        );
        code.store(data + 0x108, 1);
        code.end();
        code
    });
    let before = s.memory.allocated_bytes().unwrap();
    let mappings = s.memory.snapshot_mappings(64).unwrap().entries().len();
    let table = s.memory.snapshot_mappings(64).unwrap();
    assert_eq!(s.memory_session(s.vm()), Err(Error::Busy));
    drop(table);
    assert_eq!((s.word(0x100), s.word(0x108)), (0, 0));
    assert_eq!(s.memory.allocated_bytes().unwrap(), before);
    assert_eq!(
        s.memory.snapshot_mappings(64).unwrap().entries().len(),
        mappings
    );
    s.done(Some(Error::Busy));
}

#[path = "memory_acceptance.rs"]
mod acceptance;

#[test]
fn auxiliary_protection_metadata_roundtrips_without_granting_cpu_access() {
    for (prot, reported) in [
        (0x40, 0x40),
        (0x80, 0xc0),
        (0xc0, 0xc0),
        (0x82, 0xc3),
        (0xf2, 0xf3),
        (0xf3, 0xf3),
    ] {
        let s = Setup::new(false, 1, SERVICES.len(), &[0; 0x300], |base, data, _| {
            let arena = base + ARENA_OFFSET;
            let mut c = Code::default();
            c.begin();
            c.service(
                Service::DirectAllocate,
                &[0, DIRECT, VM_PAGE, VM_PAGE, 3, data],
                data + 0x100,
            );
            c.service(
                Service::DirectMap,
                &[data + 8, VM_PAGE, prot, 0, 0, 0],
                data + 0x108,
            );
            c.service(
                Service::VirtualQuery,
                &[arena, 0, data + 0x180, QUERY_INFO_LEN],
                data + 0x110,
            );
            if prot & 2 != 0 {
                c.store(arena, 0x1234);
                c.copy(arena, data + 0x120);
            }
            c.service(
                Service::MemoryProtect,
                &[arena, VM_PAGE, 0x80],
                data + 0x118,
            );
            c.service(
                Service::VirtualQuery,
                &[arena, 0, data + 0x200, QUERY_INFO_LEN],
                data + 0x128,
            );
            c.imm(0, 0x77);
            c.end();
            c
        });
        assert_eq!(s.memory_session(s.vm()), Ok(0x77));
        for at in [0x100, 0x108, 0x110, 0x118, 0x128] {
            assert_eq!(s.word(at), 0);
        }
        let mut bytes = [0; 4];
        s.read(0x180 + 24, &mut bytes);
        assert_eq!(u32::from_le_bytes(bytes), reported);
        s.read(0x200 + 24, &mut bytes);
        assert_eq!(u32::from_le_bytes(bytes), 0xc0);
        if prot & 2 != 0 {
            assert_eq!(s.word(0x120), 0x1234);
        }
        assert!(
            s.memory
                .read_exact(GuestVa(s.base + ARENA_OFFSET), &mut bytes)
                .is_err()
        );
        assert!(
            s.memory
                .write_exact(GuestVa(s.base + ARENA_OFFSET), &bytes)
                .is_err()
        );
        s.done(None);
    }
}
