//! #67 slice 6 end to end over the model-port coordinator: guest threads
//! created, joined, detached and ended through the dispatcher, each on its
//! own real host thread, plus pure lifecycle tests. Threads are started the
//! way `GuestThread::start_reserved` starts them (a reserved participant and
//! a pool slot written in the creator's sealed epoch), and run scripted
//! bodies that call imports through their participant instead of native
//! code. Keys, NIDs, entries and the attribute record are synthetic.
use super::*;
use crate::coordinator::{
    AddressMode, Coordinator, ImportId, ModelPort, Participant, Reply, Request, Sealed, Wakeup,
};
use crate::services::preflight::{Import, STT_FUNC, check};
use crate::services::sync::{INFINITE, RESET_AUTO, RESET_MANUAL};
use crate::services::waits::{Limits, now};
use crate::services::{
    Dispatcher, KEYS_MAX, ProcessEnvelope, Provider, ProviderKey, ReadLimits, ReadPath, Registry,
    Service,
};
use crate::tls::{
    Arg, EntryKind, EntryRequest, PoolConfig, StaticTlsPlan, ThreadBlock, ThreadPool, TlsCaps,
    TlsLayout,
};
use nw_kernel::{GuestClock, Kernel};
use nw_loader::container::dynamic::Tls;
use nw_loader::container::linkage::Outcome as Linkage;
use nw_memory::{Backend, ByteRange, Error as MemoryError, Memory, Protection};
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DATA: u64 = 0x10000;
const ROM: u64 = 0x20000;
const HOLE: u64 = 0x30000;
const STACK: u64 = DATA + 0xf00;
/// Join value destinations, one word per thread.
const OUT: u64 = DATA + 0x100;
/// The thread-create attribute record.
const ATTR: u64 = DATA + 0x80;
const POOL: u64 = 0x1000_0000;
/// Hang guard only: a passing run never comes near it, but 126 debug threads
/// on a saturated machine can take well over 20 s.
const LONG: Duration = Duration::from_secs(120);
const MODULE: &[u8] = b"svc-module";
const LIBRARY: &[u8] = b"svc-library";
const NIDS: [&[u8]; Service::ALL.len()] = [
    b"nid-svc-00-",
    b"nid-svc-01-",
    b"nid-svc-02-",
    b"nid-svc-03-",
    b"nid-svc-04-",
    b"nid-svc-05-",
    b"nid-svc-06-",
    b"nid-svc-07-",
    b"nid-svc-08-",
    b"nid-svc-09-",
    b"nid-svc-10-",
    b"nid-svc-11-",
    b"nid-svc-12-",
    b"nid-svc-13-",
    b"nid-svc-14-",
    b"nid-svc-15-",
    b"nid-svc-16-",
    b"nid-svc-17-",
    b"nid-svc-18-",
    b"nid-svc-19-",
    b"nid-svc-20-",
    b"nid-svc-21-",
    b"nid-svc-22-",
    b"nid-svc-23-",
    b"nid-svc-24-",
    b"nid-svc-25-",
    b"nid-svc-26-",
    b"nid-svc-27-",
    b"nid-svc-28-",
    b"nid-svc-29-",
    b"nid-svc-30-",
    b"nid-svc-31-",
    b"nid-svc-32-",
    b"nid-svc-33-",
    b"nid-svc-34-",
    b"nid-svc-35-",
    b"nid-svc-36-",
    b"nid-svc-37-",
    b"nid-svc-38-",
    b"nid-svc-39-",
    b"nid-svc-40-",
    b"nid-svc-41-",
    b"nid-svc-42-",
    b"nid-svc-43-",
    b"nid-svc-44-",
    b"nid-svc-45-",
    b"nid-svc-46-",
    b"nid-svc-47-",
    b"nid-svc-48-",
    b"nid-svc-49-",
    b"nid-svc-50-",
    b"nid-svc-51-",
    b"nid-svc-52-",
    b"nid-svc-53-",
    b"nid-svc-54-",
    b"nid-svc-55-",
    b"nid-svc-56-",
    b"nid-svc-57-",
    b"nid-svc-58-",
    b"nid-svc-59-",
    b"nid-svc-60-",
    b"nid-svc-61-",
    b"nid-svc-62-",
    b"nid-svc-63-",
    b"nid-svc-64-",
    b"nid-svc-65-",
    b"nid-svc-66-",
    b"nid-svc-67-",
    b"nid-svc-68-",
    b"nid-svc-69-",
    b"nid-svc-70-",
    b"nid-svc-71-",
    b"nid-svc-72-",
    b"nid-svc-73-",
    b"nid-svc-74-",
    b"nid-svc-75-",
    b"nid-svc-76-",
    b"nid-svc-77-",
    b"nid-svc-78-",
    b"nid-svc-79-",
    b"nid-svc-80-",
    b"nid-svc-81-",
    b"nid-svc-82-",
    b"nid-svc-83-",
    b"nid-svc-84-",
    b"nid-svc-85-",
    b"nid-svc-86-",
    b"nid-svc-87-",
    b"nid-svc-88-",
    b"nid-svc-89-",
    b"nid-svc-90-",
    b"nid-svc-91-",
    b"nid-svc-92-",
    b"nid-svc-93-",
    b"nid-svc-94-",
    b"nid-svc-95-",
    b"nid-svc-96-",
    b"nid-svc-97-",
    b"nid-svc-98-",
    b"nid-svc-99-",
    b"nid-svc-100",
    b"nid-svc-101",
    b"nid-svc-102",
    b"nid-svc-103",
    b"nid-svc-104",
    b"nid-svc-105",
    b"nid-svc-106",
    b"nid-svc-107",
    b"nid-svc-108",
    b"nid-svc-109",
    b"nid-svc-110",
    b"nid-svc-111",
    b"nid-svc-112",
    b"nid-svc-113",
    b"nid-svc-114",
    b"nid-svc-115",
    b"nid-svc-116",
    b"nid-svc-117",
    b"nid-svc-118",
    b"nid-svc-119",
    b"nid-svc-120",
    b"nid-svc-121",
    b"nid-svc-122",
    b"nid-svc-123",
    b"nid-svc-124",
    b"nid-svc-125",
    b"nid-svc-126",
];
/// Entry addresses of the scripted bodies (never executed as code).
const E_RET: u64 = 0x5000_0000;
const E_EXIT: u64 = 0x5000_0100;
const E_SELF: u64 = 0x5000_0200;
const E_WAIT: u64 = 0x5000_0300;
const E_JOIN: u64 = 0x5000_0400;
const E_WAIT_EXIT: u64 = 0x5000_0500;
const E_KEYS: u64 = 0x5000_0600;
const E_ERRNO: u64 = 0x5000_0700;
const E_SET: u64 = 0x5000_0800;
const E_FAULT: u64 = 0x5000_0900;
const E_MAIN: u64 = 0x5000_1000;
const MAGIC: u64 = 0x7e57_0000_0000_0000;

fn key(nid: &'static [u8]) -> ProviderKey<'static> {
    ProviderKey {
        module: MODULE,
        library: LIBRARY,
        nid,
        module_version: 1,
        library_version: 1,
    }
}
fn catalog() -> Vec<(ProviderKey<'static>, Service)> {
    NIDS.iter()
        .zip(Service::ALL)
        .map(|(nid, service)| (key(nid), service))
        .collect()
}
fn import_of(service: Service) -> ImportId {
    ImportId(Service::ALL.iter().position(|&s| s == service).unwrap() as u32)
}
fn err(errno: Errno) -> i64 {
    -i64::from(errno.0)
}

/// How a scripted body ended: a thread-exit reply, or a host error.
#[derive(Debug)]
enum End {
    Exit(u64),
    Fail(Error),
}
impl From<Error> for End {
    fn from(error: Error) -> Self {
        Self::Fail(error)
    }
}
type Body = Arc<dyn Fn(&mut Guest, u64) -> Result<u64, End> + Send + Sync>;

/// A scripted guest thread: imports through its participant. A callback
/// runs the body registered at its entry, as the native runtime would run
/// the guest function there.
struct Guest {
    participant: Participant<ModelPort>,
    bodies: Arc<BTreeMap<u64, Body>>,
}
impl Guest {
    fn call(&mut self, service: Service, args: &[u64]) -> Result<i64, End> {
        let mut regs = [0; 6];
        regs[..args.len()].copy_from_slice(args);
        let request = Request {
            import: import_of(service),
            args: regs,
            rsp: GuestVa(STACK),
        };
        let reply = self.participant.call(request)?;
        match self.follow(reply)? {
            Reply::Return { rax, .. } => Ok(rax as i64),
            Reply::Exit { value } => Err(End::Exit(value)),
            Reply::Callback { .. } => Err(End::Fail(Error::Host)),
        }
    }
    /// Runs callbacks until an answer that is not one (`runtime::follow`).
    fn follow(&mut self, mut reply: Reply) -> Result<Reply, End> {
        while let Reply::Callback { entry, args } = reply {
            let body = self.bodies.get(&entry.0).cloned();
            let body = body.ok_or(End::Fail(Error::MissingFunction))?;
            let rax = body(self, args[0])?;
            reply = self.participant.returned(rax)?;
        }
        Ok(reply)
    }
    /// The end of a body: the exit calls the native runtime makes
    /// (`runtime::end`), then the thread's value.
    fn end(&mut self, result: Result<u64, End>) -> Result<u64, End> {
        let value = result?;
        let Some(reply) = self.participant.exiting(value)? else {
            return Ok(value);
        };
        match self.follow(reply)? {
            Reply::Exit { value } => Ok(value),
            _ => Err(End::Fail(Error::OutOfOrder)),
        }
    }
    fn word(&mut self, at: u64) -> Result<u64, End> {
        let mut bytes = [0; 8];
        self.participant.read(GuestVa(at), &mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }
    fn put(&mut self, at: u64, value: u64) -> Result<(), End> {
        Ok(self.participant.write(GuestVa(at), &value.to_le_bytes())?)
    }
    fn create(&mut self, entry: u64, arg: u64, attrs: u64) -> Result<i64, End> {
        self.call(Service::ThreadCreate, &[entry, arg, attrs])
    }
    /// Joins `thread`; the value lands at `out` (0: not wanted).
    fn join(&mut self, thread: u64, out: u64) -> Result<i64, End> {
        self.call(Service::ThreadJoin, &[thread, out])
    }
    /// A manual or auto event, unsignalled; its handle.
    fn event(&mut self, reset: u64) -> Result<u64, End> {
        let at = DATA + 0x40;
        assert_eq!(self.call(Service::EventCreate, &[at, reset, 0])?, 0);
        self.word(at)
    }
    /// Parks in import calls until the driver opens `gate`, so the driver
    /// can wait for a state of the other threads.
    fn wait_for(&mut self, gate: &AtomicBool) -> Result<(), End> {
        while !gate.load(Ordering::SeqCst) {
            self.call(Service::ThreadSelf, &[])?;
        }
        Ok(())
    }
    fn attrs(&mut self, state: u32, reserved: u32) -> Result<u64, End> {
        let mut bytes = [0; 8];
        bytes[..4].copy_from_slice(&state.to_le_bytes());
        bytes[4..].copy_from_slice(&reserved.to_le_bytes());
        self.participant.write(GuestVa(ATTR), &bytes)?;
        Ok(ATTR)
    }
}

/// A started thread waiting for `resume` to be launched on a host thread.
struct Launch {
    participant: Participant<ModelPort>,
    block: ThreadBlock,
    body: Body,
    bodies: Arc<BTreeMap<u64, Body>>,
    arg: u64,
    tag: u64,
}

/// The main thread: attached with its own pool slot, run by the test.
struct Main {
    /// Its guest thread: the tag of its end in `Dispatcher::exited`.
    thread: u64,
    errno: GuestVa,
    worker: JoinHandle<Result<u64, End>>,
}

/// What a body's end reports to `Dispatcher::exited`: a thread-exit reply
/// is the thread's value like a return.
fn outcome(result: Result<u64, End>) -> Result<u64, Error> {
    match result {
        Ok(value) | Err(End::Exit(value)) => Ok(value),
        Err(End::Fail(error)) => Err(error),
    }
}

type Exit = (u64, Result<u64, Error>);

struct Driver {
    coordinator: Arc<Coordinator<ModelPort>>,
    dispatcher: Dispatcher,
    pool: Arc<Mutex<ThreadPool>>,
    memory: Memory,
    _kernel: Kernel,
    bodies: Arc<BTreeMap<u64, Body>>,
    launches: Vec<Launch>,
    exits: (Sender<Exit>, Receiver<Exit>),
    workers: Vec<JoinHandle<()>>,
    /// Every exit the driver received, in arrival order.
    ended: Vec<Exit>,
    /// The errno word of every thread started, by handle.
    errnos: BTreeMap<u64, u64>,
    /// Set when the driver first runs ([`Self::start`]); main bodies wait
    /// for it. Every main is admitted and attached before any of them
    /// runs: a main that ran early could park (a posted call closes
    /// admission, so the next `enter` is `Busy`) or end and free its
    /// slot while its end is unreported (the next `attach` there is
    /// `Busy`, its documented contract).
    started: Arc<AtomicBool>,
}

fn request(entry: u64, arg: u64) -> EntryRequest<'static> {
    EntryRequest {
        target: GuestVa(entry),
        kind: EntryKind::Call,
        args: [
            Arg::Value(arg),
            Arg::Value(0),
            Arg::Value(0),
            Arg::Value(0),
            Arg::Value(0),
            Arg::Value(0),
        ],
        block: None,
    }
}

/// Runs a body on its own host thread; at its end the participant exits,
/// the pool slot is freed and only then is the exit sent (the #66 order).
fn launch(
    launch: Launch,
    pool: Arc<Mutex<ThreadPool>>,
    exits: Sender<Exit>,
    notifier: crate::coordinator::Notifier,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let Launch {
            participant,
            block,
            body,
            bodies,
            arg,
            tag,
        } = launch;
        let mut guest = Guest {
            participant,
            bodies,
        };
        let result = body(&mut guest, arg);
        let result = outcome(guest.end(result));
        guest.participant.exit();
        pool.lock().unwrap().release(&block).unwrap();
        let _ = exits.send((tag, result));
        notifier.notify();
    })
}

