//! Acceptance checks of #131 (docs/DIRECT_MEMORY_ACCEPTANCE.md): real guest
//! calls through the session driver show one backing per allocation, refuse
//! stale, double and foreign ownership at every entry point, and leave
//! canonical memory exactly as it was when a call fails. Some states another
//! owner creates (a lease, a pinned table, a foreign mapping) are set up by
//! the host before the guest runs, through the same mechanism the services
//! use. Addresses, sizes and memory types are synthetic.
use super::*;
use nw_exec::services::{
    MAP_NO_OVERWRITE,
    vm::{Area, Kind, MAX_AREAS, PROT_CPU_READ, PROT_CPU_WRITE},
};
use nw_memory::{MAX_CPU_EPOCH_MAPPINGS, Mapping};

const RW: u16 = PROT_CPU_READ | PROT_CPU_WRITE;
const FIXED: u64 = MAP_FIXED as u64;
const EXCLUSIVE: u64 = (MAP_FIXED | MAP_NO_OVERWRITE) as u64;
/// Written before the call under test; a call that never returns leaves it.
const UNSET: u64 = 0xdead;
/// Written after the call under test; absent when the session stopped.
const MARK: u64 = 0x6d61_726b;
/// Words of guest data: 0x100 the call's result, 0x108 the marker.
const RESULT: u64 = 0x100;
const MARKER: u64 = 0x108;
/// Outside every arena, where another owner maps.
const OUTSIDE: u64 = 0x7000_0000_0000;

/// A canonical mapping without its generation: start, length, backing,
/// offset and protection.
type Entry = (u64, u64, BackingId, usize, Protection);

impl Setup {
    fn arena(&self) -> u64 {
        self.base + ARENA_OFFSET
    }
    /// The canonical mappings overlapping `[start, start + len)`.
    fn entries_in(&self, start: u64, len: u64) -> Vec<Entry> {
        let table = self
            .memory
            .snapshot_mappings(MAX_CPU_EPOCH_MAPPINGS)
            .unwrap();
        table
            .entries()
            .iter()
            .filter(|e| {
                let r = e.mapping.range();
                r.start().0 < start + len && r.start().0 + r.len() > start
            })
            .map(|e| {
                let r = e.mapping.range();
                (r.start().0, r.len(), e.backing, e.offset, e.protection)
            })
            .collect()
    }
    /// The arena's canonical mappings and the bytes of every live backing.
    fn state(&self) -> (Vec<Entry>, usize) {
        (
            self.entries_in(self.arena(), ARENA_LEN),
            self.memory.allocated_bytes().unwrap(),
        )
    }
    /// Runs `edit` as another owner of canonical memory would before the
    /// guest runs: in a sealed epoch, through the coordinator's refreeze.
    fn owner_edit<T>(&self, edit: impl FnOnce(&Memory) -> Result<T, Error>) -> T {
        let c = &self.coordinator;
        let quiet = c.quiesce(Duration::from_secs(5)).unwrap();
        let mut sealed = c.seal(quiet).map_err(|e| e.1).unwrap();
        let value = c.refreeze(&mut sealed, edit).unwrap();
        c.resume(sealed).map_err(|e| e.1).unwrap();
        value
    }
    /// Another owner's read (or write) lease of `mapping`, taken in a sealed
    /// epoch and held while the guest runs. Panics if the guest cannot resume
    /// with it.
    fn owner_lease(&self, mapping: Mapping, write: bool) -> nw_memory::CpuLease {
        let c = &self.coordinator;
        let quiet = c.quiesce(Duration::from_secs(5)).unwrap();
        let mut sealed = c.seal(quiet).map_err(|e| e.1).unwrap();
        let lease = c
            .refreeze(&mut sealed, |m| {
                Ok(if write {
                    m.try_lease(mapping)?
                } else {
                    m.try_lease_read(mapping)?
                })
            })
            .unwrap();
        c.resume(sealed).map_err(|e| e.1).unwrap();
        lease
    }
    fn mapping_at(&self, at: u64) -> Mapping {
        self.memory.resolve(range(at, 1)).unwrap()
    }
    fn guest_word(&self, at: u64) -> u64 {
        let mut word = [0; 8];
        self.memory.read_exact(GuestVa(at), &mut word).unwrap();
        u64::from_le_bytes(word)
    }
    /// The canonical backing and content version of the mapping at `at`.
    fn version_at(&self, at: u64) -> (BackingId, u64) {
        self.memory
            .try_lease_read(self.mapping_at(at))
            .unwrap()
            .backing_version()
            .unwrap()
    }
    /// The session failed with `error` before the call under test returned,
    /// and canonical memory is `before`.
    fn stopped(&self, result: Result<u64, Error>, error: Error, before: &(Vec<Entry>, usize)) {
        assert_eq!(result, Err(error));
        assert_eq!((self.word(RESULT), self.word(MARKER)), (UNSET, 0));
        assert_eq!(&self.state(), before);
        self.done(Some(error));
    }
}

/// A guest program: `setup`, then the call under test (its result at
/// [`RESULT`]), then the marker, then return 0.
fn program(arena: u64, data: u64, setup: impl FnOnce(&mut Code), call: Case) -> Code {
    let mut code = Code::default();
    code.begin();
    setup(&mut code);
    code.store(data + RESULT, UNSET);
    call(arena, data, &mut code);
    code.store(data + MARKER, MARK);
    code.imm(0, 0);
    code.end();
    code
}
type Case = fn(u64, u64, &mut Code);
/// Guest code that runs before the call under test.
type Prelude = fn(u64, u64, &mut Code);

/// Initial data: a mapping name at 0x300.
fn named() -> Vec<u8> {
    let mut initial = vec![0; 0x308];
    initial[0x300..0x305].copy_from_slice(b"heap\0");
    initial
}

