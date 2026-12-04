//! Save-data memory providers over the real model-port coordinator with real
//! participant threads (#135): Request -> dispatcher -> provider -> store ->
//! Reply. Keys and NIDs are synthetic; every store lives in a fresh
//! temporary profile directory.
use super::super::save_store::tests::Profile;
use super::super::save_store::{Load, PARAM_LEN, SaveStore};
use super::{
    MAX_ENTRIES, MAX_MEMORY, MAX_PREPARED, MAX_RANGES, MAX_TOTAL, OPTION_DOUBLE_BUFFER,
    OPTION_SET_PARAM, code,
};
use crate::Error;
use crate::coordinator::{
    AddressMode, Coordinator, ImportId, ModelPort, Participant, Reply, Request, Wakeup,
};
use crate::services::preflight::{Import, STT_FUNC, check};
use crate::services::waits::Limits;
use crate::services::{
    Dispatcher, ProviderKey, ReadLimits, ReadPath, Registry, Service, catalog::Catalog, manifest,
};
use nw_kernel::{GuestClock, Kernel};
use nw_loader::container::linkage::Outcome as Linkage;
use nw_loader::container::sparse::linked::services::Error as CatalogError;
use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DATA: u64 = 0x10000;
const DATA_LEN: u64 = 0x10000;
/// A setup, get or set record.
const REC: u64 = DATA;
/// The setup result.
const RESULT: u64 = DATA + 0x100;
/// Data range records, 64 bytes apart.
const RANGES: u64 = DATA + 0x200;
/// A parameter record the guest supplies.
const PARAM_IN: u64 = DATA + 0x400;
/// Where a parameter is copied out.
const PARAM_OUT: u64 = DATA + 0x1000;
/// Guest data buffers.
const BUF: u64 = DATA + 0x2000;
const STACK: u64 = DATA + 0xff00;
const ROM: u64 = 0x30000;
/// Never mapped.
const HOLE: u64 = 0x40000;
const LONG: Duration = Duration::from_secs(20);
const FILL: u8 = 0xa5;
const NOW: i64 = 1_765_000_000;
/// Byte offset of the mtime word in the parameter record.
const MTIME: usize = 1288;

fn clock() -> i64 {
    NOW
}
fn key(i: usize) -> ProviderKey<'static> {
    let nid: &'static [u8] = Box::leak(format!("savesvc{i:02}--").into_bytes().into_boxed_slice());
    ProviderKey {
        module: b"save-module",
        library: b"save-library",
        nid,
        module_version: 0x101,
        library_version: 1,
    }
}
fn catalog() -> Vec<(ProviderKey<'static>, Service)> {
    Service::SAVE_DATA
        .iter()
        .enumerate()
        .map(|(i, &s)| (key(i), s))
        .collect()
}
fn registry() -> Registry {
    let providers: Vec<_> = catalog().iter().map(|&(k, s)| s.provider(k)).collect();
    Registry::new(&providers).unwrap()
}
fn import_of(service: Service) -> ImportId {
    ImportId(
        Service::SAVE_DATA
            .iter()
            .position(|&s| s == service)
            .unwrap() as u32,
    )
}
/// A result code as the sign-extended 32-bit value a guest reads in RAX.
fn code(value: u32) -> i64 {
    i64::from(value as i32)
}
fn memory() -> Memory {
    let memory = Memory::with_backend(1 << 20, Backend::Model);
    for (start, len, protection) in [
        (DATA, DATA_LEN, Protection::ReadWrite),
        (ROM, 4096, Protection::Read),
    ] {
        let backing = memory.allocate(len as usize).unwrap();
        let range = ByteRange::new(GuestVa(start), len).unwrap();
        memory.map(range, backing, 0, protection).unwrap();
    }
    memory
}

/// A guest parameter record: every text byte `fill`, user parameter and
/// mtime words set.
fn param_record(fill: u8, user_param: u32, mtime: i64) -> Vec<u8> {
    let mut p = vec![fill; PARAM_LEN];
    p[1280..1284].copy_from_slice(&user_param.to_le_bytes());
    p[1284..1288].fill(0);
    p[MTIME..MTIME + 8].copy_from_slice(&mtime.to_le_bytes());
    p
}