impl Driver {
    fn new(limits: Limits) -> Self {
        let memory = Memory::with_backend(64 << 20, Backend::Model);
        for (start, protection) in [(DATA, Protection::ReadWrite), (ROM, Protection::Read)] {
            let backing = memory.allocate(4096).unwrap();
            let range = ByteRange::new(GuestVa(start), 4096).unwrap();
            memory.map(range, backing, 0, protection).unwrap();
        }
        let module = Tls {
            address: 0,
            initialized_bytes: 8,
            memory_bytes: 16,
            alignment: 16,
        };
        let plan = StaticTlsPlan::new(&[&module], TlsLayout::FREEBSD_AMD64, TlsCaps::MAX).unwrap();
        let config = PoolConfig {
            base: GuestVa(POOL),
            slots: 64,
            stack_bytes: 16 << 10,
            guard_bytes: 16 << 10,
        };
        let pool = ThreadPool::new(&memory, plan, &[&[7; 8]], config).unwrap();
        let coordinator = Arc::new(
            Coordinator::start(
                ModelPort::new(memory.clone()),
                AddressMode::CheckedTranslated,
            )
            .unwrap(),
        );
        let mut providers: Vec<Provider> = catalog().iter().map(|&(k, s)| s.provider(k)).collect();
        providers.reverse();
        let registry = Registry::new(&providers).unwrap();
        let imports = NIDS.iter().map(|nid| Import {
            defined: false,
            identity: Some((key(nid), STT_FUNC)),
            outcome: Linkage::MissingProvider,
        });
        let bindings = check(&registry, imports).unwrap();
        let kernel = Kernel::new(true);
        let clock = GuestClock::new(kernel.services(), NonZeroU64::new(1_000_000_000).unwrap());
        let dispatcher = Dispatcher::new(
            &registry,
            &bindings,
            &catalog(),
            kernel.services(),
            clock,
            limits,
            ReadPath {
                limits: ReadLimits::DEFAULT,
                notifier: coordinator.notifier(),
            },
        )
        .unwrap();
        let mut driver = Self {
            coordinator,
            dispatcher,
            pool: Arc::new(Mutex::new(pool)),
            memory,
            _kernel: kernel,
            bodies: Arc::new(BTreeMap::new()),
            launches: Vec::new(),
            exits: channel(),
            workers: Vec::new(),
            ended: Vec::new(),
            errnos: BTreeMap::new(),
            started: Arc::new(AtomicBool::new(false)),
        };
        driver.standard_bodies();
        driver
    }
    fn body(
        &mut self,
        entry: u64,
        f: impl Fn(&mut Guest, u64) -> Result<u64, End> + Send + Sync + 'static,
    ) {
        Arc::make_mut(&mut self.bodies).insert(entry, Arc::new(f));
    }
    fn standard_bodies(&mut self) {
        self.body(E_RET, |_, arg| Ok(arg * 3 + 1));
        self.body(E_EXIT, |g, arg| {
            g.call(Service::ThreadExit, &[arg ^ MAGIC])?;
            // Never reached: the exit reply ends the thread.
            Ok(0xbad)
        });
        self.body(E_SELF, |g, _| Ok(g.call(Service::ThreadSelf, &[])? as u64));
        // Waits for the event `arg`, then returns its own handle.
        self.body(E_WAIT, |g, event| {
            assert_eq!(g.call(Service::EventWait, &[event, INFINITE])?, 0);
            Ok(g.call(Service::ThreadSelf, &[])? as u64)
        });
        // Joins the thread `arg` and returns its value plus one.
        self.body(E_JOIN, |g, thread| {
            let out = OUT + 8 * 63;
            assert_eq!(g.join(thread, out)?, 0);
            Ok(g.word(out)? + 1)
        });
        // Waits for the event `arg`, then exits through the service.
        self.body(E_WAIT_EXIT, |g, event| {
            assert_eq!(g.call(Service::EventWait, &[event, INFINITE])?, 0);
            g.call(Service::ThreadExit, &[0xabc])?;
            Ok(0xbad)
        });
        // arg = key | index << 16 | event << 32: sets its own value, waits
        // until every thread has set one, and returns what it reads back.
        self.body(E_KEYS, |g, arg| {
            let (key, index, event) = (arg & 0xffff, (arg >> 16) & 0xffff, arg >> 32);
            assert_eq!(g.call(Service::KeySetValue, &[key, 0x100 + index])?, 0);
            assert_eq!(g.call(Service::EventWait, &[event, INFINITE])?, 0);
            // An unset and an invalid key read 0.
            assert_eq!(g.call(Service::KeyGetValue, &[key + 1])?, 0);
            assert_eq!(g.call(Service::KeyGetValue, &[0])?, 0);
            Ok(g.call(Service::KeyGetValue, &[key])? as u64)
        });
        // arg = index | event << 32: checks a zero errno word, writes its
        // own, fails a service, waits, and returns the word's address once
        // the word still holds its own value.
        self.body(E_ERRNO, |g, arg| {
            let (index, event) = (arg & 0xffff_ffff, arg >> 32);
            let at = g.call(Service::ErrnoLocation, &[])? as u64;
            assert_eq!(g.word(at)?, 0, "a fresh thread's errno word is zero");
            g.put(at, 1000 + index)?;
            // A failing service answers in RAX and leaves errno alone.
            assert_eq!(g.call(Service::KeyDelete, &[0])?, err(Errno::EINVAL));
            assert_eq!(g.call(Service::EventWait, &[event, INFINITE])?, 0);
            assert_eq!(g.call(Service::ErrnoLocation, &[])? as u64, at);
            assert_eq!(g.word(at)?, 1000 + index);
            Ok(at)
        });
        // arg = key | event << 16 | value << 32: sets the value, waits for
        // the event if there is one, then returns.
        self.body(E_SET, |g, arg| {
            let (key, event, value) = (arg & 0xffff, (arg >> 16) & 0xffff, arg >> 32);
            assert_eq!(g.call(Service::KeySetValue, &[key, value])?, 0);
            if event != 0 {
                assert_eq!(g.call(Service::EventWait, &[event, INFINITE])?, 0);
            }
            Ok(0)
        });
        // A run that ends with a guest-memory failure (a checked fault).
        self.body(E_FAULT, |_, _| {
            Err(End::Fail(Error::Memory(MemoryError::OutOfBounds)))
        });
    }

    /// Admits and attaches a detached main thread with its own pool slot
    /// and runs `body` on a host thread.
    fn main(&mut self, body: impl FnOnce(&mut Guest) -> Result<u64, End> + Send + 'static) -> Main {
        self.main_with(false, body)
    }
    /// [`Self::main`], joinable or not.
    fn main_with(
        &mut self,
        joinable: bool,
        body: impl FnOnce(&mut Guest) -> Result<u64, End> + Send + 'static,
    ) -> Main {
        assert!(
            !self.started.load(Ordering::SeqCst),
            "admit every main before the driver starts"
        );
        let mut participant = self.coordinator.enter().unwrap();
        let (block, _) = self
            .pool
            .lock()
            .unwrap()
            .start_entry_by(&request(E_MAIN, 0), |at, bytes| {
                participant.write(at, bytes)
            })
            .unwrap();
        let errno = block.errno();
        let thread = self
            .dispatcher
            .attach(participant.id(), errno, joinable)
            .unwrap()
            .raw();
        let pool = self.pool.clone();
        let notifier = self.coordinator.notifier();
        let started = self.started.clone();
        let bodies = self.bodies.clone();
        let worker = thread::spawn(move || {
            while !started.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            let mut guest = Guest {
                participant,
                bodies,
            };
            let result = body(&mut guest);
            let result = guest.end(result);
            guest.participant.exit();
            pool.lock().unwrap().release(&block).unwrap();
            notifier.notify();
            result
        });
        Main {
            thread,
            errno,
            worker,
        }
    }

    /// Starts this epoch's created threads as `GuestThread::start_reserved`
    /// does: a reserved participant, and the slot's TLS block and entry
    /// frame written through one service call.
    fn start_threads(&mut self, sealed: &mut Sealed) -> Result<(), Error> {
        let Self {
            coordinator,
            dispatcher,
            pool,
            bodies,
            launches,
            errnos,
            ..
        } = self;
        dispatcher
            .start_threads(coordinator, sealed, |sealed, spawn| {
                let body = bodies
                    .get(&spawn.entry)
                    .cloned()
                    .ok_or(Error::MissingFunction)?;
                let participant = coordinator.reserve(sealed)?;
                let mut slots = pool.lock().unwrap();
                let built = coordinator.service(sealed, |access| {
                    slots.start_entry_by(&request(spawn.entry, spawn.arg), |at, bytes| {
                        access.write(at, bytes)
                    })
                });
                match built {
                    Ok((block, _)) => {
                        let started = Started {
                            participant: participant.id(),
                            errno: block.errno(),
                        };
                        errnos.insert(spawn.handle, block.errno().0);
                        launches.push(Launch {
                            participant,
                            block,
                            body,
                            bodies: bodies.clone(),
                            arg: spawn.arg,
                            tag: spawn.handle,
                        });
                        Ok(started)
                    }
                    Err(error) => {
                        participant.exit();
                        Err(error)
                    }
                }
            })
            .map(drop)
    }
    /// Gives every started thread its host thread (after `resume`).
    fn launch(&mut self) {
        for started in self.launches.drain(..) {
            self.workers.push(launch(
                started,
                self.pool.clone(),
                self.exits.0.clone(),
                self.coordinator.notifier(),
            ));
        }
    }
    /// Drops started threads that will never run: each participant exits
    /// and its slot is freed.
    fn discard(&mut self) {
        for started in self.launches.drain(..) {
            started.participant.exit();
            self.pool.lock().unwrap().release(&started.block).unwrap();
        }
    }