/// A `Vm` with one two-page direct allocation (physical 0, type 3) whose
/// first `pages` pages are mapped read/write at the arena's start, made by
/// the mechanism before the guest runs. Returns it, the allocation's backing
/// and the alias.
fn prepare(s: &Setup, pages: u64) -> (Vm, BackingId, Mapping) {
    let mut vm = s.vm();
    let phys = vm
        .allocate(0, DIRECT, 2 * VM_PAGE, VM_PAGE, 3)
        .unwrap()
        .unwrap();
    assert_eq!(phys, 0);
    let area = Area::new(pages * VM_PAGE, Kind::Direct { phys }, RW, 3, false);
    let (at, change) = vm
        .plan_place(Some(s.arena()), area, VM_PAGE, false)
        .unwrap();
    s.owner_edit(|memory| vm.apply(memory, change)?.map_err(|_| Error::Host));
    let backing = vm.allocations().next().unwrap().1.backing;
    (vm, backing, s.mapping_at(at))
}

/// The entry points that read the arena's canonical table, each with a call
/// that succeeds over the prepared state, and whether it edits an alias.
const AUDITED: [(&str, bool, Case); 9] = [
    ("reserve", false, |_, data, c| {
        c.service(
            Service::VirtualReserve,
            &[data + 8, VM_PAGE, 0, 0],
            data + RESULT,
        )
    }),
    ("direct map", true, |_, data, c| {
        c.service(
            Service::DirectMap,
            &[data + 8, VM_PAGE, 3, 0, VM_PAGE, 0],
            data + RESULT,
        )
    }),
    ("typed map", true, |_, data, c| {
        c.service(
            Service::DirectMapTyped,
            &[data + 8, VM_PAGE, u64::MAX, 3, 0, VM_PAGE, 0],
            data + RESULT,
        )
    }),
    ("flexible map", true, |_, data, c| {
        c.service(
            Service::FlexibleMap,
            &[data + 8, VM_PAGE, 3, 0],
            data + RESULT,
        )
    }),
    ("named flexible map", true, |_, data, c| {
        c.service(
            Service::FlexibleMapNamed,
            &[data + 8, VM_PAGE, 3, 0, data + 0x300],
            data + RESULT,
        )
    }),
    ("unmap", true, |arena, data, c| {
        c.service(Service::MemoryUnmap, &[arena, VM_PAGE], data + RESULT)
    }),
    ("protect", true, |arena, data, c| {
        c.service(Service::MemoryProtect, &[arena, VM_PAGE, 1], data + RESULT)
    }),
    ("typed protect", true, |arena, data, c| {
        c.service(
            Service::MemoryTypeProtect,
            &[arena, VM_PAGE, 3, 1],
            data + RESULT,
        )
    }),
    ("query", false, |arena, data, c| {
        c.service(
            Service::VirtualQuery,
            &[arena, 0, data + 0x200, QUERY_INFO_LEN],
            data + RESULT,
        )
    }),
];

/// What another owner did to the arena after the `Vm` was made.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Tamper {
    Nothing,
    /// Mapped its own page into the arena.
    Foreign,
    /// Unmapped the service's alias.
    Removed,
    /// Changed the protection of the service's alias.
    Reprotected,
}
const TAMPERS: [Tamper; 4] = [
    Tamper::Nothing,
    Tamper::Foreign,
    Tamper::Removed,
    Tamper::Reprotected,
];
fn tamper(s: &Setup, alias: Mapping, how: Tamper) {
    match how {
        Tamper::Nothing => {}
        Tamper::Foreign => {
            let other = s.memory.allocate(VM_PAGE as usize).unwrap();
            let at = s.arena() + ARENA_LEN - 4 * VM_PAGE;
            s.owner_edit(|m| Ok(m.map(range(at, VM_PAGE), other, 0, Protection::Read)?));
        }
        Tamper::Removed => s.owner_edit(|m| Ok(m.unmap(alias)?)),
        Tamper::Reprotected => s.owner_edit(|m| Ok(m.protect(alias, Protection::Read)?)),
    }
}

/// Every entry point that reads the arena answers over the service's own
/// state, and stops with no change once another owner mapped into the
/// arena, removed one of its aliases or changed an alias's protection. The
/// last two are stale state: a query must not report the removed alias as
/// mapped, and an edit must not fail halfway over it.
#[test]
fn every_arena_entry_point_refuses_foreign_and_stale_state() {
    for how in TAMPERS {
        for (name, _, call) in AUDITED {
            let s = Setup::new(false, 1, SERVICES.len(), &named(), |base, data, _| {
                program(base + ARENA_OFFSET, data, |_| {}, call)
            });
            let (vm, _, alias) = prepare(&s, 1);
            tamper(&s, alias, how);
            let before = s.state();
            let result = s.memory_session(vm);
            if how == Tamper::Nothing {
                assert_eq!(result, Ok(0), "{name}");
                assert_eq!((s.word(RESULT), s.word(MARKER)), (0, MARK), "{name}");
                s.done(None);
            } else {
                eprintln!("{name} {how:?}");
                s.stopped(result, Error::UnsupportedProfile, &before);
            }
        }
    }
}

