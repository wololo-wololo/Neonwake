//! Offline network providers over the real model-port coordinator with real
//! participant threads (#138): Request -> dispatcher -> provider -> Reply.
//! Keys and NIDs are synthetic; result codes are the documented console
//! values in `network.rs`.
use super::{AUTH_REQUESTS, NET_CALLBACKS, NP_REQUESTS, auth, net, np};
use crate::Error;
use crate::coordinator::{
    AddressMode, Coordinator, ImportId, ModelPort, Participant, Reply, Request, Wakeup,
};
use crate::services::preflight::{Import, STT_FUNC, check};
use crate::services::waits::Limits;
use crate::services::{
    Dispatcher, ProviderKey, ReadLimits, ReadPath, Registry, Service, Status, catalog::Catalog,
    manifest,
};
use nw_kernel::{GuestClock, Kernel};
use nw_loader::container::linkage::Outcome as Linkage;
use nw_loader::container::sparse::linked::services::Error as CatalogError;
use nw_memory::{Backend, ByteRange, GuestVa, Memory, Protection};
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DATA: u64 = 0x10000;
const STACK: u64 = DATA + 0xf00;
/// Scratch words the tests point outputs at.
const OUT: u64 = DATA + 0x100;
/// A parameter record.
const PARAM: u64 = DATA + 0x200;
const ROM: u64 = 0x20000;
/// Never mapped.
const HOLE: u64 = 0x30000;
const LONG: Duration = Duration::from_secs(20);
const MODULE: &[u8] = b"net-module";
const LIBRARY: &[u8] = b"net-library";
/// An untouched output's fill byte.
const FILL: u8 = 0xa5;

fn nid(i: usize) -> &'static [u8] {
    Box::leak(format!("netsvc{i:02}---").into_bytes().into_boxed_slice())
}
fn key(i: usize) -> ProviderKey<'static> {
    ProviderKey {
        module: MODULE,
        library: LIBRARY,
        nid: nid(i),
        module_version: 0x101,
        library_version: 1,
    }
}
fn catalog() -> Vec<(ProviderKey<'static>, Service)> {
    Service::NETWORK
        .iter()
        .enumerate()
        .map(|(i, &s)| (key(i), s))
        .collect()
}
/// Whole thread and process-exit families, bound after the network ones by
/// [`Driver::with_exit_services`]; their imports follow the network imports.
const EXIT_SERVICES: [Service; 12] = [
    Service::ThreadCreate,
    Service::ThreadExit,
    Service::ThreadJoin,
    Service::ThreadDetach,
    Service::ThreadSelf,
    Service::KeyCreate,
    Service::KeyDelete,
    Service::KeySetValue,
    Service::KeyGetValue,
    Service::ErrnoLocation,
    Service::CxaExitRegister,
    Service::CxaExitFinalize,
];
fn import_of(service: Service) -> ImportId {
    let all = Service::NETWORK.iter().chain(&EXIT_SERVICES);
    ImportId(all.into_iter().position(|&s| s == service).unwrap() as u32)
}
/// A result code as the sign-extended 32-bit value a guest reads in RAX.
fn code(value: u32) -> i64 {
    i64::from(value as i32)
}
fn memory() -> Memory {
    let memory = Memory::with_backend(1 << 20, Backend::Model);
    for (start, protection) in [(DATA, Protection::ReadWrite), (ROM, Protection::Read)] {
        let backing = memory.allocate(4096).unwrap();
        let range = ByteRange::new(GuestVa(start), 4096).unwrap();
        memory.map(range, backing, 0, protection).unwrap();
    }
    memory
}

/// A guest function a test places at a callback entry.
type Handler = fn(&mut Guest, [u64; 6]) -> Result<u64, Error>;

/// A scripted guest thread: its participant, every callback the services
/// asked it to run (entry, arguments) in order, and the functions at some
/// entries. An entry without one returns 0 at once.
struct Guest(
    Participant<ModelPort>,
    Vec<(u64, [u64; 6])>,
    BTreeMap<u64, Handler>,
);
impl Guest {
    fn call(&mut self, service: Service, args: &[u64]) -> Result<i64, Error> {
        let mut regs = [0; 6];
        regs[..args.len()].copy_from_slice(args);
        let request = Request {
            import: import_of(service),
            args: regs,
            rsp: GuestVa(STACK),
        };
        let mut reply = self.0.call(request)?;
        // Runs callbacks on this thread until the import's answer, as the
        // native runtime does (`runtime::follow`).
        loop {
            match reply {
                Reply::Return { rax, .. } => return Ok(rax as i64),
                Reply::Exit { .. } => return Err(Error::Host),
                Reply::Callback { entry, args } => {
                    self.1.push((entry.0, args));
                    let rax = match self.2.get(&entry.0).copied() {
                        Some(handler) => handler(self, args)?,
                        None => 0,
                    };
                    reply = self.0.returned(rax)?;
                }
            }
        }
    }
    fn fill(&mut self, at: u64, len: usize) {
        self.0.write(GuestVa(at), &vec![FILL; len]).unwrap();
    }
    fn bytes(&mut self, at: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        self.0.read(GuestVa(at), &mut out).unwrap();
        out
    }
    fn word32(&mut self, at: u64) -> u32 {
        u32::from_le_bytes(self.bytes(at, 4).try_into().unwrap())
    }
    /// Writes a parameter record `{ size, user, pointer words... }`.
    fn param(&mut self, size: u64, user: i32, pointers: &[u64]) -> u64 {
        let mut record = size.to_le_bytes().to_vec();
        record.extend(user.to_le_bytes());
        record.extend([0; 4]);
        for p in pointers {
            record.extend(p.to_le_bytes());
        }
        self.0.write(GuestVa(PARAM), &record).unwrap();
        PARAM
    }
    /// A plain `{ size }` request-creation parameter.
    fn create_param(&mut self, size: u64) -> u64 {
        self.0.write(GuestVa(PARAM), &size.to_le_bytes()).unwrap();
        PARAM
    }
}