    /// One sealed epoch: expire, serve, start created threads, complete
    /// earlier waits, resume, then launch. A host failure aborts.
    fn epoch(&mut self) -> Result<(), Error> {
        let quiesced = self.coordinator.quiesce(LONG)?;
        let mut sealed = self.coordinator.seal(quiesced).map_err(|e| e.1)?;
        let now = now(self.dispatcher.clock()).unwrap();
        self.dispatcher.waits().expire(now);
        let calls: Vec<_> = sealed.calls().collect();
        let mut served = Ok(());
        for (id, call) in calls {
            served = served.and_then(|()| {
                self.dispatcher
                    .answer(&self.coordinator, &mut sealed, id, call)
            });
        }
        let served = served
            .and_then(|()| self.start_threads(&mut sealed))
            .and_then(|()| {
                self.dispatcher
                    .complete_ready(&self.coordinator, &mut sealed)
                    .map(drop)
                    .map_err(|e| e.1)
            });
        match served {
            Ok(()) => match self.coordinator.resume(sealed) {
                Ok(()) => {
                    self.launch();
                    Ok(())
                }
                Err((_, error)) => {
                    self.discard();
                    Err(error)
                }
            },
            Err(error) => {
                self.discard();
                self.coordinator.abort(sealed, error).map_err(|e| e.1)?;
                Err(error)
            }
        }
    }
    /// Hands every exit that arrived to the dispatcher. A failure there is
    /// a host failure: the driver aborts the session with it.
    fn take_exits(&mut self) -> Result<(), Error> {
        while let Ok((tag, result)) = self.exits.1.try_recv() {
            self.ended.push((tag, result));
            if let Err(error) = self.dispatcher.exited(tag, result) {
                let quiesced = self.coordinator.quiesce(LONG)?;
                let sealed = self.coordinator.seal(quiesced).map_err(|e| e.1)?;
                self.coordinator.abort(sealed, error).map_err(|e| e.1)?;
                return Err(error);
            }
        }
        Ok(())
    }
    /// Lets the admitted main bodies run (see `started`).
    fn start(&self) {
        self.started.store(true, Ordering::SeqCst);
    }
    /// The driver loop while `busy` holds, under a time limit.
    fn run_while(&mut self, mut busy: impl FnMut(&mut Self) -> bool) -> Result<(), Error> {
        self.start();
        let limit = Instant::now() + LONG;
        loop {
            self.take_exits()?;
            if !busy(self) {
                return Ok(());
            }
            assert!(Instant::now() < limit, "driver timed out");
            if self.dispatcher.has_ready() {
                self.epoch()?;
                continue;
            }
            match self
                .coordinator
                .wait_for_request(Duration::from_millis(2))?
            {
                Wakeup::Request => self.epoch()?,
                Wakeup::Notified | Wakeup::Timeout => {}
            }
        }
    }
    /// Runs until `main` has finished, then reports its end, with its
    /// real result, by handle.
    fn finish(&mut self, main: Main) -> Result<u64, End> {
        let finished = self.run_while(|_| !main.worker.is_finished());
        let result = main.worker.join().unwrap();
        if finished.is_ok() {
            let end = match &result {
                Ok(value) | Err(End::Exit(value)) => Ok(*value),
                Err(End::Fail(error)) => Err(*error),
            };
            self.dispatcher.exited(main.thread, end).unwrap();
        }
        result
    }
    /// Joins every host thread that ran a guest thread.
    fn join_workers(&mut self) {
        for worker in self.workers.drain(..) {
            worker.join().unwrap();
        }
    }
    /// Ends a session whose guests have all finished: no session failure,
    /// no thread left, every slot free, then closes and checks memory.
    fn close_clean(&mut self) {
        self.join_workers();
        self.take_exits().unwrap();
        assert_eq!(self.coordinator.failure(), None);
        assert_eq!(self.dispatcher.threads(), 0);
        assert_eq!(self.pool.lock().unwrap().running(), 0);
        let quiesced = self.coordinator.quiesce(LONG).unwrap();
        let sealed = self.coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
        self.coordinator.close(sealed).map_err(|e| e.1).unwrap();
        self.pool.lock().unwrap().close().unwrap();
        // Only the test's own DATA and ROM mappings are left.
        let stats = self.memory.stats().unwrap();
        assert_eq!((stats.backings, stats.mappings), (2, 2));
    }
    fn gate(&self) -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }
}

#[test]
fn create_and_join_return_values_through_returns_and_thread_exit() {
    let mut d = Driver::new(Limits::DEFAULT);
    let main = d.main(|g| {
        let me = g.call(Service::ThreadSelf, &[])? as u64;
        let ret = g.create(E_RET, 5, 0)?;
        let joinable = g.attrs(CREATE_JOINABLE, 0)?;
        let exit = g.create(E_EXIT, 7, joinable)?;
        let own = g.create(E_SELF, 0, 0)?;
        let handles = [ret, exit, own, me as i64];
        assert!(handles.iter().all(|&h| h > 0));
        for (i, a) in handles.iter().enumerate() {
            assert!(handles[i + 1..].iter().all(|b| a != b), "distinct handles");
        }
        assert_eq!(g.join(ret as u64, OUT)?, 0);
        assert_eq!(g.word(OUT)?, 16);
        assert_eq!(g.join(exit as u64, OUT + 8)?, 0);
        assert_eq!(
            g.word(OUT + 8)?,
            7 ^ MAGIC,
            "the exit value, not the return"
        );
        assert_eq!(g.join(own as u64, OUT + 16)?, 0);
        assert_eq!(
            g.word(OUT + 16)?,
            own as u64,
            "ThreadSelf is the created handle"
        );
        // A joined thread is released.
        assert_eq!(g.join(ret as u64, OUT)?, err(Errno::ESRCH));
        // Self, null, unknown and non-thread handles.
        assert_eq!(g.join(me, OUT)?, err(Errno::EDEADLK));
        assert_eq!(g.join(0, OUT)?, err(Errno::EINVAL), "NULL");
        assert_eq!(g.call(Service::ThreadDetach, &[0])?, err(Errno::EINVAL));
        assert_eq!(g.join(1 << 40, OUT)?, err(Errno::ESRCH));
        let event = g.event(RESET_MANUAL)?;
        assert_eq!(g.join(event, OUT)?, err(Errno::ESRCH));
        // Attribute records: unknown state, nonzero reserved word, a bad
        // pointer, an unknown entry; none leaves a thread behind.
        let bad = g.attrs(2, 0)?;
        assert_eq!(g.create(E_RET, 1, bad)?, err(Errno::EINVAL));
        let bad = g.attrs(CREATE_JOINABLE, 1)?;
        assert_eq!(g.create(E_RET, 1, bad)?, err(Errno::EINVAL));
        assert_eq!(g.create(E_RET, 1, HOLE)?, err(Errno::EFAULT));
        assert_eq!(g.create(0x6666_0000, 1, 0)?, err(Errno::EINVAL));
        // A read-only value destination faults before the join: the thread
        // stays joinable, and a null destination discards the value.
        let late = g.create(E_RET, 1, 0)?;
        assert_eq!(g.join(late as u64, ROM)?, err(Errno::EFAULT));
        assert_eq!(g.join(late as u64, 0)?, 0);
        assert_eq!(g.join(late as u64, 0)?, err(Errno::ESRCH));
        Ok(0)
    });
    d.finish(main).unwrap();
    // Four threads ran and every exit reached the dispatcher with a value.
    d.close_clean();
    assert_eq!(d.ended.len(), 4);
    assert!(d.ended.iter().all(|(_, result)| result.is_ok()));
}

#[test]
fn a_thread_exiting_while_another_joins_it_hands_over_its_value() {
    let mut d = Driver::new(Limits::DEFAULT);
    let gate = d.gate();
    let open = gate.clone();
    let main = d.main(move |g| {
        let event = g.event(RESET_MANUAL)?;
        let target = g.create(E_WAIT_EXIT, event, 0)? as u64;
        let joiner = g.create(E_JOIN, target, 0)? as u64;
        // Wait until the target waits on the event and the joiner joins it.
        g.wait_for(&open)?;
        assert_eq!(
            g.call(Service::ThreadDetach, &[target])?,
            err(Errno::EINVAL)
        );
        assert_eq!(g.join(target, OUT)?, err(Errno::EOPNOTSUPP), "one joiner");
        assert_eq!(g.call(Service::EventSignal, &[event])?, 0);
        assert_eq!(g.join(joiner, OUT)?, 0);
        assert_eq!(g.word(OUT)?, 0xabd);
        // The joiner's join released the target.
        assert_eq!(g.join(target, OUT)?, err(Errno::ESRCH));
        Ok(0)
    });
    d.run_while(|d| {
        if d.dispatcher.waits().waiting() >= 2 {
            gate.store(true, Ordering::SeqCst);
        }
        !gate.load(Ordering::SeqCst)
    })
    .unwrap();
    d.finish(main).unwrap();
    d.close_clean();
}

/// Joins a detached thread until its handle is gone: EINVAL while it
/// runs, then ESRCH; a successful join means its exit kept the object.
fn released(g: &mut Guest, thread: u64) -> Result<(), End> {
    loop {
        match g.join(thread, OUT)? {
            e if e == err(Errno::EINVAL) => {}
            e if e == err(Errno::ESRCH) => return Ok(()),
            other => panic!("a detached thread was joined: {other}"),
        }
    }
}

#[test]
fn detached_threads_release_their_objects() {
    // Main, one event and at most four threads fit; 32 detached threads
    // only fit if each one's object goes at its exit.
    let limits = Limits {
        objects: 6,
        waiters: 64,
    };
    let mut d = Driver::new(limits);
    let gate = d.gate();
    let open = gate.clone();
    let main = d.main(move |g| {
        let event = g.event(RESET_AUTO)?;
        let detached = g.attrs(CREATE_DETACHED, 0)?;
        for _ in 0..32 {
            let h = g.create(E_WAIT, event, detached)? as u64;
            assert!(h > 0);
            assert_eq!(g.join(h, OUT)?, err(Errno::EINVAL), "detached");
            assert_eq!(g.call(Service::ThreadDetach, &[h])?, err(Errno::EINVAL));
            assert_eq!(g.call(Service::EventSignal, &[event])?, 0);
            // Released at its exit: EINVAL (detached) while it runs, then
            // ESRCH. A join is the probe, since a detach would reap it.
            released(g, h)?;
        }
        // Detaching a running joinable thread releases it at its exit.
        let h = g.create(E_WAIT, event, 0)? as u64;
        assert_eq!(g.call(Service::ThreadDetach, &[h])?, 0);
        assert_eq!(g.call(Service::ThreadDetach, &[h])?, err(Errno::EINVAL));
        assert_eq!(g.call(Service::EventSignal, &[event])?, 0);
        released(g, h)?;
        // Detaching an exited, unjoined thread releases it at once.
        let h = g.create(E_RET, 0, 0)? as u64;
        g.wait_for(&open)?;
        assert_eq!(g.call(Service::ThreadDetach, &[h])?, 0);
        assert_eq!(g.call(Service::ThreadDetach, &[h])?, err(Errno::ESRCH));
        assert_eq!(g.join(h, OUT)?, err(Errno::ESRCH));
        assert_eq!(g.call(Service::ThreadDetach, &[0])?, err(Errno::EINVAL));
        // Room for more objects again.
        assert!(g.event(RESET_MANUAL)? > 0);
        Ok(0)
    });
    // The exited joinable thread is the 34th: open the gate once its exit
    // reached the dispatcher (only main is live then).
    d.run_while(|d| {
        if d.ended.len() == 34 && d.dispatcher.threads() == 1 {
            gate.store(true, Ordering::SeqCst);
        }
        !gate.load(Ordering::SeqCst)
    })
    .unwrap();
    d.finish(main).unwrap();
    d.close_clean();
}

#[test]
fn sixty_three_threads_run_at_once_then_every_slot_is_reused() {
    let mut d = Driver::new(Limits::DEFAULT);
    let main = d.main(|g| {
        for round in 0..2 {
            let event = g.event(RESET_MANUAL)?;
            let mut handles = Vec::new();
            // Main and 63 threads are the 64 participants.
            for _ in 0..63 {
                let h = g.create(E_WAIT, event, 0)?;
                assert!(h > 0, "round {round}: {h}");
                handles.push(h as u64);
            }
            assert_eq!(g.create(E_WAIT, event, 0)?, err(Errno::EAGAIN));
            assert_eq!(g.call(Service::EventSignal, &[event])?, 0);
            for (i, &h) in handles.iter().enumerate() {
                assert_eq!(g.join(h, OUT + 8 * i as u64)?, 0);
                assert_eq!(g.word(OUT + 8 * i as u64)?, h);
            }
            assert_eq!(g.call(Service::EventClose, &[event])?, 0);
        }
        Ok(0)
    });
    d.finish(main).unwrap();
    // 126 threads started; the errno words show the 63 slots reused.
    assert_eq!(d.ended.len(), 126);
    let words: std::collections::BTreeSet<_> = d.errnos.values().collect();
    assert_eq!(words.len(), 63);
    d.close_clean();
}