/// Allocation, release and the size query do not read the arena, so they
/// keep working whatever another owner did there.
#[test]
fn allocation_entry_points_do_not_depend_on_the_arena() {
    for how in TAMPERS {
        let s = Setup::new(false, 1, SERVICES.len(), &[], |_, data, _| {
            let mut code = Code::default();
            code.begin();
            code.service(Service::DirectSize, &[], data + 0x100);
            code.service(
                Service::DirectAllocateMain,
                &[VM_PAGE, 0, 3, data],
                data + 0x108,
            );
            code.service(
                Service::DirectRelease,
                &[2 * VM_PAGE, VM_PAGE],
                data + 0x110,
            );
            code.imm(0, 0);
            code.end();
            code
        });
        let (vm, _, alias) = prepare(&s, 1);
        tamper(&s, alias, how);
        let before = s.state();
        assert_eq!(s.memory_session(vm), Ok(0), "{how:?}");
        assert_eq!(
            (s.word(0x100), s.word(0x108), s.word(0x110), s.word(0)),
            (DIRECT, 0, 0, 2 * VM_PAGE),
            "{how:?}"
        );
        assert_eq!(s.state(), before, "{how:?}");
        s.done(None);
    }
}

/// A `Vm` over another address space is refused at every entry point before
/// the call reads an argument.
#[test]
fn every_entry_point_refuses_another_address_space() {
    for service in SERVICES {
        let s = Setup::new(false, 1, SERVICES.len(), &[], |_, data, _| {
            let mut code = Code::default();
            code.begin();
            code.store(data + RESULT, UNSET);
            code.service(service, &[], data + RESULT);
            code.store(data + MARKER, MARK);
            code.end();
            code
        });
        let before = s.state();
        let foreign = Memory::with_backend(1 << 20, Backend::Model);
        let vm = Vm::new(foreign.clone(), config(s.base)).unwrap();
        eprintln!("{service:?}");
        s.stopped(s.memory_session(vm), Error::StaleCapability, &before);
        assert_eq!(foreign.allocated_bytes().unwrap(), 0);
    }
}

/// The native (exact-address) port lends pointers, so it never changes
/// topology: allocation, reservations, queries and release work, and every
/// alias edit stops with no change.
#[test]
fn native_port_serves_what_needs_no_edit_and_refuses_every_alias_edit() {
    let s = Setup::new(true, 1, SERVICES.len(), &[], |base, data, _| {
        let arena = base + ARENA_OFFSET;
        let r = |i: u64| data + 0x100 + 8 * i;
        let mut code = Code::default();
        code.begin();
        code.service(Service::DirectSize, &[], r(0));
        code.service(
            Service::DirectAllocateMain,
            &[2 * VM_PAGE, 0, 3, data],
            r(1),
        );
        code.service(
            Service::VirtualReserve,
            &[data + 8, 2 * VM_PAGE, 0, 0],
            r(2),
        );
        code.service(
            Service::VirtualQuery,
            &[arena + 0x10_0000, 0, data + 0x200, QUERY_INFO_LEN],
            r(3),
        );
        code.service(Service::MemoryUnmap, &[arena, 2 * VM_PAGE], r(4));
        code.service(Service::MemoryUnmap, &[arena, 2 * VM_PAGE], r(5));
        code.service(Service::DirectRelease, &[0, 2 * VM_PAGE], r(6));
        code.imm(0, 0);
        code.end();
        code
    });
    let before = s.state();
    assert_eq!(s.memory_session(s.vm()), Ok(0));
    let results: Vec<_> = (0..7).map(|i| s.word(0x100 + 8 * i)).collect();
    assert_eq!(results, [DIRECT, 0, 0, err_code(Errno::EACCES), 0, 0, 0]);
    assert_eq!((s.word(0), s.word(8)), (0, s.arena()));
    assert_eq!(s.state(), before);
    s.done(None);

    for (name, edits, call) in AUDITED {
        if !edits {
            continue;
        }
        let s = Setup::new(true, 1, SERVICES.len(), &named(), |base, data, _| {
            program(base + ARENA_OFFSET, data, |_| {}, call)
        });
        let (vm, _, _) = prepare(&s, 1);
        let at = s.arena();
        s.owner_edit(|m| Ok(m.write_exact(GuestVa(at), b"kept")?));
        let before = s.state();
        eprintln!("native {name}");
        s.stopped(s.memory_session(vm), Error::UnsupportedProfile, &before);
        assert_eq!(s.guest_word(s.arena()) as u32, u32::from_le_bytes(*b"kept"));
    }
}

/// Every alias and split piece of one allocation is the allocation's one
/// canonical backing at the matching offset, with one content version, and
/// no other backing is made for it. The guest maps two pages, writes both,
/// makes the second read-only (a split), unmaps the first and maps it again
/// elsewhere, then reads back what it wrote through the first mapping.
#[test]
fn aliases_and_split_pieces_are_one_backing_with_one_version() {
    const FIRST: u64 = 0x1111_2222_3333_4444;
    const SECOND: u64 = 0x5555_6666_7777_8888;
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        let arena = base + ARENA_OFFSET;
        let r = |i: u64| data + 0x100 + 8 * i;
        let mut code = Code::default();
        code.begin();
        code.service(
            Service::DirectAllocateMain,
            &[2 * VM_PAGE, 0, 3, data],
            r(0),
        );
        code.store(data + 8, arena);
        code.service(
            Service::DirectMap,
            &[data + 8, 2 * VM_PAGE, 3, FIXED, 0, 0],
            r(1),
        );
        code.store(arena, FIRST);
        code.store(arena + VM_PAGE, SECOND);
        code.service(Service::MemoryProtect, &[arena + VM_PAGE, VM_PAGE, 1], r(2));
        code.service(Service::MemoryUnmap, &[arena, VM_PAGE], r(3));
        code.store(data + 0x10, arena + 0x10000);
        code.service(
            Service::DirectMap,
            &[data + 0x10, VM_PAGE, 3, FIXED, 0, 0],
            r(4),
        );
        code.copy(arena + 0x10000, data + 0x180);
        code.imm(0, 0);
        code.end();
        code
    });
    let before = s.memory.allocated_bytes().unwrap();
    assert_eq!(s.memory_session(s.vm()), Ok(0));
    let results: Vec<_> = (0..5).map(|i| s.word(0x100 + 8 * i)).collect();
    assert_eq!(results, [0; 5]);
    assert_eq!(s.word(0x180), FIRST);
    let arena = s.arena();
    let entries = s.state().0;
    let backing = entries[0].2;
    assert_eq!(
        entries,
        [
            (
                arena + VM_PAGE,
                VM_PAGE,
                backing,
                VM_PAGE as usize,
                Protection::Read
            ),
            (arena + 0x10000, VM_PAGE, backing, 0, Protection::ReadWrite),
        ]
    );
    // One backing of the allocation's size, shared by both aliases with one
    // version; nothing else was allocated.
    assert_eq!(
        s.memory.allocated_bytes().unwrap(),
        before + 2 * VM_PAGE as usize
    );
    assert_eq!(s.version_at(arena + VM_PAGE), s.version_at(arena + 0x10000));
    assert_eq!(s.version_at(arena + VM_PAGE).0, backing);
    // One ordered version stream: a write through the alias of the first
    // page advances the version seen through the read-only second page.
    let (_, version) = s.version_at(arena + VM_PAGE);
    s.memory
        .write_exact(GuestVa(arena + 0x10000), &7u64.to_le_bytes())
        .unwrap();
    assert!(s.version_at(arena + VM_PAGE).1 > version);
    assert_eq!(s.guest_word(arena + VM_PAGE), SECOND);
    s.done(None);
}