struct Guest(Participant<ModelPort>);
impl Guest {
    fn call(&mut self, service: Service, args: &[u64]) -> Result<i64, Error> {
        let mut regs = [0; 6];
        regs[..args.len()].copy_from_slice(args);
        let request = Request {
            import: import_of(service),
            args: regs,
            rsp: GuestVa(STACK),
        };
        match self.0.call(request)? {
            Reply::Return { rax, .. } => Ok(rax as i64),
            Reply::Exit { .. } | Reply::Callback { .. } => Err(Error::Host),
        }
    }
    fn put(&mut self, at: u64, bytes: &[u8]) {
        self.0.write(GuestVa(at), bytes).unwrap();
    }
    fn bytes(&mut self, at: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        self.0.read(GuestVa(at), &mut out).unwrap();
        out
    }
    fn init(&mut self) -> Result<i64, Error> {
        self.call(Service::SaveDataInitialize, &[0])
    }
    /// Writes a setup record and calls setup with the result at RESULT.
    fn setup(
        &mut self,
        option: u32,
        user: i32,
        size: u64,
        init_param: u64,
        slot: u32,
    ) -> Result<i64, Error> {
        self.put(RESULT, &[FILL; 24]);
        self.setup_at(REC, RESULT, option, user, size, init_param, slot)
    }
    #[allow(clippy::too_many_arguments)]
    fn setup_at(
        &mut self,
        rec: u64,
        result: u64,
        option: u32,
        user: i32,
        size: u64,
        init_param: u64,
        slot: u32,
    ) -> Result<i64, Error> {
        let mut r = vec![0u8; 64];
        r[0..4].copy_from_slice(&option.to_le_bytes());
        r[4..8].copy_from_slice(&user.to_le_bytes());
        r[8..16].copy_from_slice(&size.to_le_bytes());
        r[16..24].copy_from_slice(&(64u64).to_le_bytes());
        r[24..32].copy_from_slice(&init_param.to_le_bytes());
        r[40..44].copy_from_slice(&slot.to_le_bytes());
        self.put(rec, &r);
        self.call(Service::SaveDataMemorySetup, &[rec, result])
    }
    fn existed(&mut self) -> u64 {
        u64::from_le_bytes(self.bytes(RESULT, 8).try_into().unwrap())
    }
    /// Writes range record `k` `{ buffer, size, offset }`.
    fn range(&mut self, k: u64, buffer: u64, size: u64, offset: i64) {
        let mut r = vec![0u8; 64];
        r[0..8].copy_from_slice(&buffer.to_le_bytes());
        r[8..16].copy_from_slice(&size.to_le_bytes());
        r[16..24].copy_from_slice(&offset.to_le_bytes());
        self.put(RANGES + 64 * k, &r);
    }
    fn get(
        &mut self,
        user: i32,
        slot: u32,
        data: u64,
        param: u64,
        icon: u64,
    ) -> Result<i64, Error> {
        let mut r = vec![0u8; 64];
        r[0..4].copy_from_slice(&user.to_le_bytes());
        r[8..16].copy_from_slice(&data.to_le_bytes());
        r[16..24].copy_from_slice(&param.to_le_bytes());
        r[24..32].copy_from_slice(&icon.to_le_bytes());
        r[32..36].copy_from_slice(&slot.to_le_bytes());
        self.put(REC, &r);
        self.call(Service::SaveDataMemoryGet, &[REC])
    }
    #[allow(clippy::too_many_arguments)]
    fn set(
        &mut self,
        user: i32,
        slot: u32,
        data: u64,
        count: u32,
        param: u64,
        icon: u64,
    ) -> Result<i64, Error> {
        let mut r = vec![0u8; 72];
        r[0..4].copy_from_slice(&user.to_le_bytes());
        r[8..16].copy_from_slice(&data.to_le_bytes());
        r[16..24].copy_from_slice(&param.to_le_bytes());
        r[24..32].copy_from_slice(&icon.to_le_bytes());
        r[32..36].copy_from_slice(&count.to_le_bytes());
        r[36..40].copy_from_slice(&slot.to_le_bytes());
        self.put(REC, &r);
        self.call(Service::SaveDataMemorySet, &[REC])
    }
    /// Copies `len` bytes of the slot at `offset` out into BUF.
    fn read_slot(&mut self, user: i32, slot: u32, offset: i64, len: usize) -> Vec<u8> {
        self.put(BUF, &vec![FILL; len]);
        self.range(0, BUF, len as u64, offset);
        assert_eq!(self.get(user, slot, RANGES, 0, 0), Ok(0));
        self.bytes(BUF, len)
    }
    /// Writes `bytes` into the slot at `offset` through one range from BUF.
    fn write_slot(
        &mut self,
        user: i32,
        slot: u32,
        offset: i64,
        bytes: &[u8],
    ) -> Result<i64, Error> {
        self.put(BUF, bytes);
        self.range(0, BUF, bytes.len() as u64, offset);
        self.set(user, slot, RANGES, 1, 0, 0)
    }
}