#[test]
fn key_values_are_per_thread_and_keys_follow_libthr_limits() {
    let mut d = Driver::new(Limits::DEFAULT);
    let gate = d.gate();
    let open = gate.clone();
    let main = d.main(move |g| {
        let key = g.call(Service::KeyCreate, &[0])? as u64;
        assert_eq!(key, 1, "keys start at 1");
        assert_eq!(g.call(Service::KeySetValue, &[key, 0x1111])?, 0);
        let event = g.event(RESET_MANUAL)?;
        let mut handles = Vec::new();
        for i in 0..8u64 {
            handles.push(g.create(E_KEYS, key | i << 16 | event << 32, 0)? as u64);
        }
        g.wait_for(&open)?;
        assert_eq!(g.call(Service::EventSignal, &[event])?, 0);
        for (i, &h) in handles.iter().enumerate() {
            assert_eq!(g.join(h, OUT)?, 0);
            assert_eq!(g.word(OUT)?, 0x100 + i as u64);
        }
        assert_eq!(g.call(Service::KeyGetValue, &[key])?, 0x1111);
        // KEYS_MAX keys in all, then EAGAIN.
        for expected in 2..=KEYS_MAX as i64 {
            assert_eq!(g.call(Service::KeyCreate, &[0])?, expected);
        }
        assert_eq!(g.call(Service::KeyCreate, &[0])?, err(Errno::EAGAIN));
        // Delete semantics: EINVAL twice, no value, no set, and the next
        // create reuses the index without the old value.
        assert_eq!(g.call(Service::KeyDelete, &[key])?, 0);
        assert_eq!(g.call(Service::KeyDelete, &[key])?, err(Errno::EINVAL));
        assert_eq!(g.call(Service::KeyGetValue, &[key])?, 0);
        assert_eq!(g.call(Service::KeySetValue, &[key, 1])?, err(Errno::EINVAL));
        assert_eq!(g.call(Service::KeyCreate, &[0])?, key as i64);
        assert_eq!(g.call(Service::KeyGetValue, &[key])?, 0);
        // Out-of-range keys; a key is an `int`, so bits above 32 are
        // ignored.
        for bad in [0, u64::MAX, KEYS_MAX as u64 + 1, 1 << 31] {
            assert_eq!(g.call(Service::KeyDelete, &[bad])?, err(Errno::EINVAL));
            assert_eq!(g.call(Service::KeyGetValue, &[bad])?, 0);
        }
        assert_eq!(g.call(Service::KeyDelete, &[1 << 32 | key])?, 0);
        assert_eq!(g.call(Service::KeyDelete, &[key])?, err(Errno::EINVAL));
        Ok(0)
    });
    d.run_while(|d| {
        if d.dispatcher.waits().waiting() == 8 {
            gate.store(true, Ordering::SeqCst);
        }
        !gate.load(Ordering::SeqCst)
    })
    .unwrap();
    d.finish(main).unwrap();
    d.close_clean();
}

#[test]
fn exits_that_need_no_destructor_call_are_clean() {
    // Exits that need no destructor call are clean.
    let mut d = Driver::new(Limits::DEFAULT);
    let gate = d.gate();
    let open = gate.clone();
    let main = d.main(move |g| {
        let plain = g.call(Service::KeyCreate, &[0])? as u64;
        let destroyed = g.call(Service::KeyCreate, &[0xd0d0])? as u64;
        for arg in [plain | 5 << 32, destroyed] {
            let h = g.create(E_SET, arg, 0)? as u64;
            assert_eq!(g.join(h, 0)?, 0);
        }
        // A value set under a key deleted before the thread exits: POSIX
        // runs no destructor for it.
        let event = g.event(RESET_MANUAL)?;
        let h = g.create(E_SET, destroyed | event << 16 | 9 << 32, 0)? as u64;
        g.wait_for(&open)?;
        assert_eq!(g.call(Service::KeyDelete, &[destroyed])?, 0);
        assert_eq!(g.call(Service::EventSignal, &[event])?, 0);
        assert_eq!(g.join(h, 0)?, 0);
        Ok(0)
    });
    // Open once the third thread waits (main and it are the live threads,
    // and the first two have exited): its value is set.
    d.run_while(|d| {
        if d.ended.len() == 2 && d.dispatcher.threads() == 2 && d.dispatcher.waits().waiting() == 1
        {
            gate.store(true, Ordering::SeqCst);
        }
        !gate.load(Ordering::SeqCst)
    })
    .unwrap();
    d.finish(main).unwrap();
    d.close_clean();
}

/// Destructor bodies: each logs `(entry, value, its key's value as it sees
/// it)`; D2 sets its key again while the value is below 0x24, D3 always
/// does, and D4 calls `ThreadExit`. Keys 1 to 4 have D1 to D4.
const E_D1: u64 = 0x5000_1100;
const E_D2: u64 = 0x5000_1200;
const E_D3: u64 = 0x5000_1300;
const E_D4: u64 = 0x5000_1400;
/// arg 0/1: sets key 2 then key 1, then returns 0x55 / calls ThreadExit
/// with 0x77; arg 3/4: sets that key only, then returns 0x55.
const E_SETS: u64 = 0x5000_1500;
type Log = Arc<Mutex<Vec<(u64, u64, i64)>>>;

fn destructors(d: &mut Driver) -> Log {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    for (key, entry) in [E_D1, E_D2, E_D3, E_D4].into_iter().enumerate() {
        let key = key as u64 + 1;
        let log = log.clone();
        d.body(entry, move |g, value| {
            let seen = g.call(Service::KeyGetValue, &[key])?;
            log.lock().unwrap().push((entry, value, seen));
            let again = match entry {
                E_D2 => value < 0x24,
                E_D3 => true,
                _ => false,
            };
            if again {
                assert_eq!(g.call(Service::KeySetValue, &[key, value + 1])?, 0);
            }
            if entry == E_D4 {
                g.call(Service::ThreadExit, &[0xdead])?;
            }
            Ok(0)
        });
    }
    d.body(E_SETS, |g, arg| {
        if arg >= 3 {
            assert_eq!(g.call(Service::KeySetValue, &[arg, 0x30])?, 0);
            return Ok(0x55);
        }
        assert_eq!(g.call(Service::KeySetValue, &[2, 0x22])?, 0);
        assert_eq!(g.call(Service::KeySetValue, &[1, 0x11])?, 0);
        if arg == 1 {
            g.call(Service::ThreadExit, &[0x77])?;
        }
        Ok(0x55)
    });
    log
}

/// Creates keys 1 to 4 with D1 to D4, then runs `E_SETS` with `arg` and
/// joins it: its value.
fn run_sets(g: &mut Guest, arg: u64) -> Result<u64, End> {
    for (key, entry) in [E_D1, E_D2, E_D3, E_D4].into_iter().enumerate() {
        assert_eq!(g.call(Service::KeyCreate, &[entry])?, key as i64 + 1);
    }
    let h = g.create(E_SETS, arg, 0)? as u64;
    assert_eq!(g.join(h, OUT)?, 0);
    g.word(OUT)
}

#[test]
fn key_destructors_run_as_callbacks_on_the_exiting_thread() {
    // A return and a ThreadExit both run the destructors on the exiting
    // thread, in key order (key 1 before key 2, although set after it),
    // each value cleared before its call; D2 sets its key again twice, so
    // it runs in passes 1 to 3; then the joiner gets the exit value.
    for (arg, value) in [(0, 0x55), (1, 0x77)] {
        let mut d = Driver::new(Limits::DEFAULT);
        let log = destructors(&mut d);
        let main = d.main(move |g| run_sets(g, arg));
        assert_eq!(d.finish(main).unwrap(), value);
        d.close_clean();
        assert_eq!(
            *log.lock().unwrap(),
            [
                (E_D1, 0x11, 0),
                (E_D2, 0x22, 0),
                (E_D2, 0x23, 0),
                (E_D2, 0x24, 0)
            ]
        );
    }
    // A destructor that always sets its key again runs once per pass, four
    // times; the value left after the last pass is dropped.
    let mut d = Driver::new(Limits::DEFAULT);
    let log = destructors(&mut d);
    let main = d.main(|g| run_sets(g, 3));
    assert_eq!(d.finish(main).unwrap(), 0x55);
    d.close_clean();
    let calls: Vec<_> = (0x30..0x34).map(|v| (E_D3, v, 0)).collect();
    assert_eq!(*log.lock().unwrap(), calls);
    // `pthread_exit` inside a destructor: libthr panics, so the session
    // ends with ExitInDestructor.
    let mut d = Driver::new(Limits::DEFAULT);
    let log = destructors(&mut d);
    let main = d.main(|g| run_sets(g, 4));
    let ran = d.run_while(|_| !main.worker.is_finished());
    assert_eq!(ran, Err(Error::ExitInDestructor));
    assert_eq!(d.coordinator.failure(), Some(Error::ExitInDestructor));
    assert_eq!(*log.lock().unwrap(), [(E_D4, 0x30, 0)]);
    assert!(matches!(
        main.worker.join().unwrap(),
        Err(End::Fail(Error::Closed))
    ));
    d.join_workers();
}

/// FreeBSD: the main thread's return is process exit (`exit`), which runs
/// no key destructors; only its `pthread_exit` runs them.
#[test]
fn the_main_threads_return_runs_no_destructors_but_its_thread_exit_does() {
    for (exit, expected) in [(false, Ok(0x66)), (true, Err(0x67))] {
        let mut d = Driver::new(Limits::DEFAULT);
        let log = destructors(&mut d);
        let main = d.main(move |g| {
            assert_eq!(g.call(Service::KeyCreate, &[E_D1])?, 1);
            assert_eq!(g.call(Service::KeySetValue, &[1, 0x11])?, 0);
            if exit {
                g.call(Service::ThreadExit, &[0x67])?;
            }
            Ok(0x66)
        });
        let ended = match d.finish(main) {
            Ok(value) => Ok(value),
            Err(End::Exit(value)) => Err(value),
            Err(End::Fail(error)) => panic!("{error:?}"),
        };
        assert_eq!(ended, expected);
        d.close_clean();
        let calls = if exit { vec![(E_D1, 0x11, 0)] } else { vec![] };
        assert_eq!(*log.lock().unwrap(), calls);
    }
}

#[test]
fn each_thread_has_its_own_errno_word() {
    let mut d = Driver::new(Limits::DEFAULT);
    let gate = d.gate();
    let open = gate.clone();
    let main = d.main(move |g| {
        let own = g.call(Service::ErrnoLocation, &[])? as u64;
        g.put(own, 77)?;
        let mut words = Vec::new();
        for round in 0..2u64 {
            let event = g.event(RESET_MANUAL)?;
            let mut handles = Vec::new();
            for i in 0..8u64 {
                handles.push(g.create(E_ERRNO, i | event << 32, 0)? as u64);
            }
            if round == 0 {
                g.wait_for(&open)?;
            }
            assert_eq!(g.call(Service::EventSignal, &[event])?, 0);
            for &h in &handles {
                assert_eq!(g.join(h, OUT)?, 0);
                words.push(g.word(OUT)?);
            }
        }
        assert_eq!(g.word(own)?, 77, "main's errno word is its own");
        Ok(words.into_iter().fold(0, |a, w| a ^ w))
    });
    d.run_while(|d| {
        if d.dispatcher.waits().waiting() == 8 {
            gate.store(true, Ordering::SeqCst);
        }
        !gate.load(Ordering::SeqCst)
    })
    .unwrap();
    let main_errno = main.errno.0;
    d.finish(main).unwrap();
    // Every word is its thread's slot word, never main's; 8 threads at once
    // used 8 distinct words, reused (and zeroed, checked by each body) in
    // the second round.
    let words: std::collections::BTreeSet<_> = d.errnos.values().copied().collect();
    assert_eq!(words.len(), 8);
    assert!(!words.contains(&main_errno));
    d.close_clean();
}