/// Guest errors over ranges of several areas change nothing, and the guest
/// continues over the earlier state: a typed protect across direct and
/// flexible pages is ENOTSUP with the direct page still writable and
/// reported unchanged; an exclusive map or reservation over a hole and a
/// mapping is ENOMEM with the hole still a hole; a second unmap of the same
/// pages succeeds and changes nothing.
#[test]
fn guest_errors_over_several_areas_change_nothing_and_the_guest_continues() {
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        let arena = base + ARENA_OFFSET;
        let r = |i: u64| data + 0x100 + 8 * i;
        let mut code = Code::default();
        code.begin();
        code.service(Service::DirectAllocateMain, &[VM_PAGE, 0, 3, data], r(0));
        code.store(data + 8, arena);
        code.service(
            Service::DirectMap,
            &[data + 8, VM_PAGE, 3, FIXED, 0, 0],
            r(1),
        );
        code.store(data + 0x10, arena + VM_PAGE);
        code.service(
            Service::FlexibleMap,
            &[data + 0x10, VM_PAGE, 3, FIXED],
            r(2),
        );
        code.store(arena, 0x11);
        code.store(arena + VM_PAGE, 0x22);
        code.service(
            Service::MemoryTypeProtect,
            &[arena, 2 * VM_PAGE, 3, 1],
            r(3),
        );
        code.store(arena + 8, 0x33);
        code.service(
            Service::VirtualQuery,
            &[arena, 0, data + 0x200, QUERY_INFO_LEN],
            r(4),
        );
        code.store(data + 0x18, arena + 0x10000);
        code.service(
            Service::FlexibleMap,
            &[data + 0x18, VM_PAGE, 3, FIXED],
            r(5),
        );
        code.store(data + 0x20, arena + 0xc000);
        code.service(
            Service::FlexibleMap,
            &[data + 0x20, 2 * VM_PAGE, 3, EXCLUSIVE],
            r(6),
        );
        code.store(data + 0x28, arena + 0xc000);
        code.service(
            Service::VirtualReserve,
            &[data + 0x28, 2 * VM_PAGE, EXCLUSIVE, 0],
            r(7),
        );
        code.service(
            Service::VirtualQuery,
            &[arena + 0xc000, 0, data + 0x280, QUERY_INFO_LEN],
            r(8),
        );
        code.service(Service::MemoryUnmap, &[arena + 0x10000, VM_PAGE], r(9));
        code.service(Service::MemoryUnmap, &[arena + 0x10000, VM_PAGE], r(10));
        code.imm(0, 0);
        code.end();
        code
    });
    let before = s.memory.allocated_bytes().unwrap();
    assert_eq!(s.memory_session(s.vm()), Ok(0));
    let results: Vec<_> = (0..11).map(|i| s.word(0x100 + 8 * i)).collect();
    let (enotsup, enomem) = (err_code(Errno::EOPNOTSUPP), err_code(Errno::ENOMEM));
    assert_eq!(
        results,
        [
            0,
            0,
            0,
            enotsup,
            0,
            0,
            enomem,
            enomem,
            err_code(Errno::EACCES),
            0,
            0
        ]
    );
    let arena = s.arena();
    let mut record = [0u8; QUERY_INFO_LEN as usize];
    s.read(0x200, &mut record);
    assert_eq!(&record[24..33], &[3, 0, 0, 0, 3, 0, 0, 0, 0x12]);
    assert_eq!(
        (s.word(0x20), s.word(0x28)),
        (arena + 0xc000, arena + 0xc000),
        "no address written"
    );
    assert_eq!(
        (
            s.guest_word(arena),
            s.guest_word(arena + 8),
            s.guest_word(arena + VM_PAGE)
        ),
        (0x11, 0x33, 0x22)
    );
    let entries = s.state().0;
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.0, e.1, e.3, e.4))
            .collect::<Vec<_>>(),
        [
            (arena, VM_PAGE, 0, Protection::ReadWrite),
            (arena + VM_PAGE, VM_PAGE, 0, Protection::ReadWrite),
        ]
    );
    // The direct backing and the one flexible backing still mapped.
    assert_eq!(
        s.memory.allocated_bytes().unwrap(),
        before + 2 * VM_PAGE as usize
    );
    s.done(None);
}