struct Driver {
    coordinator: Arc<Coordinator<ModelPort>>,
    dispatcher: Dispatcher,
    finished: Arc<AtomicUsize>,
    /// Epochs sealed: each answers every pending call or fails.
    epochs: usize,
    kernel: Kernel,
}
impl Driver {
    fn new() -> Self {
        Self::with(catalog())
    }
    /// The network services plus whole thread and process-exit families.
    fn with_exit_services() -> Self {
        let mut pairs = catalog();
        let start = pairs.len();
        pairs.extend(
            EXIT_SERVICES
                .iter()
                .enumerate()
                .map(|(i, &s)| (key(start + i), s)),
        );
        Self::with(pairs)
    }
    fn with(pairs: Vec<(ProviderKey<'static>, Service)>) -> Self {
        let kernel = Kernel::new(true);
        let providers: Vec<_> = pairs.iter().map(|&(k, s)| s.provider(k)).collect();
        let registry = Registry::new(&providers).unwrap();
        let imports = pairs.iter().map(|&(k, _)| Import {
            defined: false,
            identity: Some((k, STT_FUNC)),
            outcome: Linkage::MissingProvider,
        });
        let bindings = check(&registry, imports.collect::<Vec<_>>().into_iter()).unwrap();
        let coordinator = Arc::new(
            Coordinator::start(ModelPort::new(memory()), AddressMode::CheckedTranslated).unwrap(),
        );
        let dispatcher = Dispatcher::new(
            &registry,
            &bindings,
            &pairs,
            kernel.services(),
            GuestClock::new(kernel.services(), NonZeroU64::MIN),
            Limits::DEFAULT,
            ReadPath {
                limits: ReadLimits::DEFAULT,
                notifier: coordinator.notifier(),
            },
        )
        .unwrap();
        Self {
            coordinator,
            dispatcher,
            finished: Arc::new(AtomicUsize::new(0)),
            epochs: 0,
            kernel,
        }
    }
    fn guests(&self, count: usize) -> Vec<Guest> {
        (0..count)
            .map(|_| {
                let participant = self.coordinator.enter().unwrap();
                Guest(participant, Vec::new(), BTreeMap::new())
            })
            .collect()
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
        self.epochs += 1;
        let calls: Vec<_> = sealed.calls().collect();
        let mut served = Ok(());
        for (id, call) in calls {
            served = served.and_then(|()| {
                self.dispatcher
                    .answer(&self.coordinator, &mut sealed, id, call)
            });
        }
        // A network call never blocks, so nothing is ever ready later.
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
    /// Runs one guest body to completion; every call must be answered.
    fn solo<T: Send + 'static>(
        &mut self,
        body: impl FnOnce(&mut Guest) -> T + Send + 'static,
    ) -> T {
        let guest = self.guests(1).pop().unwrap();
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
        let guest = self.guests(1).pop().unwrap();
        let done = self.finished.load(Ordering::SeqCst) + 1;
        let worker = self.spawn(guest, body);
        let error = self.run(done).unwrap_err();
        (error, worker.join().unwrap())
    }
}

fn ok(results: Vec<Result<i64, Error>>) -> Vec<i64> {
    results.into_iter().map(Result::unwrap).collect()
}

#[test]
fn connection_state_is_disconnected_and_info_is_not_connected() {
    let mut d = Driver::new();
    let (results, state, untouched) = d.solo(|g| {
        g.fill(OUT, 256);
        let mut r = vec![
            g.call(Service::NetStateGet, &[0]),
            g.call(Service::NetStateGet, &[OUT]),
        ];
        let state = g.word32(OUT);
        g.fill(OUT, 256);
        r.extend([
            g.call(Service::NetInfoGet, &[5, 0]),
            g.call(Service::NetInfoGet, &[0, OUT]),
            g.call(Service::NetInfoGet, &[22, OUT]),
            g.call(Service::NetInfoGet, &[(-1i64) as u64, OUT]),
            g.call(Service::NetInfoGet, &[5, OUT]),
            g.call(Service::NetInfoGet, &[21, OUT]),
            // Only the low 32 bits of the code count.
            g.call(Service::NetInfoGet, &[(1 << 32) | 5, OUT]),
            // A read-only or unmapped info pointer is never touched.
            g.call(Service::NetInfoGet, &[5, ROM]),
            g.call(Service::NetInfoGet, &[5, HOLE]),
        ]);
        let untouched = g.bytes(OUT, 256).iter().all(|&b| b == FILL);
        (r, state, untouched)
    });
    let nc = code(net::NOT_CONNECTED);
    assert_eq!(
        ok(results),
        [
            code(net::INVALID_ADDR),
            0,
            code(net::INVALID_ADDR),
            code(net::INVALID_CODE),
            code(net::INVALID_CODE),
            code(net::INVALID_CODE),
            nc,
            nc,
            nc,
            nc,
            nc
        ]
    );
    assert_eq!(state, net::STATE_DISCONNECTED);
    assert!(untouched, "info is never written offline");
}

#[test]
fn unverified_info_codes_end_the_session_instead_of_guessing() {
    for info in 1..=4 {
        let mut d = Driver::new();
        let (error, result) = d.aborts(move |g| g.call(Service::NetInfoGet, &[info, OUT]));
        assert_eq!(error, Error::UnsupportedProfile);
        assert_eq!(result, Err(Error::Closed));
        assert_eq!(d.coordinator.failure(), Some(Error::UnsupportedProfile));
    }
}

#[test]
fn faulting_outputs_end_the_session_and_change_no_state() {
    for (service, args) in [
        (Service::NetStateGet, vec![ROM]),
        (Service::NetStateGet, vec![HOLE]),
        (Service::NetCallbackRegister, vec![0x4000, 0, HOLE]),
        (Service::NpStateGet, vec![1, ROM]),
        (Service::NpRequestCreate, vec![HOLE]),
        (Service::NpAuthRequestCreate, vec![HOLE]),
        (Service::NpAuthCodeGet, vec![1, HOLE, OUT, OUT]),
        (Service::NpAuthIdTokenGet, vec![1, HOLE, OUT]),
    ] {
        let mut d = Driver::new();
        let (error, result) = d.aborts(move |g| g.call(service, &args));
        assert!(matches!(error, Error::Memory(_)), "{service:?}: {error:?}");
        assert_eq!(result, Err(Error::Closed));
        assert_eq!(d.dispatcher.network_live(), (0, 0, 0), "{service:?}");
    }
    // A poll whose result cannot be written ends the session too.
    let mut d = Driver::new();
    let (error, _) = d.aborts(|g| {
        let p = g.create_param(np::REQUEST_PARAM_SIZE);
        let id = g.call(Service::NpRequestCreate, &[p]).unwrap() as u64;
        g.call(Service::NpReachabilityCheck, &[id, 1]).unwrap();
        g.call(Service::NpRequestPoll, &[id, ROM])
    });
    assert!(matches!(error, Error::Memory(_)));
    // So does an authorization poll, after a create and a data call.
    let mut d = Driver::new();
    let (error, _) = d.aborts(|g| {
        let p = g.create_param(auth::REQUEST_PARAM_SIZE);
        let id = g.call(Service::NpAuthRequestCreate, &[p]).unwrap() as u64;
        let p = g.param(auth::TOKEN_PARAM_SIZE, 1, &[ROM, ROM, ROM]);
        assert_eq!(g.call(Service::NpAuthIdTokenGet, &[id, p, OUT]), Ok(0));
        g.call(Service::NpAuthRequestPoll, &[id, ROM])
    });
    assert!(matches!(error, Error::Memory(_)));
    // A readable size word whose record runs into an unmapped page.
    let mut d = Driver::new();
    let (error, _) = d.aborts(|g| {
        let at = DATA + 0x1000 - 8;
        g.0.write(GuestVa(at), &auth::CODE_PARAM_SIZE.to_le_bytes())
            .unwrap();
        g.call(Service::NpAuthCodeGet, &[1, at, OUT, OUT])
    });
    assert!(matches!(error, Error::Memory(_)));
    // Read-only memory is readable: a create from it is only a bad size.
    let mut d = Driver::new();
    let results = d.solo(|g| {
        [
            g.call(Service::NpRequestCreate, &[ROM]),
            g.call(Service::NpAuthRequestCreate, &[ROM]),
        ]
    });
    assert_eq!(
        results.map(Result::unwrap),
        [code(np::INVALID_SIZE), code(auth::INVALID_SIZE)]
    );
    assert_eq!(d.dispatcher.network_live(), (0, 0, 0));
}

#[test]
fn connection_callbacks_are_bounded_slots_that_each_owe_one_event() {
    let mut d = Driver::new();
    let (results, ids, delivered) = d.solo(|g| {
        let mut r = vec![
            g.call(Service::NetCallbackRegister, &[0, 0, OUT]),
            g.call(Service::NetCallbackRegister, &[0x4000, 0, 0]),
            g.call(Service::NetCallbackCheck, &[]),
        ];
        let mut ids = Vec::new();
        for i in 0..NET_CALLBACKS as u64 {
            r.push(g.call(Service::NetCallbackRegister, &[0x4000, i, OUT + 8 * i]));
            ids.push(g.word32(OUT + 8 * i));
        }
        r.extend([
            g.call(Service::NetCallbackRegister, &[0x4000, 0, PARAM]),
            g.call(Service::NetCallbackCheck, &[]),
            g.call(Service::NetCallbackUnregister, &[NET_CALLBACKS as u64]),
            g.call(Service::NetCallbackUnregister, &[(-1i64) as u64]),
            g.call(Service::NetCallbackUnregister, &[3]),
            g.call(Service::NetCallbackUnregister, &[3]),
            g.call(Service::NetCallbackRegister, &[0x5000, 9, PARAM]),
        ]);
        ids.push(g.word32(PARAM));
        // Slot 3's first registration was delivered and freed; its new one
        // owes its own event. Nothing else is owed after that.
        r.push(g.call(Service::NetCallbackCheck, &[]));
        r.push(g.call(Service::NetCallbackCheck, &[]));
        (r, ids, g.1.clone())
    });
    let mut expected = vec![code(net::INVALID_ADDR), code(net::INVALID_ADDR), 0];
    expected.extend([0; NET_CALLBACKS]);
    expected.extend([
        code(net::CALLBACK_MAX),
        0,
        code(net::INVALID_ID),
        code(net::INVALID_ID),
        0,
        code(net::ID_NOT_FOUND),
        0,
        0,
        0,
    ]);
    assert_eq!(ok(results), expected);
    // Zero-based slots, and the lowest free slot is reused.
    assert_eq!(ids, [0, 1, 2, 3, 4, 5, 6, 7, 3]);
    assert_eq!(d.dispatcher.network_live(), (NET_CALLBACKS, 0, 0));
    // The first check had nothing registered. The second delivered each of
    // the eight registrations once, lowest slot first, as (disconnected,
    // argument); the third only the new registration; the last nothing.
    let mut expected: Vec<_> = (0..NET_CALLBACKS as u64)
        .map(|i| (0x4000, [net::EVENT_DISCONNECTED, i, 0, 0, 0, 0]))
        .collect();
    expected.push((0x5000, [net::EVENT_DISCONNECTED, 9, 0, 0, 0, 0]));
    assert_eq!(delivered, expected);
    assert_eq!(d.dispatcher.network_callbacks(), (0, 0, 0));
}

#[test]
fn account_state_is_signed_out_and_no_identity_is_written() {
    let mut d = Driver::new();
    let (results, state, untouched) = d.solo(|g| {
        g.fill(OUT, 64);
        let none = (-1i64) as u64;
        let mut r = vec![
            g.call(Service::NpStateGet, &[1, 0]),
            g.call(Service::NpStateGet, &[none, OUT]),
            g.call(Service::NpStateGet, &[1, OUT]),
        ];
        let state = g.word32(OUT);
        g.fill(OUT, 64);
        for service in [Service::NpOnlineIdGet, Service::NpAccountIdGet] {
            r.extend([
                g.call(service, &[none, OUT]),
                g.call(service, &[1, 0]),
                g.call(service, &[1, OUT]),
                // The output is never touched, even when unmapped.
                g.call(service, &[1, HOLE]),
            ]);
        }
        (r, state, g.bytes(OUT, 64).iter().all(|&b| b == FILL))
    });
    let (bad, out) = (code(np::INVALID_ARGUMENT), code(np::SIGNED_OUT));
    assert_eq!(
        ok(results),
        [bad, bad, 0, bad, bad, out, out, bad, bad, out, out]
    );
    assert_eq!(state, np::STATE_SIGNED_OUT);
    assert!(untouched);
}

/// The request rules shared by both request families, driven through the
/// identity family's services.
#[test]
fn identity_requests_finish_signed_out_once_and_obey_abort_and_delete() {
    let mut d = Driver::new();
    let (results, ids, polled) = d.solo(|g| {
        let mut r = Vec::new();
        let p = g.create_param(np::REQUEST_PARAM_SIZE);
        r.push(g.call(Service::NpRequestCreate, &[0]));
        let wrong = g.create_param(0x10);
        r.push(g.call(Service::NpRequestCreate, &[wrong]));
        let mut ids = Vec::new();
        for _ in 0..NP_REQUESTS {
            let p = g.create_param(np::REQUEST_PARAM_SIZE);
            ids.push(g.call(Service::NpRequestCreate, &[p]).unwrap());
        }
        r.push(g.call(Service::NpRequestCreate, &[p]));
        let [a, b, c] = [ids[0] as u64, ids[1] as u64, ids[2] as u64];
        let unknown = u64::from(np::REQUEST_BASE) + NP_REQUESTS as u64;
        let none = (-1i64) as u64;
        r.extend([
            g.call(Service::NpRequestPoll, &[a, 0]),
            // Never used: no operation started.
            g.call(Service::NpRequestPoll, &[a, OUT]),
            g.call(Service::NpReachabilityCheck, &[a, none]),
            g.call(Service::NpReachabilityCheck, &[0, 1]),
            g.call(Service::NpReachabilityCheck, &[unknown, 1]),
            g.call(Service::NpReachabilityCheck, &[a, 1]),
            // A finished request cannot be used again.
            g.call(Service::NpReachabilityCheck, &[a, 1]),
            g.call(Service::NpAccountAgeGet, &[a, 1, OUT]),
            g.call(Service::NpRequestPoll, &[a, OUT]),
        ]);
        let mut polled = vec![g.word32(OUT)];
        r.extend([
            g.call(Service::NpAccountAgeGet, &[b, none, OUT]),
            g.call(Service::NpAccountAgeGet, &[b, 1, 0]),
            g.call(Service::NpRequestAbort, &[b]),
            g.call(Service::NpAccountAgeGet, &[b, 1, OUT]),
            g.call(Service::NpRequestPoll, &[b, OUT]),
            // Aborting a finished request keeps its result.
            g.call(Service::NpAccountAgeGet, &[c, 1, PARAM]),
            g.call(Service::NpRequestAbort, &[c]),
            g.call(Service::NpRequestPoll, &[c, OUT + 8]),
        ]);
        polled.push(g.word32(OUT + 8));
        r.extend([
            g.call(Service::NpRequestAbort, &[unknown]),
            g.call(Service::NpRequestDelete, &[unknown]),
            g.call(Service::NpRequestDelete, &[0]),
            g.call(Service::NpRequestDelete, &[b]),
            g.call(Service::NpRequestDelete, &[b]),
            g.call(Service::NpRequestPoll, &[b, OUT]),
        ]);
        // The lowest free slot is reused.
        ids.push(g.call(Service::NpRequestCreate, &[p]).unwrap());
        (r, ids, polled)
    });
    let base = i64::from(np::REQUEST_BASE);
    let expected_ids: Vec<i64> = (0..NP_REQUESTS as i64)
        .map(|i| base + i)
        .chain([base + 1])
        .collect();
    assert_eq!(ids, expected_ids);
    let [bad, max, missing, id, aborted] = [
        np::INVALID_ARGUMENT,
        np::REQUEST_MAX,
        np::REQUEST_NOT_FOUND,
        np::INVALID_ID,
        np::ABORTED,
    ]
    .map(code);
    assert_eq!(
        ok(results),
        [
            bad,
            code(np::INVALID_SIZE),
            max,
            bad,
            id,
            bad,
            bad,
            missing,
            0,
            bad,
            bad,
            0,
            bad,
            bad,
            0,
            aborted,
            id,
            0,
            0,
            0,
            missing,
            missing,
            missing,
            0,
            missing,
            missing,
        ]
    );
    assert_eq!(polled, [np::SIGNED_OUT, np::SIGNED_OUT]);
    assert_eq!(d.dispatcher.network_live(), (0, NP_REQUESTS, 0));
}

#[test]
fn authorization_requests_never_produce_a_code_or_token() {
    let mut d = Driver::new();
    let (results, polled, untouched) = d.solo(|g| {
        let mut r = Vec::new();
        let create = |g: &mut Guest, size| {
            let p = g.create_param(size);
            g.call(Service::NpAuthRequestCreate, &[p])
        };
        r.push(g.call(Service::NpAuthRequestCreate, &[0]));
        r.push(create(g, 0x20));
        let mut ids = Vec::new();
        for _ in 0..AUTH_REQUESTS {
            ids.push(create(g, auth::REQUEST_PARAM_SIZE).unwrap() as u64);
        }
        r.push(create(g, auth::REQUEST_PARAM_SIZE));
        let unknown = u64::from(auth::REQUEST_BASE) + AUTH_REQUESTS as u64;
        let none = -1;
        let (code_id, token_id) = (ids[0], ids[1]);
        g.fill(OUT, 128);
        let out = OUT;
        let each = |g: &mut Guest, service, size, pointers: &[u64]| {
            let args = |id: u64, param: u64, o: u64| match service {
                Service::NpAuthCodeGet => vec![id, param, o, o],
                _ => vec![id, param, o],
            };
            let id = if service == Service::NpAuthCodeGet {
                code_id
            } else {
                token_id
            };
            let mut r = Vec::new();
            let p = g.param(size, 1, pointers);
            r.push(g.call(service, &args(id, 0, out)));
            r.push(g.call(service, &args(id, p, 0)));
            let p = g.param(size + 8, 1, pointers);
            r.push(g.call(service, &args(id, p, out)));
            let p = g.param(size, none, pointers);
            r.push(g.call(service, &args(id, p, out)));
            for null in 0..pointers.len() {
                let mut ptrs = pointers.to_vec();
                ptrs[null] = 0;
                let p = g.param(size, 1, &ptrs);
                r.push(g.call(service, &args(id, p, out)));
            }
            let p = g.param(size, 1, pointers);
            r.push(g.call(service, &args(0, p, out)));
            r.push(g.call(service, &args(unknown, p, out)));
            // Used once, then refused as already used.
            r.push(g.call(service, &args(id, p, out)));
            r.push(g.call(service, &args(id, p, out)));
            r
        };
        r.extend(each(
            g,
            Service::NpAuthCodeGet,
            auth::CODE_PARAM_SIZE,
            &[ROM, ROM],
        ));
        r.extend(each(
            g,
            Service::NpAuthIdTokenGet,
            auth::TOKEN_PARAM_SIZE,
            &[ROM, ROM, ROM],
        ));
        let untouched = g.bytes(OUT, 128).iter().all(|&b| b == FILL);
        let aborted = ids[2];
        r.extend([
            g.call(Service::NpAuthRequestPoll, &[code_id, 0]),
            g.call(Service::NpAuthRequestPoll, &[0, OUT]),
            g.call(Service::NpAuthRequestPoll, &[unknown, OUT]),
            g.call(Service::NpAuthRequestPoll, &[aborted, OUT]),
            g.call(Service::NpAuthRequestPoll, &[code_id, OUT + 0x40]),
            g.call(Service::NpAuthRequestPoll, &[token_id, OUT + 0x48]),
            g.call(Service::NpAuthRequestAbort, &[aborted]),
        ]);
        let p = g.param(auth::CODE_PARAM_SIZE, 1, &[ROM, ROM]);
        let neg = (-1i64) as u64;
        r.extend([
            g.call(Service::NpAuthCodeGet, &[code_id, p, 0, out]),
            // `code_id` was already consumed above, so this returns INVALID_ARGUMENT.
            g.call(Service::NpAuthCodeGet, &[code_id, p, out, 0]),
            g.call(Service::NpAuthCodeGet, &[neg, p, out, out]),
            g.call(Service::NpAuthRequestPoll, &[neg, OUT]),
            g.call(Service::NpAuthRequestPoll, &[aborted, OUT]),
            g.call(Service::NpAuthCodeGet, &[aborted, p, OUT, OUT]),
            g.call(Service::NpAuthRequestAbort, &[0]),
            g.call(Service::NpAuthRequestAbort, &[(-5i64) as u64]),
            g.call(Service::NpAuthRequestAbort, &[unknown]),
            g.call(Service::NpAuthRequestDelete, &[0]),
            g.call(Service::NpAuthRequestDelete, &[neg]),
            g.call(Service::NpAuthRequestDelete, &[unknown]),
            g.call(Service::NpAuthRequestDelete, &[aborted]),
            g.call(Service::NpAuthRequestDelete, &[aborted]),
        ]);
        let polled = [g.word32(OUT + 0x40), g.word32(OUT + 0x48)];
        (r, polled, untouched)
    });
    let [bad, size, max, missing, id, aborted] = [
        auth::INVALID_ARGUMENT,
        auth::INVALID_SIZE,
        auth::REQUEST_MAX,
        auth::REQUEST_NOT_FOUND,
        auth::INVALID_ID,
        auth::ABORTED,
    ]
    .map(code);
    let used = |pointers: usize| {
        let mut v = vec![bad, bad, size, bad];
        v.extend(std::iter::repeat_n(bad, pointers));
        v.extend([bad, missing, 0, bad]);
        v
    };
    let mut expected = vec![bad, size];
    expected.push(max);
    expected.extend(used(2));
    expected.extend(used(3));
    expected.extend([bad, bad, missing, id, 0, 0, 0]);
    expected.extend([
        bad, bad, bad, bad, id, aborted, bad, bad, missing, bad, bad, missing, 0, missing,
    ]);
    assert_eq!(ok(results), expected);
    assert_eq!(polled, [np::SIGNED_OUT, np::SIGNED_OUT]);
    assert!(untouched, "no code, issuer or token bytes are produced");
    assert_eq!(d.dispatcher.network_live(), (0, 0, AUTH_REQUESTS - 1));
}

/// Only the code output is checked: a null issuer pointer on an unused
/// request still consumes it and defers the signed-out result, while a null
/// code output refuses without consuming the request.
#[test]
fn a_null_issuer_is_not_checked_but_a_null_code_is() {
    let mut d = Driver::new();
    let (results, polled) = d.solo(|g| {
        let c = g.create_param(auth::REQUEST_PARAM_SIZE);
        let id = g.call(Service::NpAuthRequestCreate, &[c]).unwrap() as u64;
        let id2 = g.call(Service::NpAuthRequestCreate, &[c]).unwrap() as u64;
        let p = g.param(auth::CODE_PARAM_SIZE, 1, &[ROM, ROM]);
        g.fill(OUT, 16);
        let r = [
            g.call(Service::NpAuthCodeGet, &[id, p, 0, OUT]),
            g.call(Service::NpAuthRequestPoll, &[id, OUT + 8]),
            g.call(Service::NpAuthCodeGet, &[id, p, OUT, 0]),
            g.call(Service::NpAuthRequestPoll, &[id, OUT + 8]),
            g.call(Service::NpAuthCodeGet, &[id2, p, OUT, HOLE]),
        ];
        (r, (g.bytes(OUT, 8), g.word32(OUT + 8)))
    });
    assert_eq!(
        results.map(Result::unwrap),
        [
            code(auth::INVALID_ARGUMENT),
            code(auth::INVALID_ID),
            0,
            0,
            0
        ]
    );
    assert_eq!(polled, (vec![FILL; 8], np::SIGNED_OUT));
    assert_eq!(d.dispatcher.network_live(), (0, 0, 2));
}

/// Timeout coverage: no network call ever blocks or waits for time. Each
/// call is answered in the epoch it arrives in, a request never polls as
/// running, and the outcome does not change when guest time passes.
#[test]
fn no_network_call_blocks_or_depends_on_time() {
    // One round: fresh requests, every service once, then the requests freed.
    /// Each call's result, and the result word the last poll wrote.
    type Round = (Vec<(Service, Result<i64, Error>)>, u32);
    fn round(g: &mut Guest) -> Round {
        g.fill(OUT, 64);
        let p = g.create_param(np::REQUEST_PARAM_SIZE);
        let np_id = g.call(Service::NpRequestCreate, &[p]).unwrap() as u64;
        let a = g.call(Service::NpAuthRequestCreate, &[p]).unwrap() as u64;
        let mut r = Vec::new();
        for service in Service::NETWORK {
            let args: Vec<u64> = match service {
                Service::NetCallbackRegister => vec![0x4000, 0, OUT],
                Service::NetCallbackUnregister => vec![0],
                Service::NetInfoGet => vec![5, OUT],
                Service::NetStateGet | Service::NpRequestCreate => vec![OUT],
                Service::NpAuthRequestCreate => vec![OUT],
                Service::NpRequestPoll | Service::NpReachabilityCheck => vec![np_id, OUT],
                Service::NpAccountAgeGet => vec![np_id, 1, OUT],
                Service::NpRequestAbort | Service::NpRequestDelete => vec![np_id + 9],
                Service::NpAuthRequestPoll => vec![a, OUT],
                Service::NpAuthRequestAbort | Service::NpAuthRequestDelete => vec![a + 9],
                _ => vec![1, OUT],
            };
            r.push((service, g.call(service, &args)));
        }
        // The reachability check used the identity request: it has finished.
        r.push((
            Service::NpRequestPoll,
            g.call(Service::NpRequestPoll, &[np_id, OUT + 16]),
        ));
        let polled = g.word32(OUT + 16);
        r.push((
            Service::NpRequestDelete,
            g.call(Service::NpRequestDelete, &[np_id]),
        ));
        r.push((
            Service::NpAuthRequestDelete,
            g.call(Service::NpAuthRequestDelete, &[a]),
        ));
        (r, polled)
    }
    let mut d = Driver::new();
    let first = d.solo(round);
    // An hour of guest time passes between the rounds.
    d.kernel
        .services()
        .advance(Duration::from_secs(3600))
        .unwrap();
    let second = d.solo(round);
    let calls = Service::NETWORK.len() + 5;
    let ((first, written), (second, again)) = (first, second);
    assert_eq!(first.len(), calls - 2);
    // One epoch per call: nothing was answered later.
    assert_eq!(d.epochs, 2 * calls);
    assert_eq!(first, second, "the outcome does not depend on time");
    assert_eq!(written, again);
    for (service, result) in &first {
        assert!(result.is_ok(), "{service:?}");
    }
    // A poll answers not-yet-used, or finished with the signed-out result,
    // and never running.
    let polled: Vec<_> = first
        .iter()
        .filter(|(s, _)| matches!(s, Service::NpRequestPoll | Service::NpAuthRequestPoll))
        .map(|(_, r)| *r)
        .collect();
    assert_eq!(
        polled,
        [Ok(code(np::INVALID_ID)), Ok(code(auth::INVALID_ID)), Ok(0)]
    );
    assert_eq!(written, np::SIGNED_OUT);
    assert_eq!(d.dispatcher.network_live(), (0, 0, 0));
}

/// Cancellation coverage: a session cancelled with registrations and
/// requests live holds no wait tokens, later calls fail as cancelled, and the
/// tables stay bounded and owned by the dispatcher.
#[test]
fn cancelling_a_session_with_live_network_state_holds_no_tokens() {
    let mut d = Driver::new();
    d.solo(|g| {
        let p = g.create_param(np::REQUEST_PARAM_SIZE);
        g.call(Service::NetCallbackRegister, &[0x4000, 0, OUT])
            .unwrap();
        g.call(Service::NpRequestCreate, &[p]).unwrap();
        g.call(Service::NpAuthRequestCreate, &[p]).unwrap();
    });
    assert_eq!(d.dispatcher.network_live(), (1, 1, 1));
    let mut late = d.guests(1).pop().unwrap();
    d.coordinator.cancel();
    assert_eq!(d.dispatcher.drain().unwrap().len(), 0);
    for service in Service::NETWORK {
        assert_eq!(
            late.call(service, &[]),
            Err(Error::Cancelled),
            "{service:?}"
        );
    }
    late.0.exit();
    assert_eq!(d.dispatcher.network_live(), (1, 1, 1));
}

/// Cancelling while several threads are mid-way through network calls ends
/// every one of them closed or answered, never hung or half-applied.
#[test]
fn cancelling_while_threads_call_network_services_never_hangs() {
    let mut d = Driver::new();
    let guests = d.guests(4);
    let started = Arc::new(AtomicUsize::new(0));
    let workers: Vec<_> = guests
        .into_iter()
        .enumerate()
        .map(|(i, guest)| {
            let started = started.clone();
            d.spawn(guest, move |g| {
                let out = OUT + 8 * i as u64;
                let mut answered = 0usize;
                loop {
                    started.fetch_add(1, Ordering::SeqCst);
                    match g.call(Service::NetCallbackRegister, &[0x4000, 0, out]) {
                        Ok(r) => {
                            answered += 1;
                            if r == 0 {
                                let mut id = [0; 4];
                                if g.0.read(GuestVa(out), &mut id).is_err() {
                                    return answered;
                                }
                                let id = u64::from(u32::from_le_bytes(id));
                                if g.call(Service::NetCallbackUnregister, &[id]).is_err() {
                                    return answered;
                                }
                            }
                        }
                        Err(Error::Cancelled | Error::Closed) => return answered,
                        Err(e) => panic!("{e:?}"),
                    }
                }
            })
        })
        .collect();
    let limit = Instant::now() + LONG;
    while started.load(Ordering::SeqCst) < 40 {
        assert!(Instant::now() < limit);
        if let Ok(Wakeup::Request) = d.coordinator.wait_for_request(Duration::from_millis(2)) {
            d.epoch().unwrap();
        }
    }
    d.coordinator.cancel();
    assert_eq!(d.dispatcher.drain().unwrap().len(), 0);
    let answered: usize = workers.into_iter().map(|w| w.join().unwrap()).sum();
    // Each thread has at most one registration in flight at the cancel, so
    // all but those were answered before it.
    assert!(answered >= 40 - 4, "{answered}");
}

/// Concurrent registrations from many threads fill the table exactly once:
/// distinct slots for the first eight, CALLBACK_MAX for the rest.
#[test]
fn concurrent_registrations_fill_each_slot_exactly_once() {
    let mut d = Driver::new();
    let threads = 12;
    let workers: Vec<_> = d
        .guests(threads)
        .into_iter()
        .enumerate()
        .map(|(i, guest)| {
            d.spawn(guest, move |g| {
                let out = OUT + 8 * i as u64;
                let r = g.call(Service::NetCallbackRegister, &[0x4000, i as u64, out]);
                (r, g.word32(out))
            })
        })
        .collect();
    d.run(threads).unwrap();
    let mut slots = Vec::new();
    let mut full = 0;
    for w in workers {
        match w.join().unwrap() {
            (Ok(0), slot) => slots.push(slot),
            (Ok(r), _) if r == code(net::CALLBACK_MAX) => full += 1,
            other => panic!("{other:?}"),
        }
    }
    slots.sort_unstable();
    assert_eq!(slots, (0..NET_CALLBACKS as u32).collect::<Vec<_>>());
    assert_eq!(full, threads - NET_CALLBACKS);
}

#[test]
fn network_families_must_be_bound_whole_in_one_scope() {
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
    assert_eq!(build(&catalog()), Ok(()));
    // Single-service queries bind alone.
    let all = catalog();
    for single in [0, 1, 5, 6, 7, 23] {
        assert_eq!(build(&all[single..=single]), Ok(()), "{:?}", all[single].1);
    }
    // A family that shares a table refuses when partial.
    for (start, len) in [(2, 3), (8, 6), (14, 6), (20, 3)] {
        assert_eq!(build(&all[start..start + len]), Ok(()));
        assert_eq!(
            build(&all[start..start + len - 1]),
            Err(CatalogError::Ownership)
        );
        assert_eq!(
            build(&all[start + 1..start + len]),
            Err(CatalogError::Ownership)
        );
    }
    // Every member of one family in another library scope refuses too.
    let mut split = all[2..5].to_vec();
    split[0].0.library = b"other-library";
    assert_eq!(build(&split), Err(CatalogError::Ownership));
    assert!(
        all.iter()
            .all(|(k, s)| s.provider(*k).status == Status::Implemented)
    );
}

#[test]
fn the_manifest_selects_network_services_by_name() {
    // Every service, core, network and support, round-trips through its
    // unique name.
    let mut names = std::collections::BTreeSet::new();
    for service in Service::each() {
        assert!(names.insert(service.name()), "{service:?}");
        assert_eq!(Service::from_name(service.name().as_bytes()), Some(service));
    }
    assert_eq!(names.len(), Service::each().count());
    let text = b"service NetStateGet net 0x101 net 0x1 ABCDEFGHIJK\nmodule net 0x101\n";
    assert!(manifest::parse(text, 1 << 20).is_ok());
    let partial = b"service NetCallbackCheck net 0x101 net 0x1 ABCDEFGHIJK\nmodule net 0x101\n";
    assert!(matches!(
        manifest::parse(partial, 1 << 20),
        Err(manifest::ManifestError::Catalog(CatalogError::Ownership))
    ));
}

#[path = "network_callback_tests.rs"]
mod callbacks;