/// Threads blocked in joins (and on an event) at cancellation or close.
fn end_with_joins_blocked(close: bool) {
    let mut d = Driver::new(Limits::DEFAULT);
    let main = d.main(|g| {
        let event = g.event(RESET_MANUAL)?;
        let a = g.create(E_WAIT, event, 0)? as u64;
        let b = g.create(E_WAIT, event, 0)? as u64;
        g.create(E_JOIN, a, 0)?;
        g.create(E_JOIN, b, 0)?;
        // Main joins a third waiter: three joins, three event waits.
        let c = g.create(E_WAIT, event, 0)? as u64;
        g.join(c, OUT)?;
        Ok(0)
    });
    d.run_while(|d| d.dispatcher.waits().waiting() < 6).unwrap();
    assert_eq!(d.dispatcher.threads(), 6);
    let tokens = if close {
        let quiesced = d.coordinator.quiesce(LONG).unwrap();
        let sealed = d.coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
        d.coordinator.close(sealed).map_err(|e| e.1).unwrap();
        d.dispatcher.drain().unwrap().len()
    } else {
        d.coordinator.cancel();
        d.dispatcher.drain().unwrap().len()
    };
    assert_eq!(tokens, 6);
    let expected = if close {
        Error::Closed
    } else {
        Error::Cancelled
    };
    assert!(matches!(main.worker.join().unwrap(), Err(End::Fail(e)) if e == expected));
    d.join_workers();
    d.take_exits().unwrap();
    // Every thread ended with the session's error, no value was invented
    // and the session did not fail.
    assert_eq!(d.ended.len(), 5);
    assert!(d.ended.iter().all(|(_, result)| *result == Err(expected)));
    assert_eq!(d.coordinator.failure(), None);
    assert_eq!(d.pool.lock().unwrap().running(), 0);
    d.dispatcher.exited(main.thread, Err(expected)).unwrap();
    assert_eq!(d.dispatcher.threads(), 0);
    if !close {
        let quiesced = d.coordinator.quiesce(LONG).unwrap();
        let sealed = d.coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
        d.coordinator.close(sealed).map_err(|e| e.1).unwrap();
    }
    d.pool.lock().unwrap().close().unwrap();
}

#[test]
fn cancel_before_start_drains_pending_creates_without_launching_threads() {
    let mut d = Driver::new(Limits::DEFAULT);
    let main = d.main(|g| g.create(E_RET, 9, 0).map(|h| h as u64));
    d.start();
    while !d.coordinator.wait_for_request(LONG).unwrap().is_request() {}
    let quiesced = d.coordinator.quiesce(LONG).unwrap();
    let mut sealed = d.coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
    let (id, request) = sealed.requests().next().unwrap();
    d.dispatcher
        .answer(
            &d.coordinator,
            &mut sealed,
            id,
            crate::coordinator::Call::Import(request),
        )
        .unwrap();
    assert!(d.dispatcher.has_spawns());
    assert_eq!(d.dispatcher.threads(), 1);
    assert_eq!(d.pool.lock().unwrap().running(), 1);
    let memory_before = d.memory.stats().unwrap();

    d.coordinator.cancel();
    let mut called = false;
    assert_eq!(
        d.dispatcher
            .start_threads(&d.coordinator, &mut sealed, |_, _| {
                called = true;
                Err(Error::Limit)
            }),
        Err(Error::Cancelled)
    );
    assert!(!called);
    assert!(d.dispatcher.has_spawns());
    assert!(d.dispatcher.drain().unwrap().is_empty());
    assert!(!d.dispatcher.has_spawns());
    assert!(d.launches.is_empty());
    assert!(d.workers.is_empty());
    assert!(d.errnos.is_empty());
    assert_eq!(d.memory.stats().unwrap(), memory_before);
    assert!(matches!(
        main.worker.join().unwrap(),
        Err(End::Fail(Error::Cancelled))
    ));
    d.dispatcher
        .exited(main.thread, Err(Error::Cancelled))
        .unwrap();
    assert_eq!(d.dispatcher.threads(), 0);
    assert_eq!(d.pool.lock().unwrap().running(), 0);
    assert_eq!(d.coordinator.failure(), None);
    d.coordinator.close(sealed).map_err(|e| e.1).unwrap();
    d.pool.lock().unwrap().close().unwrap();
    let memory = d.memory.clone();
    let readers = d.dispatcher.live_readers();
    drop(d);
    assert_eq!(readers(), 0);
    let stats = memory.stats().unwrap();
    // The test's own DATA/ROM remain; every pool mapping/backing is gone.
    assert_eq!((stats.backings, stats.mappings), (2, 2));
    assert_eq!(
        (
            stats.pending_allocations,
            stats.pending_mappings,
            stats.pending_publications
        ),
        (0, 0, 0)
    );
}

#[test]
fn cancel_wakes_threads_blocked_in_join() {
    end_with_joins_blocked(false);
}

#[test]
fn close_wakes_threads_blocked_in_join() {
    end_with_joins_blocked(true);
}

#[test]
fn a_thread_ended_by_a_fault_ends_the_process() {
    let mut d = Driver::new(Limits::DEFAULT);
    let main = d.main(|g| {
        let h = g.create(E_FAULT, 0, 0)? as u64;
        g.join(h, OUT)?;
        Ok(0)
    });
    let ran = d.run_while(|_| !main.worker.is_finished());
    let fault = Error::Memory(MemoryError::OutOfBounds);
    assert_eq!(ran, Err(fault));
    assert_eq!(d.coordinator.failure(), Some(fault));
    assert!(matches!(
        main.worker.join().unwrap(),
        Err(End::Fail(Error::Closed))
    ));
    d.join_workers();
}

#[test]
fn start_threads_rejects_foreign_sessions_without_pending_creates() {
    let mut d = Driver::new(Limits::DEFAULT);
    let foreign = Driver::new(Limits::DEFAULT);
    let quiesced = foreign.coordinator.quiesce(LONG).unwrap();
    let mut sealed = foreign.coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
    let mut called = false;
    assert_eq!(
        d.dispatcher
            .start_threads(&foreign.coordinator, &mut sealed, |_, _| {
                called = true;
                Err(Error::Limit)
            }),
        Err(Error::StaleCapability)
    );
    assert!(!called);
    assert!(!d.dispatcher.has_spawns());
    assert_eq!(d.dispatcher.threads(), 0);
    foreign.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
}

#[test]
fn a_create_is_answered_only_by_start_threads() {
    let mut d = Driver::new(Limits::DEFAULT);
    let main = d.main(|g| g.create(E_RET, 0, 0).map(|h| h as u64));
    d.start();
    while !d.coordinator.wait_for_request(LONG).unwrap().is_request() {}
    let quiesced = d.coordinator.quiesce(LONG).unwrap();
    let mut sealed = d.coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
    let (id, call) = sealed.calls().next().unwrap();
    d.dispatcher
        .answer(&d.coordinator, &mut sealed, id, call)
        .unwrap();
    assert!(d.dispatcher.has_spawns());
    // A foreign session must neither invoke a write-capable start nor
    // consume this owner's pending create, even with its own valid seal.
    let foreign = Driver::new(Limits::DEFAULT);
    let quiesced = foreign.coordinator.quiesce(LONG).unwrap();
    let mut foreign_seal = foreign.coordinator.seal(quiesced).map_err(|e| e.1).unwrap();
    let mut called = false;
    let live = d.dispatcher.threads();
    assert_eq!(
        d.dispatcher
            .start_threads(&foreign.coordinator, &mut foreign_seal, |_, _| {
                called = true;
                Err(Error::Limit)
            }),
        Err(Error::StaleCapability)
    );
    assert!(!called);
    assert!(d.dispatcher.has_spawns());
    assert_eq!(d.dispatcher.threads(), live);
    // The right coordinator with another epoch's seal also rejects before
    // handing any capability to the callback.
    assert_eq!(
        d.dispatcher
            .start_threads(&d.coordinator, &mut foreign_seal, |_, _| {
                called = true;
                Err(Error::Limit)
            }),
        Err(Error::StaleCapability)
    );
    assert!(!called);
    assert!(d.dispatcher.has_spawns());
    foreign
        .coordinator
        .resume(foreign_seal)
        .map_err(|e| e.1)
        .unwrap();
    // Without `start_threads` the creator is unanswered.
    let (mut sealed, error) = d.coordinator.resume(sealed).unwrap_err();
    assert_eq!(error, Error::OutOfOrder);
    d.start_threads(&mut sealed).unwrap();
    assert!(!d.dispatcher.has_spawns());
    d.coordinator.resume(sealed).map_err(|e| e.1).unwrap();
    d.launch();
    let handle = d.finish(main).unwrap();
    assert!(handle > 0);
    // Joined by nobody: the exited joinable thread waits to be reaped.
    d.join_workers();
    d.take_exits().unwrap();
    assert_eq!(d.ended, [(handle, Ok(1))]);
    assert_eq!(
        d.dispatcher.waits().kind(Handle::from_raw(handle).unwrap()),
        Some(Kind::Thread)
    );
    assert_eq!(d.dispatcher.threads(), 0);
}

// Pure lifecycle tests over a plain wait table.

#[test]
fn attach_adopt_exit_and_detach_keep_slots_and_records_consistent() {
    let mut waits: Waits<u32> = Waits::new(Limits::DEFAULT);
    let mut threads = Threads::new();
    let slot = |i| ParticipantId::for_test(i);
    let a = threads
        .attach(&mut waits, slot(0), GuestVa(0x80), true, false)
        .unwrap();
    assert_eq!(
        threads.attach(&mut waits, slot(0), GuestVa(0x80), true, false),
        Err(WaitError::Busy)
    );
    assert_eq!(threads.caller(slot(0)), Ok(a));
    assert_eq!(threads.caller(slot(1)), Err(Error::Host));
    assert_eq!(threads.errno(slot(0)), Ok(0x80));
    // A started thread adopted on a slot whose old thread's exit has not
    // arrived yet: the slot moves, and the old exit still finds its thread.
    let b = waits.thread().unwrap();
    threads.adopt(b, slot(0), GuestVa(0x88), true);
    assert_eq!(threads.caller(slot(0)), Ok(b));
    assert_eq!(threads.errno(slot(0)), Ok(0x88));
    assert_eq!(threads.exited(&mut waits, a.raw(), Ok(5)), Ok(0));
    assert_eq!(
        threads.caller(slot(0)),
        Ok(b),
        "the old exit leaves the new binding"
    );
    // Exited and joinable: still a thread until reaped by a detach.
    assert_eq!(waits.kind(a), Some(Kind::Thread));
    assert_eq!(threads.detach(&mut waits, a.raw()), Ok(0));
    assert_eq!(waits.kind(a), None);
    assert_eq!(threads.detach(&mut waits, a.raw()), Err(Errno::ESRCH));
    // An unknown tag is a driver bug; a cancelled thread is forgotten.
    assert_eq!(threads.exited(&mut waits, 999, Ok(0)), Err(Error::Host));
    assert_eq!(
        threads.exited(&mut waits, b.raw(), Err(Error::Cancelled)),
        Ok(0)
    );
    assert_eq!(threads.caller(slot(0)), Err(Error::Host));
    assert_eq!(threads.live(), 0);
    // A guest fault is returned for the driver to abort with.
    let c = threads
        .attach(&mut waits, slot(2), GuestVa(0x90), false, false)
        .unwrap();
    let fault = Error::Memory(MemoryError::Permission);
    assert_eq!(threads.exited(&mut waits, c.raw(), Err(fault)), Err(fault));
}