/// A protect across a direct page and a reservation is outside the subset:
/// the session stops with the direct page's protection and bytes unchanged.
#[test]
fn protect_across_a_reservation_stops_with_nothing_changed() {
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        let arena = base + ARENA_OFFSET;
        program(
            arena,
            data,
            |code| {
                code.service(
                    Service::DirectAllocateMain,
                    &[VM_PAGE, 0, 3, data],
                    data + 0x120,
                );
                code.store(data + 8, arena);
                code.service(
                    Service::DirectMap,
                    &[data + 8, VM_PAGE, 3, FIXED, 0, 0],
                    data + 0x110,
                );
                code.store(data + 0x10, arena + VM_PAGE);
                code.service(
                    Service::VirtualReserve,
                    &[data + 0x10, VM_PAGE, FIXED, 0],
                    data + 0x118,
                );
                code.store(arena, 0x44);
            },
            |arena, data, c| {
                c.service(
                    Service::MemoryProtect,
                    &[arena, 2 * VM_PAGE, 1],
                    data + RESULT,
                )
            },
        )
    });
    let before = s.memory.allocated_bytes().unwrap();
    let result = s.memory_session(s.vm());
    let arena = s.arena();
    let entries = s.state().0;
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (entries[0].0, entries[0].1, entries[0].4),
        (arena, VM_PAGE, Protection::ReadWrite)
    );
    assert_eq!((s.word(0x110), s.word(0x118)), (0, 0));
    assert_eq!(s.guest_word(arena), 0x44);
    let after = (entries, before + VM_PAGE as usize);
    s.stopped(result, Error::UnsupportedProfile, &after);
}

/// A typed map of a released range and an exclusive reservation over a
/// reservation are outside the subset: the session stops and nothing of
/// either call remains.
#[test]
fn released_and_reserved_ranges_cannot_be_taken_twice() {
    let cases: [(&str, Prelude, Case); 2] = [
        (
            "typed map of a released range",
            |_, data, code| {
                code.service(
                    Service::DirectAllocateMain,
                    &[VM_PAGE, 0, 3, data],
                    data + 0x118,
                );
                code.service(Service::DirectRelease, &[0, VM_PAGE], data + 0x110);
            },
            |_, data, c| {
                c.service(
                    Service::DirectMapTyped,
                    &[data + 8, VM_PAGE, u64::MAX, 3, 0, 0, 0],
                    data + RESULT,
                )
            },
        ),
        (
            "exclusive reservation over a reservation",
            |arena, data, code| {
                code.store(data + 0x10, arena);
                code.service(
                    Service::VirtualReserve,
                    &[data + 0x10, VM_PAGE, FIXED, 0],
                    data + 0x110,
                );
            },
            |arena, data, c| {
                c.store(data + 8, arena);
                c.service(
                    Service::VirtualReserve,
                    &[data + 8, VM_PAGE, EXCLUSIVE, 0],
                    data + RESULT,
                )
            },
        ),
    ];
    for (name, setup, call) in cases {
        let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
            let arena = base + ARENA_OFFSET;
            program(arena, data, |code| setup(arena, data, code), call)
        });
        let before = s.state();
        let result = s.memory_session(s.vm());
        eprintln!("{name}");
        assert_eq!((s.word(0x110), s.word(0x118)), (0, 0));
        s.stopped(result, Error::UnsupportedProfile, &before);
    }
}

/// Another owner pins the mapping table (as a GPU submission's frozen
/// snapshot does outside a GPU phase). A protect that would split an alias,
/// and a fixed map over an area, stop with `Busy` at their first canonical
/// step: nothing changed, the alias keeps even its handle and its bytes, and
/// the flexible backing made for the map is freed.
#[test]
fn edits_while_another_owner_pins_the_table_stop_with_busy_unchanged() {
    let cases: [(&str, Case); 2] = [
        ("protect that splits an alias", |arena, data, c| {
            c.service(
                Service::MemoryProtect,
                &[arena + VM_PAGE, VM_PAGE, 1],
                data + RESULT,
            )
        }),
        ("fixed map over an area", |arena, data, c| {
            c.store(data + 8, arena);
            c.service(
                Service::FlexibleMap,
                &[data + 8, VM_PAGE, 3, FIXED],
                data + RESULT,
            )
        }),
    ];
    for (name, call) in cases {
        let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
            program(base + ARENA_OFFSET, data, |_| {}, call)
        });
        let (vm, _, alias) = prepare(&s, 2);
        let at = s.arena() + VM_PAGE;
        s.owner_edit(|m| Ok(m.write_exact(GuestVa(at), b"kept")?));
        let before = s.state();
        let table = s.memory.snapshot_mappings(64).unwrap();
        let result = s.memory_session(vm);
        drop(table);
        eprintln!("{name}");
        assert_eq!(s.mapping_at(s.arena()), alias, "{name}: handle kept");
        assert_eq!(s.guest_word(at) as u32, u32::from_le_bytes(*b"kept"));
        s.stopped(result, Error::Busy, &before);
    }
}