struct Driver {
    memory: Memory,
    coordinator: Arc<Coordinator<ModelPort>>,
    dispatcher: Dispatcher,
    finished: Arc<AtomicUsize>,
    _kernel: Kernel,
}
impl Driver {
    /// A dispatcher over `profile`, or without any store.
    fn new(profile: Option<&Path>) -> Self {
        let kernel = Kernel::new(true);
        let registry = registry();
        let imports = catalog().into_iter().map(|(k, _)| Import {
            defined: false,
            identity: Some((k, STT_FUNC)),
            outcome: Linkage::MissingProvider,
        });
        let bindings = check(&registry, imports.collect::<Vec<_>>().into_iter()).unwrap();
        let mem = memory();
        let coordinator = Arc::new(
            Coordinator::start(ModelPort::new(mem.clone()), AddressMode::CheckedTranslated)
                .unwrap(),
        );
        let mut dispatcher = Dispatcher::new(
            &registry,
            &bindings,
            &catalog(),
            kernel.services(),
            GuestClock::new(kernel.services(), NonZeroU64::MIN),
            Limits::DEFAULT,
            ReadPath {
                limits: ReadLimits::DEFAULT,
                notifier: coordinator.notifier(),
            },
        )
        .unwrap();
        if let Some(profile) = profile {
            dispatcher
                .install_save_store(SaveStore::with_clock(profile, clock).unwrap())
                .unwrap();
        }
        Self {
            memory: mem,
            coordinator,
            dispatcher,
            finished: Arc::new(AtomicUsize::new(0)),
            _kernel: kernel,
        }
    }
    fn spawn<T: Send + 'static>(
        &self,
        mut guest: Guest,
        body: impl FnOnce(&mut Guest) -> T + Send + 'static,
    ) -> JoinHandle<T> {
        let finished = self.finished.clone();
        thread::spawn(move || {
            let result = body(&mut guest);
            guest.0.exit();
            finished.fetch_add(1, Ordering::SeqCst);
            result
        })
    }
    fn epoch(&mut self) -> Result<(), Error> {
        let quiesced = self.coordinator.quiesce(LONG)?;
        let mut sealed = self.coordinator.seal(quiesced).map_err(|e| e.1)?;
        let calls: Vec<_> = sealed.calls().collect();
        let mut served = Ok(());
        for (id, call) in calls {
            served = served.and_then(|()| {
                self.dispatcher
                    .answer(&self.coordinator, &mut sealed, id, call)
            });
        }
        // A save-data call never blocks or leaves work behind.
        assert!(!self.dispatcher.has_ready());
        assert_eq!(self.dispatcher.waits().waiting(), 0);
        assert_eq!(self.dispatcher.reads_in_flight(), 0);
        match served {
            Ok(()) => self.coordinator.resume(sealed).map_err(|e| e.1),
            Err(error) => {
                self.coordinator.abort(sealed, error).map_err(|e| e.1)?;
                Err(error)
            }
        }
    }
    fn run(&mut self, count: usize) -> Result<(), Error> {
        let limit = Instant::now() + LONG;
        while self.finished.load(Ordering::SeqCst) < count {
            assert!(Instant::now() < limit, "driver timed out");
            match self
                .coordinator
                .wait_for_request(Duration::from_millis(2))?
            {
                Wakeup::Request => self.epoch()?,
                Wakeup::Notified | Wakeup::Timeout => {}
            }
        }
        Ok(())
    }
    fn solo<T: Send + 'static>(
        &mut self,
        body: impl FnOnce(&mut Guest) -> T + Send + 'static,
    ) -> T {
        let guest = Guest(self.coordinator.enter().unwrap());
        let done = self.finished.load(Ordering::SeqCst) + 1;
        let worker = self.spawn(guest, body);
        self.run(done).unwrap();
        worker.join().unwrap()
    }
    /// A guest body whose call ends the session with a host-side error.
    fn aborts<T: Send + 'static>(
        &mut self,
        body: impl FnOnce(&mut Guest) -> T + Send + 'static,
    ) -> (Error, T) {
        let guest = Guest(self.coordinator.enter().unwrap());
        let done = self.finished.load(Ordering::SeqCst) + 1;
        let worker = self.spawn(guest, body);
        let error = self.run(done).unwrap_err();
        (error, worker.join().unwrap())
    }
}

fn stored(profile: &Profile, user: u32, slot: u32) -> Load {
    SaveStore::open(profile.path())
        .unwrap()
        .load(user, slot)
        .unwrap()
}

#[test]
fn a_fresh_slot_reads_zeroes_then_keeps_every_committed_range() {
    let profile = Profile::new();
    let mut d = Driver::new(Some(profile.path()));
    let (setup, existed, zeroes, sets, after) = d.solo(|g| {
        assert_eq!(g.init(), Ok(0));
        let setup = g.setup(0, 1, 256, 0, 0);
        let existed = g.existed();
        // The result's reserved bytes are zeroed.
        assert_eq!(g.bytes(RESULT, 24), vec![0; 24]);
        let zeroes = g.read_slot(1, 0, 0, 256);
        // Two ranges in one call (the second overlaps the first), then a
        // data pointer with a zero count: one range.
        g.put(BUF, b"AAAAAAAA");
        g.put(BUF + 0x100, b"bbbb");
        g.range(0, BUF, 8, 16);
        g.range(1, BUF + 0x100, 4, 20);
        let mut sets = vec![g.set(1, 0, RANGES, 2, 0, 0)];
        g.put(BUF + 0x200, b"Z");
        g.range(0, BUF + 0x200, 1, 255);
        sets.push(g.set(1, 0, RANGES, 0, 0, 0));
        // A zero-length range at the end is in bounds.
        g.range(0, BUF, 0, 256);
        sets.push(g.set(1, 0, RANGES, 1, 0, 0));
        // No data and no parameter: nothing to commit.
        sets.push(g.set(1, 0, 0, 0, 0, 0));
        (setup, existed, zeroes, sets, g.read_slot(1, 0, 0, 256))
    });
    assert_eq!(setup, Ok(0));
    assert_eq!(existed, 0);
    assert_eq!(zeroes, vec![0; 256]);
    assert_eq!(sets, [Ok(0), Ok(0), Ok(0), Ok(0)]);
    let mut expect = vec![0u8; 256];
    expect[16..24].copy_from_slice(b"AAAAbbbb");
    expect[255] = b'Z';
    assert_eq!(after, expect);
    // The store holds exactly the slot image; no parameter was kept.
    assert_eq!(
        stored(&profile, 1, 0),
        Load::Present {
            data: expect,
            param: None
        }
    );
    assert_eq!(d.dispatcher.save_data_live(), (true, 1));
}