#[test]
fn a_refused_key_destructor_changes_nothing() {
    let mut waits: Waits<u32> = Waits::new(Limits::DEFAULT);
    let mut threads = Threads::new();
    let slot = ParticipantId::for_test(3);
    let thread = threads
        .attach(&mut waits, slot, GuestVa(0x80), true, false)
        .unwrap();
    let key = threads.keys.create(0xd0).unwrap();
    assert_eq!(threads.set(slot, key, 9), Ok(Ok(0)));
    assert_eq!(
        threads.exited(&mut waits, thread.raw(), Ok(1)),
        Err(Error::KeyDestructor(0xd0))
    );
    // Still live, bound, holding its value, and not exited in the table.
    assert_eq!(threads.live(), 1);
    assert_eq!(threads.caller(slot), Ok(thread));
    assert_eq!(threads.get(slot, key), Ok(9));
    assert_eq!(waits.close(thread), Err(WaitError::Busy));
    // With the value cleared, the same exit goes through.
    assert_eq!(threads.set(slot, key, 0), Ok(Ok(0)));
    assert_eq!(threads.exited(&mut waits, thread.raw(), Ok(1)), Ok(0));
    assert_eq!(threads.live(), 0);
}

/// Review finding 1: an exit is keyed by handle. Main 1 ends and its slot
/// runs a newly created thread before main 1's end reaches the driver; that
/// end must finish main 1 (whose joiner gets its value), not the new thread.
#[test]
fn an_exit_reported_after_its_slot_was_reused_ends_the_right_thread() {
    let mut d = Driver::new(Limits::DEFAULT);
    // Main 1 ends at once, but only after main 2 is admitted too (the
    // driver starts main bodies when it first runs).
    let first = d.main_with(true, |_| Ok(7));
    let one = first.thread;
    let (started, ended) = (d.gate(), d.gate());
    let (s, e) = (started.clone(), ended.clone());
    let second = d.main(move |g| {
        g.wait_for(&s)?;
        let created = g.create(E_SELF, 0, 0)? as u64;
        g.wait_for(&e)?;
        assert_eq!(g.join(one, OUT)?, 0);
        assert_eq!(g.word(OUT)?, 7, "main 1's own value");
        assert_eq!(g.join(created, OUT)?, 0);
        assert_eq!(g.word(OUT)?, created);
        Ok(0)
    });
    d.run_while(|_| !first.worker.is_finished()).unwrap();
    started.store(true, Ordering::SeqCst);
    d.run_while(|d| d.errnos.is_empty()).unwrap();
    // The created thread runs on main 1's slot (its errno word).
    assert_eq!(d.errnos.values().next(), Some(&first.errno.0));
    let result = outcome(first.worker.join().unwrap());
    assert_eq!(result, Ok(7));
    d.dispatcher.exited(one, result).unwrap();
    ended.store(true, Ordering::SeqCst);
    d.finish(second).unwrap();
    d.close_clean();
}

/// The contract the test above relied on by timing (a CI failure): a slot
/// whose thread ended but whose end is not reported yet cannot take a new
/// main thread (`attach` is `Busy`); once the end is reported it can.
#[test]
fn attach_waits_for_the_previous_end_on_its_slot_to_be_reported() {
    let mut d = Driver::new(Limits::DEFAULT);
    let first = d.main(|_| Ok(7));
    d.run_while(|_| !first.worker.is_finished()).unwrap();
    assert_eq!(outcome(first.worker.join().unwrap()), Ok(7));
    // The same slot again, main 1's end still due.
    let participant = d.coordinator.enter().unwrap();
    assert_eq!(participant.id().index(), 0);
    let (id, errno) = (participant.id(), first.errno);
    let attach = |d: &mut Driver| d.dispatcher.attach(id, errno, false);
    assert_eq!(attach(&mut d), Err(WaitError::Busy));
    d.dispatcher.exited(first.thread, Ok(7)).unwrap();
    let second = attach(&mut d).unwrap();
    assert_ne!(second.raw(), first.thread);
    d.dispatcher.exited(second.raw(), Ok(0)).unwrap();
    participant.exit();
    d.close_clean();
}

/// Review finding 2: a handle guessed while its create is still pending
/// in the same epoch is ESRCH, and a failed start leaves no object and
/// invents no value. Every epoch holds one call of each main (quiescence
/// waits for every running participant), and main 1 is served first: its
/// first create meets main 2's join, its second create main 2's detach.
#[test]
fn a_guessed_handle_of_an_unstarted_thread_is_esrch() {
    let mut d = Driver::new(Limits::DEFAULT);
    let creator = d.main(|g| {
        let first = g.create(0x6666_0000, 1, 0)?;
        assert_eq!(g.create(0x6666_0000, 1, 0)?, first);
        Ok(first as u64)
    });
    // Objects are numbered in order: main 1, main 2, then the creates'.
    let guess = creator.thread + 2;
    let joiner = d.main(move |g| {
        let joined = g.join(guess, OUT)?;
        let detached = g.call(Service::ThreadDetach, &[guess + 1])?;
        Ok((joined as u64) << 32 | detached as u32 as u64)
    });
    assert_eq!(joiner.thread + 1, guess);
    assert_eq!(d.finish(creator).unwrap(), err(Errno::EINVAL) as u64);
    let both = d.finish(joiner).unwrap();
    assert_eq!(both >> 32, err(Errno::ESRCH) as u32 as u64);
    assert_eq!(both as u32, err(Errno::ESRCH) as u32);
    for handle in [guess, guess + 1] {
        let handle = Handle::from_raw(handle).unwrap();
        assert_eq!(d.dispatcher.waits().kind(handle), None);
    }
    d.close_clean();
}

/// Review finding 3: failed creates release their objects. Ten failures
/// under a three-object cap, then a thread and an event still fit.
#[test]
fn failed_creates_leave_no_object_behind() {
    let limits = Limits {
        objects: 3,
        waiters: 64,
    };
    let mut d = Driver::new(limits);
    let main = d.main(|g| {
        for _ in 0..10 {
            assert_eq!(g.create(0x6666_0000, 1, 0)?, err(Errno::EINVAL));
        }
        let h = g.create(E_RET, 2, 0)? as u64;
        assert!(g.event(RESET_MANUAL)? > 0);
        assert_eq!(g.join(h, OUT)?, 0);
        assert_eq!(g.word(OUT)?, 7);
        Ok(0)
    });
    d.finish(main).unwrap();
    d.close_clean();
}

/// Without an owning Machine there is no code admission, so every teardown
/// hook registration is refused and the guest is never answered.
#[test]
fn teardown_hook_registrations_need_a_machine() {
    for service in [
        Service::ThreadExitHookSet,
        Service::ModuleCleanupQueryHookSet,
        Service::ModuleCleanupNoticeHookSet,
    ] {
        let mut d = Driver::new(Limits::DEFAULT);
        let main = d.main(move |g| {
            g.call(service, &[E_RET])?;
            panic!("{service:?} must not answer without a Machine");
        });
        assert_eq!(
            d.run_while(|_| !main.worker.is_finished()),
            Err(Error::UnsupportedProfile)
        );
        assert_eq!(d.coordinator.failure(), Some(Error::UnsupportedProfile));
        assert!(matches!(
            main.worker.join().unwrap(),
            Err(End::Fail(Error::Closed))
        ));
        d.join_workers();
    }
}

#[test]
fn static_tls_plain_attachment_has_no_resolver_authority() {
    let mut d = Driver::new(Limits::DEFAULT);
    let main = d.main(|g| {
        g.put(DATA, 1)?;
        g.put(DATA + 8, 0)?;
        g.call(Service::StaticTlsGetAddr, &[DATA])?;
        panic!("a plain attached participant must not acquire TLS authority");
    });
    assert_eq!(
        d.run_while(|_| !main.worker.is_finished()),
        Err(Error::UnsupportedProfile)
    );
    assert_eq!(d.coordinator.failure(), Some(Error::UnsupportedProfile));
    assert!(matches!(
        main.worker.join().unwrap(),
        Err(End::Fail(Error::Closed))
    ));
    d.join_workers();
}

#[test]
fn static_tls_binding_rejects_foreign_coordinator_at_same_slot() {
    let mut owner = Driver::new(Limits::DEFAULT);
    let other = Driver::new(Limits::DEFAULT);
    let foreign =
        crate::thread::GuestThread::start(&other.coordinator, &other.pool, &request(E_MAIN, 0), 0)
            .unwrap();
    // Two independent fresh coordinators issue their first participant slot.
    assert_eq!(foreign.id().index(), 0);
    let main = owner.main(|g| {
        g.put(DATA, 1)?;
        g.put(DATA + 8, 0)?;
        Ok(g.call(Service::StaticTlsGetAddr, &[DATA])? as u64)
    });
    let binding = owner.dispatcher.bind_tls(&foreign);
    let result = owner.run_while(|_| !main.worker.is_finished());
    let guest = main.worker.join().unwrap();
    owner.join_workers();
    drop(foreign);
    assert_eq!(binding, Err(Error::StaleCapability));
    assert_eq!(result, Err(Error::UnsupportedProfile));
    assert!(matches!(guest, Err(End::Fail(Error::Closed))));
}

#[test]
fn static_tls_authority_is_issued_by_coordinator_even_for_same_memory() {
    let owner = Driver::new(Limits::DEFAULT);
    let sealed = owner
        .coordinator
        .seal(owner.coordinator.quiesce(LONG).unwrap())
        .map_err(|(_, e)| e)
        .unwrap();
    let other = Coordinator::start(
        ModelPort::new(owner.memory.clone()),
        AddressMode::CheckedTranslated,
    )
    .unwrap();
    let foreign =
        crate::thread::GuestThread::start(&other, &owner.pool, &request(E_MAIN, 0), 0).unwrap();
    assert!(matches!(
        foreign.tls_resolver(&owner.coordinator.notifier()),
        Err(Error::StaleCapability)
    ));
    assert!(foreign.tls_resolver(&other.notifier()).is_ok());
    drop(foreign);
    let other_seal = other
        .seal(other.quiesce(LONG).unwrap())
        .map_err(|(_, e)| e)
        .unwrap();
    other.close(other_seal).map_err(|(_, e)| e).unwrap();
    owner.coordinator.close(sealed).map_err(|(_, e)| e).unwrap();
}

#[test]
fn static_tls_late_exit_preserves_reused_slot_owner_and_never_reattaches_old_token() {
    let driver = Driver::new(Limits::DEFAULT);
    let owner = driver.coordinator.notifier();
    let mut threads = Threads::new();
    let mut waits = Waits::<()>::new(Limits::DEFAULT);
    let old = crate::thread::GuestThread::start(
        &driver.coordinator,
        &driver.pool,
        &request(E_MAIN, 0),
        0,
    )
    .unwrap();
    let slot = old.id();
    let old_tls = old.tls_resolver(&owner).unwrap();
    let old_handle = threads
        .attach(&mut waits, slot, old.errno(), false, false)
        .unwrap();
    threads
        .bind_tls(slot, old.tls_resolver(&owner).unwrap())
        .unwrap();
    let expected = old.tp().0 - 16 + 15;
    assert_eq!(threads.tls_address(slot, 1, 15), Ok(expected));
    drop(old);
    assert_eq!(
        threads.tls_address(slot, 1, 15),
        Err(Error::Tls(crate::tls::Error::StaleThread))
    );

    let new = crate::thread::GuestThread::start(
        &driver.coordinator,
        &driver.pool,
        &request(E_MAIN, 0),
        1,
    )
    .unwrap();
    assert_eq!(new.id(), slot);
    let new_handle = waits.thread().unwrap();
    threads.adopt(new_handle, slot, new.errno(), false);
    threads
        .bind_tls(slot, new.tls_resolver(&owner).unwrap())
        .unwrap();
    threads
        .exited(&mut waits, old_handle.raw(), Err(Error::Cancelled))
        .unwrap();
    assert_eq!(threads.tls_address(slot, 1, 15), Ok(expected));
    assert_eq!(
        old_tls.address(1, 15),
        Err(Error::Tls(crate::tls::Error::StaleThread))
    );
    drop(new);
    threads
        .exited(&mut waits, new_handle.raw(), Err(Error::Cancelled))
        .unwrap();
    assert_eq!(threads.live(), 0);
    let sealed = driver
        .coordinator
        .seal(driver.coordinator.quiesce(LONG).unwrap())
        .map_err(|(_, e)| e)
        .unwrap();
    driver
        .coordinator
        .close(sealed)
        .map_err(|(_, e)| e)
        .unwrap();
    driver.pool.lock().unwrap().close().unwrap();
}