/// A lease that conflicts with the CPU epoch (here a read lease on a
/// read/write alias) keeps the coordinator from resuming guest execution
/// at all, so no guest call meets it; once it is gone, the same edit runs.
#[test]
fn another_owners_lease_keeps_the_guest_from_running_until_released() {
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        program(
            base + ARENA_OFFSET,
            data,
            |_| {},
            |arena, data, c| c.service(Service::MemoryProtect, &[arena, VM_PAGE, 1], data + RESULT),
        )
    });
    let (vm, _, alias) = prepare(&s, 1);
    let c = &s.coordinator;
    let quiet = c.quiesce(Duration::from_secs(5)).unwrap();
    let mut sealed = c.seal(quiet).map_err(|e| e.1).unwrap();
    let lease = c
        .refreeze(&mut sealed, |m| Ok(m.try_lease_read(alias)?))
        .unwrap();
    let (sealed, error) = c.resume(sealed).unwrap_err();
    assert_eq!(error, Error::Memory(nw_memory::Error::Busy));
    assert_eq!((s.word(RESULT), s.word(MARKER)), (0, 0), "no guest step");
    drop(lease);
    c.resume(sealed).map_err(|e| e.1).unwrap();
    assert_eq!(s.memory_session(vm), Ok(0));
    assert_eq!((s.word(RESULT), s.word(MARKER)), (0, MARK));
    assert_eq!(s.state().0[0].4, Protection::Read);
    s.done(None);
}

/// A lease that does not conflict with the CPU epoch does not stop the
/// guest: another owner read-leases a read-only alias, and the guest's
/// unmap of it meets the lease probe in `Vm::apply`. The session stops with
/// `Busy` before any step: the alias keeps its handle and nothing changes.
#[test]
fn a_guest_edit_of_a_read_leased_read_only_alias_stops_with_busy_unchanged() {
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        program(
            base + ARENA_OFFSET,
            data,
            |_| {},
            |arena, data, c| c.service(Service::MemoryUnmap, &[arena, VM_PAGE], data + RESULT),
        )
    });
    let mut vm = s.vm();
    assert_eq!(vm.allocate(0, DIRECT, VM_PAGE, VM_PAGE, 3), Ok(Ok(0)));
    let area = Area::new(VM_PAGE, Kind::Direct { phys: 0 }, PROT_CPU_READ, 3, false);
    let (at, change) = vm
        .plan_place(Some(s.arena()), area, VM_PAGE, false)
        .unwrap();
    s.owner_edit(|memory| vm.apply(memory, change)?.map_err(|_| Error::Host));
    let alias = s.mapping_at(at);
    let lease = s.owner_lease(alias, false);
    let before = s.state();
    let result = s.memory_session(vm);
    assert_eq!(s.mapping_at(at), alias, "handle kept");
    drop(lease);
    s.stopped(result, Error::Busy, &before);
}

/// A write lease does not stop the guest either when every alias of its
/// backing is no-access: the CPU epoch reserves nothing for such a backing.
/// The guest's map of the leased allocation meets the lease at its first
/// step and stops with `Busy`, nothing changed and no output written.
#[test]
fn a_guest_map_of_a_backing_write_leased_through_a_no_access_alias_stops_with_busy() {
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        program(
            base + ARENA_OFFSET,
            data,
            |_| {},
            |_, data, c| {
                c.service(
                    Service::DirectMap,
                    &[data + 8, VM_PAGE, 3, 0, 0, 0],
                    data + RESULT,
                )
            },
        )
    });
    let mut vm = s.vm();
    assert_eq!(vm.allocate(0, DIRECT, VM_PAGE, VM_PAGE, 3), Ok(Ok(0)));
    let direct = vm.allocations().next().unwrap().1.backing;
    s.owner_edit(|m| Ok(m.map(range(OUTSIDE, VM_PAGE), direct, 0, Protection::None)?));
    let lease = s.owner_lease(s.mapping_at(OUTSIDE), true);
    let before = s.state();
    let result = s.memory_session(vm);
    drop(lease);
    assert_eq!(
        s.entries_in(OUTSIDE, VM_PAGE),
        [(OUTSIDE, VM_PAGE, direct, 0, Protection::None)]
    );
    s.stopped(result, Error::Busy, &before);
}

/// A failure after earlier steps of an edit, reached by guest calls. The
/// guest maps a two-page flexible area, then maps a direct page over its
/// second page. Another owner maps the direct backing read-only outside the
/// arena and read-leases it, which the CPU epoch allows and the audit does
/// not see. `Vm::apply` unmaps the flexible area and maps its kept first
/// page, then meets the lease when it maps the direct page. It undoes the
/// kept piece and maps the whole area again at its backing, offset and
/// protection: the session stops with `Busy`, canonical memory stays open
/// and unchanged, the area's bytes are kept, no address is written and no
/// backing is leaked or made.
#[test]
fn a_busy_step_after_earlier_steps_restores_the_split_area() {
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        let flexible = base + ARENA_OFFSET + 0x10000;
        program(
            base + ARENA_OFFSET,
            data,
            |code| {
                code.store(data + 8, flexible);
                code.service(
                    Service::FlexibleMap,
                    &[data + 8, 2 * VM_PAGE, 3, FIXED],
                    data + 0x110,
                );
                code.store(flexible, 0x55);
                code.store(flexible + VM_PAGE, 0x66);
                code.store(data + 0x10, flexible + VM_PAGE);
            },
            |_, data, c| {
                c.service(
                    Service::DirectMap,
                    &[data + 0x10, VM_PAGE, 1, FIXED, 0, 0],
                    data + RESULT,
                )
            },
        )
    });
    let mut vm = s.vm();
    assert_eq!(vm.allocate(0, DIRECT, VM_PAGE, VM_PAGE, 3), Ok(Ok(0)));
    let direct = vm.allocations().next().unwrap().1.backing;
    s.owner_edit(|m| Ok(m.map(range(OUTSIDE, VM_PAGE), direct, 0, Protection::Read)?));
    let lease = s.owner_lease(s.mapping_at(OUTSIDE), false);
    let start = s.memory.allocated_bytes().unwrap();
    let result = s.memory_session(vm);
    drop(lease);
    let flexible = s.arena() + 0x10000;
    let entries = s.state().0;
    assert_eq!(entries.len(), 1);
    let (at, len, backing, offset, protection) = entries[0];
    assert_eq!(
        (at, len, offset, protection),
        (flexible, 2 * VM_PAGE, 0, Protection::ReadWrite)
    );
    assert_ne!(backing, direct);
    assert_eq!(
        (s.guest_word(flexible), s.guest_word(flexible + VM_PAGE)),
        (0x55, 0x66)
    );
    assert_eq!(s.word(0x110), 0);
    assert_eq!(
        s.entries_in(OUTSIDE, VM_PAGE),
        [(OUTSIDE, VM_PAGE, direct, 0, Protection::Read)]
    );
    // Only the flexible area's own backing was added.
    let after = (entries, start + 2 * VM_PAGE as usize);
    s.stopped(result, Error::Busy, &after);
}