#[test]
fn parameters_round_trip_with_their_commit_time() {
    let profile = Profile::new();
    let mut d = Driver::new(Some(profile.path()));
    let (results, initial, updated) = d.solo(|g| {
        g.init().unwrap();
        g.put(PARAM_IN, &param_record(b'i', 7, 12345));
        let mut r = vec![g.setup(OPTION_SET_PARAM | OPTION_DOUBLE_BUFFER, 0, 64, PARAM_IN, 2)];
        r.push(g.get(0, 2, 0, PARAM_OUT, 0));
        let initial = g.bytes(PARAM_OUT, PARAM_LEN);
        // A parameter-only set commits it with the commit time.
        g.put(PARAM_IN, &param_record(b'u', 9, 1));
        r.push(g.set(0, 2, 0, 0, PARAM_IN, 0));
        r.push(g.get(0, 2, 0, PARAM_OUT, 0));
        (r, initial, g.bytes(PARAM_OUT, PARAM_LEN))
    });
    assert_eq!(ok(results), [0, 0, 0, 0]);
    // The setup parameter's mtime is cleared until a commit stamps it.
    assert_eq!(initial, param_record(b'i', 7, 0));
    assert_eq!(updated, param_record(b'u', 9, NOW));
    match stored(&profile, 0, 2) {
        Load::Present { data, param } => {
            assert_eq!(data, vec![0; 64]);
            assert_eq!(param.unwrap()[..], param_record(b'u', 9, NOW)[..]);
        }
        other => panic!("{other:?}"),
    }
}

fn ok(results: Vec<Result<i64, Error>>) -> Vec<i64> {
    results.into_iter().map(Result::unwrap).collect()
}

#[test]
fn null_records_are_parameter_errors_and_unprepared_slots_are_not_ready() {
    let profile = Profile::new();
    let mut d = Driver::new(Some(profile.path()));
    let results = d.solo(|g| {
        g.init().unwrap();
        vec![
            g.call(Service::SaveDataMemorySetup, &[0, RESULT]),
            g.call(Service::SaveDataMemoryGet, &[0]),
            g.call(Service::SaveDataMemorySet, &[0]),
            g.get(0, 0, 0, 0, 0),
            g.set(0, 0, 0, 0, 0, 0),
            // Another slot or user than the prepared one is not ready.
            g.setup(0, 0, 16, 0, 0),
            g.get(0, 1, 0, 0, 0),
            g.get(1, 0, 0, 0, 0),
            g.set(0, 3, 0, 0, 0, 0),
            // A repeated initialization is not an error.
            g.init(),
            // The result pointer is optional.
            g.setup_at(REC, 0, 0, 0, 16, 0, 1),
        ]
    });
    let (p, nr) = (code(code::PARAMETER), code(code::MEMORY_NOT_READY));
    assert_eq!(ok(results), [p, p, p, nr, nr, 0, nr, nr, nr, 0, 0]);
    assert_eq!(d.dispatcher.save_data_live(), (true, 2));
    // Nothing was committed by setup or a not-ready set.
    assert_eq!(stored(&profile, 0, 0), Load::Absent);
}

/// Each case runs after `prefix` on a fresh dispatcher over a fresh profile
/// and must end the session with `UnsupportedProfile` without committing.
fn refused(name: &str, prefix: fn(&mut Guest), case: fn(&mut Guest) -> Result<i64, Error>) {
    let profile = Profile::new();
    let mut d = Driver::new(Some(profile.path()));
    let (error, result) = d.aborts(move |g| {
        prefix(g);
        case(g)
    });
    assert_eq!(error, Error::UnsupportedProfile, "{name}");
    assert_eq!(result, Err(Error::Closed), "{name}");
    assert_eq!(
        d.coordinator.failure(),
        Some(Error::UnsupportedProfile),
        "{name}"
    );
    assert_eq!(stored(&profile, 0, 0), Load::Absent, "{name}");
}