#[test]
fn a_registered_hook_arms_only_threads_that_can_still_run_it() {
    let mut waits: Waits<u32> = Waits::new(Limits::DEFAULT);
    let mut threads = Threads::new();
    let slot = |i| ParticipantId::for_test(i);
    let attach = |threads: &mut Threads, waits: &mut Waits<u32>, i| {
        threads
            .attach(waits, slot(i), GuestVa(0x80), true, false)
            .unwrap()
    };
    let gone = attach(&mut threads, &mut waits, 0);
    let live = attach(&mut threads, &mut waits, 1);
    let exiting = attach(&mut threads, &mut waits, 2);
    assert_eq!(
        threads.begin_exit(slot(2), 7),
        Ok(Reply::Exit { value: 7 }),
        "no hook yet: its exit calls none"
    );
    threads.hooks[TeardownHook::Thread as usize] = Some(GuestVa(0x4000));
    let mut asked = Vec::new();
    // Slot 0's end is already posted: the coordinator refuses its exit call
    // with OutOfOrder, which leaves it unarmed rather than failing.
    let mut call_at_exit = |p: ParticipantId| {
        asked.push(p.index());
        if p.index() == 0 {
            Err(Error::OutOfOrder)
        } else {
            Ok(())
        }
    };
    assert_eq!(threads.arm(TeardownHook::Thread, &mut call_at_exit), Ok(()));
    // Arming again asks only the unarmed live slot: an armed thread keeps
    // the coordinator's mark it already has.
    assert_eq!(threads.arm(TeardownHook::Thread, &mut call_at_exit), Ok(()));
    assert_eq!(asked, [0, 1, 0], "an exit that began is not armed again");
    // The posted end ended before the hook existed: no refusal, no call.
    assert_eq!(threads.exited(&mut waits, gone.raw(), Ok(1)), Ok(0));
    assert_eq!(threads.exited(&mut waits, exiting.raw(), Ok(7)), Ok(0));
    // An armed thread whose end skipped its exit protocol is refused and
    // stays live; its exit protocol calls the hook first, once.
    assert_eq!(
        threads.exited(&mut waits, live.raw(), Ok(2)),
        Err(Error::UnsupportedProfile)
    );
    assert_eq!(threads.caller(slot(1)), Ok(live));
    assert_eq!(
        threads.begin_exit(slot(1), 2),
        Ok(Reply::Callback {
            entry: GuestVa(0x4000),
            args: [0; 6]
        })
    );
    assert_eq!(threads.unwind(slot(1)), Ok(Reply::Exit { value: 2 }));
    assert_eq!(threads.exited(&mut waits, live.raw(), Ok(2)), Ok(0));
    // A thread attached after registration (no exit call possible) is
    // armed: an end without the protocol is refused, never silently hookless.
    let late = attach(&mut threads, &mut waits, 3);
    assert_eq!(
        threads.exited(&mut waits, late.raw(), Ok(3)),
        Err(Error::UnsupportedProfile)
    );
    // The arming callback's errors are returned.
    let mut fresh = Threads::new();
    attach(&mut fresh, &mut waits, 4);
    assert_eq!(
        fresh.arm(TeardownHook::Thread, |_| Err(Error::Closed)),
        Err(Error::Closed)
    );
}

/// A module cleanup hook is never called by a thread's end, so its
/// registration arms only the main thread (whose return is then refused):
/// workers, including ones attached later, keep ending without the protocol.
/// Each service maps to its own hook kind; only the thread hook arms workers.
#[test]
fn a_module_cleanup_hook_arms_only_the_main_thread() {
    use TeardownHook::{Notice, Query, Thread};
    let kinds = [
        Service::ThreadExitHookSet,
        Service::ModuleCleanupQueryHookSet,
        Service::ModuleCleanupNoticeHookSet,
    ]
    .map(Service::teardown_hook);
    assert_eq!(kinds, [Some(Thread), Some(Query), Some(Notice)]);
    assert_eq!(Service::ThreadExit.teardown_hook(), None);
    let mut waits: Waits<u32> = Waits::new(Limits::DEFAULT);
    let slot = |i| ParticipantId::for_test(i);
    let attach = |threads: &mut Threads, waits: &mut Waits<u32>, i, main| {
        threads
            .attach(waits, slot(i), GuestVa(0x80), true, main)
            .unwrap()
    };
    for kind in [Query, Notice] {
        let mut threads = Threads::new();
        let worker = attach(&mut threads, &mut waits, 0, false);
        let main = attach(&mut threads, &mut waits, 1, true);
        assert_eq!(threads.hooked_main(slot(1)), Ok(false), "none registered");
        threads.hooks[kind as usize] = Some(GuestVa(0x4000));
        let mut asked = Vec::new();
        let call_at_exit = |p: ParticipantId| {
            asked.push(p.index());
            Ok(())
        };
        assert_eq!(threads.arm(kind, call_at_exit), Ok(()));
        assert_eq!(asked, [1], "only the main slot gets an exit call");
        assert_eq!(threads.hooked_main(slot(1)), Ok(true));
        assert_eq!(threads.hooked_main(slot(0)), Ok(false));
        // No hook is due on any exit: the thread hook is not registered.
        assert_eq!(threads.begin_exit(slot(0), 4), Ok(Reply::Exit { value: 4 }));
        assert_eq!(threads.exited(&mut waits, worker.raw(), Ok(4)), Ok(0));
        let late = attach(&mut threads, &mut waits, 2, false);
        assert_eq!(threads.exited(&mut waits, late.raw(), Ok(5)), Ok(0));
        // The armed main thread's end without its exit protocol is refused.
        assert_eq!(
            threads.exited(&mut waits, main.raw(), Ok(6)),
            Err(Error::UnsupportedProfile)
        );
    }
}

/// A module cleanup registration that cannot arm the main thread is
/// refused: its end is already posted (`OutOfOrder`), its exit began, or
/// there is no main thread. The thread hook accepts all three, as before.
#[test]
fn a_module_cleanup_hook_is_refused_when_the_main_thread_cannot_be_armed() {
    let mut waits: Waits<u32> = Waits::new(Limits::DEFAULT);
    let slot = |i| ParticipantId::for_test(i);
    for case in 0..4 {
        for kind in [
            TeardownHook::Query,
            TeardownHook::Notice,
            TeardownHook::Thread,
        ] {
            let mut threads = Threads::new();
            threads
                .attach(&mut waits, slot(0), GuestVa(0x80), true, false)
                .unwrap();
            if case != 2 {
                threads
                    .attach(&mut waits, slot(1), GuestVa(0x80), true, true)
                    .unwrap();
            }
            if case == 3 {
                threads.arm(TeardownHook::Query, |_| Ok(())).unwrap();
            }
            if case == 1 || case == 3 {
                assert_eq!(threads.begin_exit(slot(1), 0), Ok(Reply::Exit { value: 0 }));
            }
            let posted = |p: ParticipantId| {
                if case == 0 && p.index() == 1 {
                    Err(Error::OutOfOrder)
                } else {
                    Ok(())
                }
            };
            let expected = if kind.arms_workers() {
                Ok(())
            } else {
                Err(Error::UnsupportedProfile)
            };
            assert_eq!(threads.arm(kind, posted), expected, "case {case} {kind:?}");
        }
    }
}

/// #136: the user and input services end to end, over the same catalog.
mod local {
    use super::*;
    use crate::services::input::{
        CONNECTED, CONNECTED_AT, Controls, Fixture, Local, Profile, STATE_LEN, Sample, Step,
        USER_LIST_LEN, buttons,
    };

    const REC: u64 = DATA + 0x400;
    const PRESS: Controls = Controls {
        buttons: buttons::SOUTH | buttons::UP,
        sticks: [10, 20, 30, 40],
        triggers: [50, 60],
    };
    const FOUR: [(u32, u8); 4] = [(0x7000_0051, 2), (0x52, 0), (0x53, 3), (0x54, 1)];

    fn bytes(g: &mut Guest, len: usize) -> Result<Vec<u8>, End> {
        let mut out = vec![0; len];
        g.participant.read(GuestVa(REC), &mut out)?;
        Ok(out)
    }

    fn users(list: &[(u32, u8)]) -> Local {
        Local::new(Profile::new(list).unwrap(), None)
    }

    /// Runs `script` in a fresh session whose last call must be refused:
    /// the session ends with `UnsupportedProfile` and the guest call never
    /// returns a code.
    fn refused(local: Local, script: impl FnOnce(&mut Guest) -> Result<i64, End> + Send + 'static) {
        let mut d = Driver::new(Limits::DEFAULT);
        d.dispatcher.set_local(local);
        let main = d.main(|g| {
            let rax = script(g)?;
            panic!("an unproven answer reached the guest: {rax:#x}");
        });
        assert_eq!(
            d.run_while(|_| !main.worker.is_finished()),
            Err(Error::UnsupportedProfile)
        );
        assert_eq!(d.coordinator.failure(), Some(Error::UnsupportedProfile));
        assert!(matches!(
            main.worker.join().unwrap(),
            Err(End::Fail(Error::Closed))
        ));
        d.join_workers();
    }

    #[test]
    fn the_first_launch_user_calls_follow_their_decoded_layout() {
        let mut d = Driver::new(Limits::DEFAULT);
        d.dispatcher.set_local(users(&FOUR));
        let main = d.main(|g| {
            // The splash call is made with unrelated values still in the
            // argument registers; none is read.
            assert_eq!(g.call(Service::SplashHide, &[3, ROM, u64::MAX])?, 0);
            // The only proven parameter record is null.
            assert_eq!(g.call(Service::UserInitialize, &[0])?, 0);
            // The initial user is exactly 4 bytes: the next word is kept.
            g.put(REC, u64::MAX)?;
            assert_eq!(g.call(Service::UserInitial, &[REC])?, 0);
            assert_eq!(g.word(REC)?, 0xffff_ffff_7000_0051);
            // The caller zeroes the 16-byte list first; all of it is
            // written and nothing past it.
            g.put(REC, 0)?;
            g.put(REC + 8, 0)?;
            g.put(REC + 16, u64::MAX)?;
            assert_eq!(g.call(Service::UserList, &[REC])?, 0);
            let list = bytes(g, USER_LIST_LEN + 8)?;
            let ids: Vec<u32> = list[..USER_LIST_LEN]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect();
            assert_eq!(ids, FOUR.map(|(id, _)| id));
            assert_eq!(list[USER_LIST_LEN..], [0xff; 8]);
            // Asking again answers the same users.
            assert_eq!(g.call(Service::UserInitial, &[REC + 0x40])?, 0);
            assert_eq!(g.call(Service::UserList, &[REC])?, 0);
            assert_eq!(bytes(g, USER_LIST_LEN)?, list[..USER_LIST_LEN]);
            Ok(0)
        });
        d.finish(main).unwrap();
        d.close_clean();
    }

    // Each case is one session: a refused call ends it. Together they cover
    // every error path of the user family, a bad-pointer fault included.
    #[test]
    fn a_user_call_before_initialization_is_refused() {
        refused(users(&FOUR), |g| g.call(Service::UserInitial, &[REC]));
        refused(users(&FOUR), |g| g.call(Service::UserList, &[REC]));
    }

    #[test]
    fn a_repeated_or_parameterized_initialization_is_refused() {
        refused(users(&FOUR), |g| {
            assert_eq!(g.call(Service::UserInitialize, &[0])?, 0);
            g.call(Service::UserInitialize, &[0])
        });
        // Any non-null record, even a readable one, has an unproven layout.
        refused(users(&FOUR), |g| g.call(Service::UserInitialize, &[REC]));
        refused(users(&FOUR), |g| {
            g.call(Service::UserInitialize, &[1 << 63])
        });
    }

    #[test]
    fn a_missing_user_or_unfilled_list_slot_is_refused_never_invented() {
        refused(Local::new(Profile::default(), None), |g| {
            assert_eq!(g.call(Service::UserInitialize, &[0])?, 0);
            g.call(Service::UserInitial, &[REC])
        });
        for n in 0..FOUR.len() {
            refused(users(&FOUR[..n]), |g| {
                assert_eq!(g.call(Service::UserInitialize, &[0])?, 0);
                g.call(Service::UserList, &[REC])
            });
        }
    }