/// Another owner freed the backing of a direct allocation the service still
/// records (stale ownership). Mapping that allocation would fail inside the
/// edit, after earlier steps, and a failed edit shuts canonical memory down.
/// So the audit refuses it before any step: an unfixed map, and a fixed map
/// over the second page of a two-page flexible area (which would first
/// unmap the area and map its kept first page), stop the session with every
/// area, handle and byte as it was.
#[test]
fn a_map_of_a_freed_backing_is_refused_before_any_step() {
    let cases: [(&str, Case); 2] = [
        ("unfixed", |_, data, c| {
            c.service(
                Service::DirectMap,
                &[data + 0x18, VM_PAGE, 3, 0, VM_PAGE, 0],
                data + RESULT,
            )
        }),
        ("fixed over part of a flexible area", |_, data, c| {
            c.service(
                Service::DirectMap,
                &[data + 0x10, VM_PAGE, 3, FIXED, VM_PAGE, 0],
                data + RESULT,
            )
        }),
    ];
    for (name, call) in cases {
        let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
            let flexible = base + ARENA_OFFSET + 0x10000;
            program(
                base + ARENA_OFFSET,
                data,
                |code| {
                    code.store(data + 8, flexible);
                    code.service(
                        Service::FlexibleMap,
                        &[data + 8, 2 * VM_PAGE, 3, FIXED],
                        data + 0x110,
                    );
                    code.store(flexible, 0x55);
                    code.store(flexible + VM_PAGE, 0x66);
                    code.store(data + 0x10, flexible + VM_PAGE);
                },
                call,
            )
        });
        let mut vm = s.vm();
        assert_eq!(vm.allocate(0, DIRECT, 2 * VM_PAGE, VM_PAGE, 3), Ok(Ok(0)));
        let freed = vm.allocations().next().unwrap().1.backing;
        s.memory.free(freed).unwrap();
        let start = s.memory.allocated_bytes().unwrap();
        let result = s.memory_session(vm);
        eprintln!("{name}");
        let flexible = s.arena() + 0x10000;
        let entries = s.state().0;
        assert_eq!(entries.len(), 1);
        let (at, len, backing, offset, protection) = entries[0];
        assert_eq!(
            (at, len, offset, protection),
            (flexible, 2 * VM_PAGE, 0, Protection::ReadWrite)
        );
        assert_ne!(backing, freed);
        assert_eq!(
            (s.guest_word(flexible), s.guest_word(flexible + VM_PAGE)),
            (0x55, 0x66)
        );
        assert_eq!(s.word(0x110), 0);
        assert_eq!(
            (s.word(0x10), s.word(0x18)),
            (flexible + VM_PAGE, 0),
            "no address written"
        );
        // Only the flexible area's own backing was added.
        let after = (entries, start + 2 * VM_PAGE as usize);
        s.stopped(result, Error::UnsupportedProfile, &after);
    }
}