#[test]
fn sub_paths_the_sources_answer_differently_end_the_session() {
    fn none(_: &mut Guest) {}
    fn init(g: &mut Guest) {
        g.init().unwrap();
    }
    fn prepared(g: &mut Guest) {
        g.init().unwrap();
        assert_eq!(g.setup(0, 0, 64, 0, 0), Ok(0));
    }
    fn with_param(g: &mut Guest) {
        g.init().unwrap();
        assert_eq!(g.setup(OPTION_SET_PARAM, 0, 64, 0, 0), Ok(0));
    }
    type Prefix = fn(&mut Guest);
    type Case = fn(&mut Guest) -> Result<i64, Error>;
    let cases: [(&str, Prefix, Case); 27] = [
        ("terminate before init", none, |g| {
            g.call(Service::SaveDataTerminate, &[])
        }),
        ("setup before init", none, |g| g.setup(0, 0, 64, 0, 0)),
        ("get before init", none, |g| g.get(0, 0, 0, 0, 0)),
        ("set before init", none, |g| g.set(0, 0, 0, 0, 0, 0)),
        ("unknown option bit", init, |g| g.setup(4, 0, 64, 0, 0)),
        ("high option bit", init, |g| g.setup(1 << 31, 0, 64, 0, 0)),
        ("slot 4", init, |g| g.setup(0, 0, 64, 0, 4)),
        ("zero size", init, |g| g.setup(0, 0, 0, 0, 0)),
        ("oversized", init, |g| g.setup(0, 0, MAX_MEMORY + 1, 0, 0)),
        ("negative user", init, |g| g.setup(0, -1, 64, 0, 0)),
        ("parameter without option", init, |g| {
            g.setup(0, 0, 64, PARAM_IN, 0)
        }),
        ("second setup", prepared, |g| g.setup(0, 0, 64, 0, 0)),
        ("get icon", prepared, |g| g.get(0, 0, 0, 0, BUF)),
        ("set icon", prepared, |g| g.set(0, 0, 0, 0, 0, BUF)),
        ("get parameter without option", prepared, |g| {
            g.get(0, 0, 0, PARAM_OUT, 0)
        }),
        ("set parameter without option", prepared, |g| {
            g.set(0, 0, 0, 0, PARAM_IN, 0)
        }),
        ("unknown parameter", with_param, |g| {
            g.get(0, 0, 0, PARAM_OUT, 0)
        }),
        ("get past the end", prepared, |g| {
            g.range(0, BUF, 2, 63);
            g.get(0, 0, RANGES, 0, 0)
        }),
        ("set offset past the end", prepared, |g| {
            g.range(0, BUF, 0, 65);
            g.set(0, 0, RANGES, 1, 0, 0)
        }),
        ("negative offset", prepared, |g| {
            g.range(0, BUF, 1, -1);
            g.set(0, 0, RANGES, 1, 0, 0)
        }),
        ("null buffer", prepared, |g| {
            g.range(0, 0, 1, 0);
            g.get(0, 0, RANGES, 0, 0)
        }),
        ("six ranges", prepared, |g| g.set(0, 0, RANGES, 6, 0, 0)),
        ("six ranges unprepared", init, |g| {
            g.set(0, 1, RANGES, 6, 0, 0)
        }),
        ("null ranges unprepared", init, |g| g.set(0, 1, 0, 2, 0, 0)),
        ("setup after terminate", prepared, |g| {
            assert_eq!(g.call(Service::SaveDataTerminate, &[]), Ok(0));
            g.setup(0, 0, 64, 0, 1)
        }),
        ("null ranges with a count", prepared, |g| {
            g.set(0, 0, 0, 2, 0, 0)
        }),
        ("stale after terminate", prepared, |g| {
            assert_eq!(g.call(Service::SaveDataTerminate, &[]), Ok(0));
            assert_eq!(g.init(), Ok(0));
            g.get(0, 0, 0, 0, 0)
        }),
    ];
    for (name, prefix, case) in cases {
        refused(name, prefix, case);
    }
}