    #[test]
    fn a_bad_user_record_pointer_is_refused_not_answered_efault() {
        for (service, at) in [
            (Service::UserInitial, 0),
            (Service::UserInitial, ROM),
            (Service::UserList, 0),
            (Service::UserList, ROM),
        ] {
            refused(users(&FOUR), move |g| {
                assert_eq!(g.call(Service::UserInitialize, &[0])?, 0);
                g.call(service, &[at])
            });
        }
    }

    /// Fills the state destination and the 8 bytes past it with 0xa5.
    fn dirty(g: &mut Guest) -> Result<(), End> {
        for at in (0..STATE_LEN as u64 + 8).step_by(8) {
            g.put(REC + at, u64::from_le_bytes([0xa5; 8]))?;
        }
        Ok(())
    }

    /// The connected byte of the record at REC, after checking that every
    /// other record byte is zero and nothing past the record was written.
    fn connected(g: &mut Guest) -> Result<u8, End> {
        let mut r = bytes(g, STATE_LEN + 8)?;
        assert_eq!(r[STATE_LEN..], [0xa5; 8], "nothing past the record");
        r.truncate(STATE_LEN);
        let flag = std::mem::take(&mut r[CONNECTED_AT]);
        assert_eq!(r, [0; STATE_LEN], "only the connected byte is set");
        Ok(flag)
    }

    /// `(user, type 0, index 0, null parameters)`.
    fn open(g: &mut Guest, user: u64) -> Result<i64, End> {
        g.call(Service::InputOpen, &[user, 0, 0, 0])
    }

    #[test]
    fn without_a_source_input_initialization_is_refused() {
        refused(users(&FOUR), |g| g.call(Service::InputInitialize, &[]));
    }

    #[test]
    fn a_repeated_input_initialization_is_refused() {
        refused(devices(Fixture::new(&[]).unwrap()), |g| {
            assert_eq!(g.call(Service::InputInitialize, &[])?, 0);
            g.call(Service::InputInitialize, &[])
        });
    }

    /// Runs `script` in a fresh session that must end cleanly: every call
    /// in it was answered and none ended the session.
    fn answered(local: Local, script: impl FnOnce(&mut Guest) -> Result<(), End> + Send + 'static) {
        let mut d = Driver::new(Limits::DEFAULT);
        d.dispatcher.set_local(local);
        let main = d.main(|g| script(g).map(|()| 0));
        d.finish(main).unwrap();
        d.close_clean();
    }

    /// -1 as the 32-bit handle of a never-opened slot, with and without
    /// bits above it.
    const MINUS_ONE: [u64; 2] = [u32::MAX as u64, u64::MAX];

    #[test]
    fn device_calls_before_initialization_answer_errors() {
        answered(devices(Fixture::new(&[]).unwrap()), |g| {
            assert_eq!(open(g, 0x52)?, err(Errno::ENXIO));
            assert_eq!(g.call(Service::InputRead, &[1, REC])?, err(Errno::EBADF));
            for handle in [1].into_iter().chain(MINUS_ONE) {
                assert_eq!(g.call(Service::InputClose, &[handle])?, err(Errno::EBADF));
            }
            assert_eq!(
                g.call(Service::InputInformation, &[1, REC])?,
                err(Errno::EOPNOTSUPP)
            );
            Ok(())
        });
    }

    #[test]
    fn an_unproven_open_shape_is_refused() {
        for (kind, index, param) in [(1, 0, 0), (0, 1, 0), (0, 0, REC), (u32::MAX as u64, 0, 0)] {
            refused(devices(Fixture::new(&[]).unwrap()), move |g| {
                assert_eq!(g.call(Service::InputInitialize, &[])?, 0);
                g.call(Service::InputOpen, &[0x52, kind, index, param])
            });
        }
    }

    /// The shutdown shape: every slot is closed, never-opened ones as -1,
    /// and a slot may be closed twice. Each close of a handle that is not
    /// open answers EBADF, and the open devices stay usable.
    #[test]
    fn closing_a_handle_that_is_not_open_answers_ebadf() {
        answered(devices(Fixture::new(&[]).unwrap()), |g| {
            assert_eq!(g.call(Service::InputInitialize, &[])?, 0);
            assert_eq!(open(g, 0x52)?, 1);
            assert_eq!(open(g, 0x7000_0051)?, 2);
            for handle in MINUS_ONE.into_iter().chain([3, 0]) {
                assert_eq!(g.call(Service::InputClose, &[handle])?, err(Errno::EBADF));
            }
            assert_eq!(g.call(Service::InputRead, &[1, REC])?, 0);
            // The handle is a 32-bit int: these bits name handle 1.
            let high = 0xffff_ffff_0000_0001;
            assert_eq!(g.call(Service::InputClose, &[high])?, 0);
            assert_eq!(g.call(Service::InputClose, &[1])?, err(Errno::EBADF));
            // A failed close released nothing: handle 2 is still open.
            assert_eq!(open(g, 0x7000_0051)?, err(Errno::EBUSY));
            assert_eq!(g.call(Service::InputClose, &[2])?, 0);
            Ok(())
        });
    }

    /// Every information call answers EOPNOTSUPP and touches no guest
    /// byte, whatever its handle or record pointer; the device stays usable.
    #[test]
    fn controller_information_answers_eopnotsupp_and_writes_nothing() {
        answered(devices(Fixture::new(&[]).unwrap()), |g| {
            assert_eq!(g.call(Service::InputInitialize, &[])?, 0);
            let h = open(g, 0x52)? as u64;
            dirty(g)?;
            for handle in [h, h | 0xffff_ffff_0000_0000, 2]
                .into_iter()
                .chain(MINUS_ONE)
            {
                for record in [REC, ROM, HOLE, 0] {
                    assert_eq!(
                        g.call(Service::InputInformation, &[handle, record])?,
                        err(Errno::EOPNOTSUPP)
                    );
                }
            }
            assert_eq!(
                bytes(g, STATE_LEN + 8)?,
                [0xa5; STATE_LEN + 8],
                "nothing written"
            );
            assert_eq!(g.call(Service::InputRead, &[h, REC])?, 0);
            assert_eq!(connected(g)?, 0);
            assert_eq!(g.call(Service::InputClose, &[h])?, 0);
            Ok(())
        });
    }

    fn devices(fixture: Fixture) -> Local {
        Local::new(
            Profile::new(&[(0x7000_0051, 2), (0x52, 0)]).unwrap(),
            Some(Box::new(fixture)),
        )
    }

    #[test]
    fn device_calls_follow_their_decoded_shapes_and_handle_lifetimes() {
        let fixture = Fixture::new(&[
            Step {
                port: 2,
                at: 1,
                sample: Sample::Connected {
                    controls: PRESS,
                    focused: true,
                },
            },
            Step {
                port: 2,
                at: 3,
                sample: Sample::Disconnected,
            },
        ])
        .unwrap();
        answered(devices(fixture), |g| {
            assert_eq!(open(g, 0x52)?, err(Errno::ENXIO));
            // Devices do not need the user family initialized.
            assert_eq!(g.call(Service::InputInitialize, &[])?, 0);
            assert_eq!(open(g, 0x53)?, err(Errno::EINVAL));
            // Every argument but the parameter pointer is a 32-bit int:
            // bits above it are not part of it.
            let first = g.call(
                Service::InputOpen,
                &[0xabcd_7000_0051, 0xffff_ffff_0000_0000, 1 << 32, 0],
            )?;
            assert_eq!(first, 1);
            assert_eq!(open(g, 0x7000_0051)?, err(Errno::EBUSY));
            // The handle is a 32-bit int too, so these bits name handle 1.
            dirty(g)?;
            let high = 0xffff_ffff_0000_0001;
            assert_eq!(g.call(Service::InputRead, &[high, REC])?, 0);
            assert_eq!(connected(g)?, 0, "disconnected before the step");
            // A negative handle names no device.
            let negative = u64::from(u32::MAX);
            assert_eq!(
                g.call(Service::InputRead, &[negative, REC])?,
                err(Errno::EBADF)
            );
            // A refused destination does not consume a sample.
            assert_eq!(g.call(Service::InputRead, &[1, ROM])?, err(Errno::EFAULT));
            assert_eq!(g.call(Service::InputRead, &[1, 0])?, err(Errno::EFAULT));
            dirty(g)?;
            assert_eq!(g.call(Service::InputRead, &[1, REC])?, 0);
            assert_eq!(connected(g)?, CONNECTED, "pressed, yet only connected");
            assert_eq!(g.call(Service::InputRead, &[1, REC])?, 0);
            dirty(g)?;
            assert_eq!(g.call(Service::InputRead, &[1, REC])?, 0);
            assert_eq!(connected(g)?, 0, "disconnected again");

            assert_eq!(g.call(Service::InputClose, &[1])?, 0);
            assert_eq!(g.call(Service::InputRead, &[1, REC])?, err(Errno::EBADF));
            assert_eq!(open(g, 0x7000_0051)?, 2, "never reused");
            assert_eq!(open(g, 0x52)?, 3);
            assert_eq!(g.call(Service::InputClose, &[2])?, 0);
            assert_eq!(g.call(Service::InputClose, &[3])?, 0);
            Ok(())
        });
    }
}

/// An envelope of `len` bytes at `start`, inside one of `memory`'s views.
fn envelope(memory: &Memory, start: u64, len: u64) -> ProcessEnvelope {
    let range = ByteRange::new(GuestVa(start), len).unwrap();
    ProcessEnvelope {
        memory: memory.clone(),
        mapping: memory.resolve(range).unwrap(),
        range,
    }
}

#[test]
fn the_process_parameter_getter_answers_the_bound_envelope_address() {
    const ENVELOPE: u64 = ROM + 0x100;
    let mut d = Driver::new(Limits::DEFAULT);
    d.dispatcher
        .bind_process_parameters(Some(envelope(&d.memory, ENVELOPE, 64)));
    assert_eq!(d.dispatcher.process_parameters(), Some(GuestVa(ENVELOPE)));
    let main = d.main(|g| {
        // Arguments are not read; the same address answers every call.
        assert_eq!(
            g.call(Service::ProcessParameters, &[7, 8, 9])?,
            ENVELOPE as i64
        );
        assert_eq!(g.call(Service::ProcessParameters, &[])?, ENVELOPE as i64);
        Ok(0)
    });
    d.run_while(|_| !main.worker.is_finished()).unwrap();
    main.worker.join().unwrap().unwrap();
    d.join_workers();
}

#[test]
fn the_process_parameter_getter_stops_on_another_memorys_envelope() {
    // Same address, same layout, but another address space: never answered.
    let foreign = Memory::with_backend(1 << 20, Backend::Model);
    let backing = foreign.allocate(4096).unwrap();
    let range = ByteRange::new(GuestVa(ROM), 4096).unwrap();
    foreign.map(range, backing, 0, Protection::Read).unwrap();
    let mut d = Driver::new(Limits::DEFAULT);
    d.dispatcher
        .bind_process_parameters(Some(envelope(&foreign, ROM + 0x100, 64)));
    let main = d.main(|g| {
        let rax = g.call(Service::ProcessParameters, &[])?;
        panic!("a foreign envelope reached the guest: {rax:#x}");
    });
    assert_eq!(
        d.run_while(|_| !main.worker.is_finished()),
        Err(Error::StaleCapability)
    );
    assert!(matches!(
        main.worker.join().unwrap(),
        Err(End::Fail(Error::Closed))
    ));
    d.join_workers();
}

#[test]
fn the_process_parameter_getter_stops_without_an_envelope() {
    let mut d = Driver::new(Limits::DEFAULT);
    let main = d.main(|g| {
        let rax = g.call(Service::ProcessParameters, &[])?;
        panic!("an invented envelope reached the guest: {rax:#x}");
    });
    assert_eq!(
        d.run_while(|_| !main.worker.is_finished()),
        Err(Error::UnsupportedProfile)
    );
    assert!(matches!(
        main.worker.join().unwrap(),
        Err(End::Fail(Error::Closed))
    ));
    d.join_workers();
}