/// Host capacity a change needs, checked before any step: the canonical
/// byte capacity when the flexible backing or the direct backing would be
/// created, the area cap, the frozen table cap (after the flexible backing
/// was made, which is freed), the flexible budget and the cap on held
/// flexible backings. Each stops the session with no change.
#[test]
fn capacity_refusals_stop_with_nothing_changed() {
    // Canonical byte capacity.
    let cases: [(&str, Case); 2] = [
        ("flexible backing", |arena, data, c| {
            c.store(data + 8, arena);
            c.service(
                Service::FlexibleMap,
                &[data + 8, VM_PAGE, 3, FIXED],
                data + RESULT,
            )
        }),
        ("direct backing", |_, data, c| {
            c.service(
                Service::DirectAllocateMain,
                &[VM_PAGE, 0, 3, data + 0x10],
                data + RESULT,
            )
        }),
    ];
    for (name, call) in cases {
        let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
            program(base + ARENA_OFFSET, data, |_| {}, call)
        });
        let (vm, _, _) = prepare(&s, 1);
        let free = (4 << 20) - s.memory.allocated_bytes().unwrap();
        let _filler = s.memory.allocate(free).unwrap();
        let before = s.state();
        eprintln!("{name}");
        s.stopped(
            s.memory_session(vm),
            Error::Memory(nw_memory::Error::Capacity),
            &before,
        );
        assert_eq!(s.word(0x10), 0, "{name}: no output");
    }

    // The area cap: the arena holds `MAX_AREAS` reservations already.
    let cases: [(&str, Case); 2] = [
        ("reservation", |_, data, c| {
            c.service(
                Service::VirtualReserve,
                &[data + 8, VM_PAGE, 0, 0],
                data + RESULT,
            )
        }),
        ("flexible map", |_, data, c| {
            c.service(
                Service::FlexibleMap,
                &[data + 8, VM_PAGE, 3, 0],
                data + RESULT,
            )
        }),
    ];
    for (name, call) in cases {
        let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
            program(base + ARENA_OFFSET, data, |_| {}, call)
        });
        let config = VmConfig {
            arena_len: 2 * MAX_AREAS as u64 * VM_PAGE,
            ..config(s.base)
        };
        let mut vm = Vm::new(s.memory.clone(), config).unwrap();
        let memory = s.memory.clone();
        for _ in 0..MAX_AREAS {
            let area = Area::new(VM_PAGE, Kind::Reserved, 0, 0, false);
            let (_, change) = vm.plan_place(None, area, VM_PAGE, false).unwrap();
            vm.apply(&memory, change).unwrap().unwrap();
        }
        let before = s.state();
        eprintln!("{name}");
        s.stopped(s.memory_session(vm), Error::Limit, &before);
    }

    // The frozen-table cap: other owners hold every other table slot.
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        program(
            base + ARENA_OFFSET,
            data,
            |_| {},
            |_, data, c| {
                c.service(
                    Service::FlexibleMap,
                    &[data + 8, VM_PAGE, 3, 0],
                    data + RESULT,
                )
            },
        )
    });
    let vm = s.vm();
    let filler = s.memory.allocate(VM_PAGE as usize).unwrap();
    let used = s
        .memory
        .snapshot_mappings(MAX_CPU_EPOCH_MAPPINGS)
        .unwrap()
        .entries()
        .len();
    s.owner_edit(|m| {
        for i in 0..(MAX_CPU_EPOCH_MAPPINGS - used) as u64 {
            m.map(
                range(OUTSIDE + i * VM_PAGE, VM_PAGE),
                filler,
                0,
                Protection::Read,
            )?;
        }
        Ok(())
    });
    let before = s.state();
    s.stopped(s.memory_session(vm), Error::Limit, &before);

    // The flexible budget, then the cap on held flexible backings: unmapped
    // pages free their backing only when none of it stays mapped.
    const BUDGET: u64 = 0x4_0000;
    assert_eq!(config(0).flexible_size, BUDGET);
    // Expected areas: start after the arena, length and backing offset.
    type Areas = &'static [(u64, u64, usize)];
    const P: u64 = VM_PAGE;
    let cases: [(&str, Error, u64, Areas, Prelude); 2] = [
        (
            "budget",
            Error::UnsupportedProfile,
            BUDGET,
            &[(0, BUDGET, 0)],
            |_, data, code| {
                code.service(
                    Service::FlexibleMap,
                    &[data + 8, BUDGET, 3, 0],
                    data + 0x110,
                );
            },
        ),
        (
            "held backings",
            Error::Limit,
            BUDGET + BUDGET - VM_PAGE,
            &[(14 * P, P, 14 * P as usize), (15 * P, P, 15 * P as usize)],
            |arena, data, code| {
                code.service(
                    Service::FlexibleMap,
                    &[data + 8, BUDGET, 3, 0],
                    data + 0x110,
                );
                code.service(
                    Service::MemoryUnmap,
                    &[arena, BUDGET - VM_PAGE],
                    data + 0x118,
                );
                code.service(
                    Service::FlexibleMap,
                    &[data + 0x10, BUDGET - VM_PAGE, 3, 0],
                    data + 0x120,
                );
                code.service(
                    Service::MemoryUnmap,
                    &[arena, BUDGET - 2 * VM_PAGE],
                    data + 0x128,
                );
            },
        ),
    ];
    for (name, error, held, areas, setup) in cases {
        let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
            program(
                base + ARENA_OFFSET,
                data,
                |code| setup(base + ARENA_OFFSET, data, code),
                |_, data, c| {
                    c.service(
                        Service::FlexibleMap,
                        &[data + 0x18, 2 * VM_PAGE, 3, 0],
                        data + RESULT,
                    )
                },
            )
        });
        let start = s.memory.allocated_bytes().unwrap();
        let result = s.memory_session(s.vm());
        eprintln!("{name}");
        for at in [0x110, 0x118, 0x120, 0x128] {
            assert_eq!(s.word(at), 0, "{name} {at:#x}");
        }
        assert_eq!(s.memory.allocated_bytes().unwrap(), start + held as usize);
        let after = s.state();
        let arena = s.arena();
        assert_eq!(
            after
                .0
                .iter()
                .map(|e| (e.0 - arena, e.1, e.3))
                .collect::<Vec<_>>(),
            areas,
            "{name}"
        );
        s.stopped(result, error, &after);
    }
}

/// Releasing an allocation that another owner still maps outside the arena
/// stops the session: the allocation, its backing and that mapping stay.
#[test]
fn release_of_a_backing_another_owner_maps_stops_and_keeps_it() {
    let s = Setup::new(false, 1, SERVICES.len(), &[], |base, data, _| {
        program(
            base + ARENA_OFFSET,
            data,
            |_| {},
            |_, data, c| c.service(Service::DirectRelease, &[0, VM_PAGE], data + RESULT),
        )
    });
    let mut vm = s.vm();
    assert_eq!(vm.allocate(0, DIRECT, VM_PAGE, VM_PAGE, 3), Ok(Ok(0)));
    let backing = vm.allocations().next().unwrap().1.backing;
    s.owner_edit(|m| Ok(m.map(range(OUTSIDE, VM_PAGE), backing, 0, Protection::ReadWrite)?));
    s.owner_edit(|m| Ok(m.write_exact(GuestVa(OUTSIDE), b"kept")?));
    let before = s.state();
    s.stopped(
        s.memory_session(vm),
        Error::Memory(nw_memory::Error::BackingInUse),
        &before,
    );
    assert_eq!(
        s.entries_in(OUTSIDE, VM_PAGE),
        [(OUTSIDE, VM_PAGE, backing, 0, Protection::ReadWrite)]
    );
    assert_eq!(s.guest_word(OUTSIDE) as u32, u32::from_le_bytes(*b"kept"));
}