#[test]
fn a_later_invalid_range_commits_nothing() {
    let profile = Profile::new();
    let mut d = Driver::new(Some(profile.path()));
    let (error, result) = d.aborts(|g| {
        g.init().unwrap();
        g.setup(0, 0, 64, 0, 0).unwrap();
        assert_eq!(g.write_slot(0, 0, 0, b"kept"), Ok(0));
        g.put(BUF, b"lost");
        g.range(0, BUF, 4, 0);
        g.range(1, BUF, 4, 61);
        g.set(0, 0, RANGES, 2, 0, 0)
    });
    assert_eq!(
        (error, result),
        (Error::UnsupportedProfile, Err(Error::Closed))
    );
    match stored(&profile, 0, 0) {
        Load::Present { data, .. } => assert_eq!(&data[..4], b"kept"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn without_a_store_no_setup_succeeds() {
    let mut d = Driver::new(None);
    let (error, results) = d.aborts(|g| {
        let init = g.init();
        (init, g.setup(0, 0, 64, 0, 0))
    });
    assert_eq!(error, Error::UnsupportedProfile);
    assert_eq!(results, (Ok(0), Err(Error::Closed)));
    assert_eq!(d.dispatcher.save_data_live(), (true, 0));
    // A second store install is refused.
    let profile = Profile::new();
    let mut d = Driver::new(Some(profile.path()));
    assert!(
        d.dispatcher
            .install_save_store(SaveStore::open(profile.path()).unwrap())
            .is_err()
    );
}

#[test]
fn faulting_records_and_buffers_end_the_session_without_state() {
    type Case = fn(&mut Guest) -> Result<i64, Error>;
    let cases: [(&str, Case, (bool, usize)); 10] = [
        (
            "setup record",
            |g| g.call(Service::SaveDataMemorySetup, &[HOLE, RESULT]),
            (true, 0),
        ),
        // The result is written last: a faulting one prepares no slot.
        (
            "setup result",
            |g| g.setup_at(REC, ROM, 0, 0, 64, 0, 0),
            (true, 0),
        ),
        (
            "initial parameter",
            |g| g.setup(OPTION_SET_PARAM, 0, 64, HOLE, 0),
            (true, 0),
        ),
        (
            "get record",
            |g| {
                g.setup(0, 0, 64, 0, 0).unwrap();
                g.call(Service::SaveDataMemoryGet, &[HOLE])
            },
            (true, 1),
        ),
        (
            "get destination",
            |g| {
                g.setup(0, 0, 64, 0, 0).unwrap();
                g.range(0, ROM, 8, 0);
                g.get(0, 0, RANGES, 0, 0)
            },
            (true, 1),
        ),
        (
            "second range record",
            |g| {
                g.setup(0, 0, 64, 0, 0).unwrap();
                let last = DATA + DATA_LEN - 64;
                let mut r = vec![0u8; 64];
                r[0..8].copy_from_slice(&BUF.to_le_bytes());
                r[8..16].copy_from_slice(&4u64.to_le_bytes());
                g.put(last, &r);
                g.set(0, 0, last, 2, 0, 0)
            },
            (true, 1),
        ),
        (
            "second range source",
            |g| {
                g.setup(0, 0, 64, 0, 0).unwrap();
                g.range(0, BUF, 4, 0);
                g.range(1, HOLE, 4, 8);
                g.set(0, 0, RANGES, 2, 0, 0)
            },
            (true, 1),
        ),
        (
            "set source",
            |g| {
                g.setup(0, 0, 64, 0, 0).unwrap();
                g.range(0, HOLE, 8, 0);
                g.set(0, 0, RANGES, 1, 0, 0)
            },
            (true, 1),
        ),
        // Valid data buffer + faulting param destination checks param before
        // writing data, so Error::Memory is reported cleanly.
        (
            "get param destination",
            |g| {
                g.put(PARAM_IN, &param_record(b'a', 1, 0));
                g.setup(OPTION_SET_PARAM, 0, 64, PARAM_IN, 0).unwrap();
                g.put(BUF, &[0x5a; 8]);
                g.range(0, BUF, 8, 0);
                g.get(0, 0, RANGES, ROM, 0)
            },
            (true, 1),
        ),
        (
            "set param source",
            |g| {
                g.setup(OPTION_SET_PARAM, 0, 64, 0, 0).unwrap();
                g.set(0, 0, 0, 0, HOLE, 0)
            },
            (true, 1),
        ),
    ];
    for (name, case, live) in cases {
        let profile = Profile::new();
        let mut d = Driver::new(Some(profile.path()));
        let (error, result) = d.aborts(move |g| {
            g.init().unwrap();
            case(g)
        });
        assert!(matches!(error, Error::Memory(_)), "{name}: {error:?}");
        assert_eq!(result, Err(Error::Closed), "{name}");
        assert_eq!(d.dispatcher.save_data_live(), live, "{name}");
        assert_eq!(stored(&profile, 0, 0), Load::Absent, "{name}");
        if name == "get param destination" {
            let mut buf = [0u8; 8];
            d.memory.read_exact(GuestVa(BUF), &mut buf).unwrap();
            assert_eq!(buf, [0x5a; 8]);
        }
    }
}

#[test]
fn empty_range_get_and_set_touch_no_guest_page() {
    let profile = Profile::new();
    let mut d = Driver::new(Some(profile.path()));
    let (get_r, set_r) = d.solo(|g| {
        g.init().unwrap();
        g.setup(0, 0, 64, 0, 0).unwrap();
        g.range(0, HOLE, 0, 0);
        let gr = g.get(0, 0, RANGES, 0, 0);
        let sr = g.set(0, 0, RANGES, 1, 0, 0);
        (gr, sr)
    });
    assert_eq!((get_r, set_r), (Ok(0), Ok(0)));
}

#[test]
fn a_broken_save_is_reported_and_never_overwritten() {
    let profile = Profile::new();
    let store = SaveStore::open(profile.path()).unwrap();
    store.commit(0, 0, b"progress", None).unwrap();
    let path = store.path(0, 0);
    let mut damaged = std::fs::read(&path).unwrap();
    let last = damaged.len() - 1;
    damaged[last] ^= 1;
    std::fs::write(&path, &damaged).unwrap();
    let mut d = Driver::new(Some(profile.path()));
    let results = d.solo(|g| {
        g.init().unwrap();
        vec![
            g.setup(0, 0, 64, 0, 0),
            g.get(0, 0, 0, 0, 0),
            g.set(0, 0, 0, 0, 0, 0),
        ]
    });
    assert_eq!(
        ok(results),
        [
            code(code::BROKEN),
            code(code::MEMORY_NOT_READY),
            code(code::MEMORY_NOT_READY)
        ]
    );
    assert_eq!(std::fs::read(&path).unwrap(), damaged);
    assert_eq!(d.dispatcher.save_data_live(), (true, 0));
}

#[test]
fn stored_data_larger_than_the_slot_is_never_truncated() {
    let profile = Profile::new();
    SaveStore::open(profile.path())
        .unwrap()
        .commit(0, 0, &[7; 128], None)
        .unwrap();
    let mut d = Driver::new(Some(profile.path()));
    let (error, _) = d.aborts(|g| {
        g.init().unwrap();
        g.setup(0, 0, 64, 0, 0)
    });
    assert_eq!(error, Error::UnsupportedProfile);
    assert_eq!(
        stored(&profile, 0, 0),
        Load::Present {
            data: vec![7; 128],
            param: None
        }
    );
}

#[test]
fn a_host_write_failure_ends_the_session_and_keeps_the_last_save() {
    let profile = Profile::new();
    let mut d = Driver::new(Some(profile.path()));
    let path = SaveStore::open(profile.path()).unwrap().path(0, 0);
    let p = path.clone();
    let (error, result) = d.aborts(move |g| {
        g.init().unwrap();
        g.setup(0, 0, 64, 0, 0).unwrap();
        assert_eq!(g.write_slot(0, 0, 0, b"saved"), Ok(0));
        // The temporary file cannot be created: its name is a directory.
        std::fs::create_dir(p.with_extension("nwsm.tmp")).unwrap();
        g.write_slot(0, 0, 0, b"later")
    });
    assert_eq!((error, result), (Error::Host, Err(Error::Closed)));
    match stored(&profile, 0, 0) {
        Load::Present { data, .. } => assert_eq!(&data[..5], b"saved"),
        other => panic!("{other:?}"),
    }
}

/// #16 needs saves that survive exit and relaunch. Three cycles, each on a
/// fresh dispatcher and session over the same profile: load the previous
/// progress, check it, save new progress, exit.
#[test]
fn three_save_exit_relaunch_load_cycles_keep_every_save() {
    let profile = Profile::new();
    let size = 4096usize;
    let progress = |cycle: u8| -> Vec<u8> { (0..size).map(|i| (i as u8) ^ cycle).collect() };
    let mut previous: Option<Vec<u8>> = None;
    for cycle in 1..=3u8 {
        let mut d = Driver::new(Some(profile.path()));
        let expected = previous.clone();
        let next = progress(cycle);
        let to_save = next.clone();
        let (existed, loaded, saved, terminated) = d.solo(move |g| {
            g.init().unwrap();
            g.put(PARAM_IN, &param_record(cycle, u32::from(cycle), 0));
            assert_eq!(
                g.setup(OPTION_SET_PARAM, 3, size as u64, PARAM_IN, 1),
                Ok(0)
            );
            let existed = g.existed();
            let loaded = g.read_slot(3, 1, 0, size);
            let saved = g.write_slot(3, 1, 0, &to_save);
            (
                existed,
                loaded,
                saved,
                g.call(Service::SaveDataTerminate, &[]),
            )
        });
        assert_eq!((saved, terminated), (Ok(0), Ok(0)));
        match &expected {
            None => {
                assert_eq!(existed, 0);
                assert_eq!(loaded, vec![0; size]);
            }
            Some(before) => {
                assert_eq!(existed, size as u64, "cycle {cycle}");
                assert_eq!(&loaded, before, "cycle {cycle}");
            }
        }
        drop(d);
        previous = Some(next);
    }
    match stored(&profile, 3, 1) {
        Load::Present { data, param } => {
            assert_eq!(data, progress(3));
            // The first cycle's setup parameter was committed with the
            // first save and loaded by every later cycle.
            assert_eq!(param.unwrap()[..], param_record(1, 1, NOW)[..]);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn prepared_count_and_total_size_are_bounded() {
    fn init(g: &mut Guest) {
        g.init().unwrap();
    }
    fn four(g: &mut Guest) {
        g.init().unwrap();
        for slot in 0..MAX_PREPARED as u32 {
            assert_eq!(g.setup(0, 0, 16, 0, slot), Ok(0));
        }
    }
    fn full(g: &mut Guest) {
        g.init().unwrap();
        let half = MAX_TOTAL / 2;
        assert_eq!(g.setup(0, 0, half, 0, 0), Ok(0));
        assert_eq!(g.setup(0, 0, half, 0, 1), Ok(0));
    }
    refused("fifth prepared slot", four, |g| g.setup(0, 1, 16, 0, 0));
    refused("total plus one", full, |g| g.setup(0, 1, 1, 0, 0));
    refused(
        "double-buffered slot counts twice",
        |g| {
            g.init().unwrap();
            assert_eq!(g.setup(OPTION_DOUBLE_BUFFER, 0, MAX_TOTAL / 2, 0, 0), Ok(0));
        },
        |g| g.setup(0, 1, 1, 0, 0),
    );
    refused("double-buffered over half", init, |g| {
        g.setup(OPTION_DOUBLE_BUFFER, 0, MAX_TOTAL / 2 + 1, 0, 0)
    });
    // The largest single slot and an exactly-half double-buffered slot fit.
    for (option, size) in [(0, MAX_MEMORY), (OPTION_DOUBLE_BUFFER, MAX_TOTAL / 2)] {
        let profile = Profile::new();
        let mut d = Driver::new(Some(profile.path()));
        let result = d.solo(move |g| {
            g.init().unwrap();
            g.setup(option, 0, size, 0, 0)
        });
        assert_eq!(result, Ok(0), "{option} {size}");
        assert_eq!(d.dispatcher.save_data_live(), (true, 1));
    }
}

#[test]
fn terminate_releases_slots_and_a_later_setup_reloads_them() {
    let profile = Profile::new();
    let mut d = Driver::new(Some(profile.path()));
    let (results, existed, loaded) = d.solo(|g| {
        g.init().unwrap();
        for slot in 0..MAX_PREPARED as u32 {
            assert_eq!(g.setup(0, 0, 64, 0, slot), Ok(0));
        }
        assert_eq!(g.write_slot(0, 0, 0, b"abc"), Ok(0));
        let mut r = vec![g.call(Service::SaveDataTerminate, &[]), g.init()];
        // The four stale slots no longer count: the same key is prepared
        // again and reloads its committed data.
        r.push(g.setup(0, 0, 64, 0, 0));
        let existed = g.existed();
        let loaded = g.read_slot(0, 0, 0, 3);
        r.push(g.setup(0, 0, 64, 0, 2));
        (r, existed, loaded)
    });
    assert_eq!(ok(results), [0, 0, 0, 0]);
    assert_eq!((existed, loaded), (64, b"abc".to_vec()));
    assert_eq!(d.dispatcher.save_data_live(), (true, 2));
}

#[test]
fn terminate_releases_the_slot_memory() {
    let profile = Profile::new();
    let mut d = Driver::new(Some(profile.path()));
    let results = d.solo(|g| {
        g.init().unwrap();
        let mut r = vec![g.setup(OPTION_SET_PARAM, 0, 64, 0, 0)];
        r.push(g.setup(OPTION_DOUBLE_BUFFER, 0, 128, 0, 1));
        r
    });
    assert_eq!(ok(results), [0, 0]);
    assert_eq!(d.dispatcher.save_data_held(), 64 + 128);
    let result = d.solo(|g| g.call(Service::SaveDataTerminate, &[]));
    assert_eq!(result, Ok(0));
    assert_eq!(d.dispatcher.save_data_live(), (false, 0));
    assert_eq!(d.dispatcher.save_data_held(), 0);
}

#[test]
fn the_slot_table_holds_at_most_its_entry_cap() {
    // Stale markers of distinct keys fill the table; a new key past the cap
    // is refused, while a stale key is still replaced in place.
    fn fill(g: &mut Guest) {
        for cycle in 0..(MAX_ENTRIES / MAX_PREPARED) as i32 {
            g.init().unwrap();
            for slot in 0..MAX_PREPARED as u32 {
                assert_eq!(g.setup(0, 1 + cycle, 16, 0, slot), Ok(0));
            }
            assert_eq!(g.call(Service::SaveDataTerminate, &[]), Ok(0));
        }
        g.init().unwrap();
    }
    refused("entry past the cap", fill, |g| g.setup(0, 0, 16, 0, 0));
    let profile = Profile::new();
    let mut d = Driver::new(Some(profile.path()));
    let result = d.solo(|g| {
        fill(g);
        g.setup(0, 1, 16, 0, 0)
    });
    assert_eq!(result, Ok(0));
    assert_eq!(d.dispatcher.save_data_live(), (true, 1));
}

#[test]
fn a_set_with_nothing_to_write_commits_nothing() {
    let profile = Profile::new();
    let mut d = Driver::new(Some(profile.path()));
    let result = d.solo(|g| {
        g.init().unwrap();
        g.setup(0, 0, 64, 0, 0).unwrap();
        g.set(0, 0, 0, 0, 0, 0)
    });
    assert_eq!(result, Ok(0));
    assert_eq!(stored(&profile, 0, 0), Load::Absent);
}

#[test]
fn the_most_ranges_one_set_accepts_are_all_applied() {
    let profile = Profile::new();
    let mut d = Driver::new(Some(profile.path()));
    let (result, after) = d.solo(|g| {
        g.init().unwrap();
        g.setup(0, 0, 8, 0, 0).unwrap();
        for k in 0..u64::from(MAX_RANGES) {
            g.put(BUF + k, &[b'a' + k as u8]);
            g.range(k, BUF + k, 1, k as i64);
        }
        let result = g.set(0, 0, RANGES, MAX_RANGES, 0, 0);
        (result, g.read_slot(0, 0, 0, 8))
    });
    assert_eq!(result, Ok(0));
    assert_eq!(after, b"abcde\0\0\0".to_vec());
}

#[test]
fn the_save_data_family_is_bound_whole_and_selected_by_name() {
    let build = |pairs: &[(ProviderKey<'static>, Service)]| {
        let providers: Vec<_> = pairs.iter().map(|&(k, s)| s.provider(k)).collect();
        Catalog::new(
            Registry::new(&providers).unwrap(),
            pairs,
            &[],
            &[],
            &[],
            1 << 20,
        )
        .map(drop)
    };
    let all = catalog();
    assert_eq!(build(&all), Ok(()));
    for missing in 0..all.len() {
        let mut partial = all.clone();
        partial.remove(missing);
        assert_eq!(build(&partial), Err(CatalogError::Ownership), "{missing}");
    }
    let mut split = all.clone();
    split[4].0.library = b"other-library";
    assert_eq!(build(&split), Err(CatalogError::Ownership));
    for service in Service::SAVE_DATA {
        assert_eq!(Service::from_name(service.name().as_bytes()), Some(service));
    }
    let text = b"service SaveDataInitialize s 0x101 s 0x1 ABCDEFGHIJK\n\
service SaveDataTerminate s 0x101 s 0x1 BBCDEFGHIJK\n\
service SaveDataMemorySetup s 0x101 s 0x1 CBCDEFGHIJK\n\
service SaveDataMemoryGet s 0x101 s 0x1 DBCDEFGHIJK\n\
service SaveDataMemorySet s 0x101 s 0x1 EBCDEFGHIJK\nmodule s 0x101\n";
    assert!(manifest::parse(text, 1 << 20).is_ok());
    let partial = b"service SaveDataMemoryGet s 0x101 s 0x1 ABCDEFGHIJK\nmodule s 0x101\n";
    assert!(matches!(
        manifest::parse(partial, 1 << 20),
        Err(manifest::ManifestError::Catalog(CatalogError::Ownership))
    ));
}
