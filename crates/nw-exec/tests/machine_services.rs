use nw_exec::{
    Error,
    coordinator::{AddressMode, CheckedCanonicalPort, Coordinator, ImportId},
    machine::Machine,
    services::{
        Bound, Dispatcher, Errno, Provider, ProviderKey, ReadLimits, ReadPath, Registry, RunLimits,
        Service, Status, run_machine_session, waits::Limits,
    },
    tls::{
        Arg, EntryKind, EntryRequest, PoolConfig, StaticTlsPlan, ThreadPool, TlsCaps, TlsLayout,
    },
};
use nw_kernel::{GuestClock, Kernel};
use nw_loader::container::{dynamic::Tls, sparse::LAYOUT_PAGE};
use nw_memory::{Backend, BackingId, ByteRange, GuestVa, Memory, Protection};
use std::{
    fs::{self, File},
    num::NonZeroU64,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

const PAGE: u64 = LAYOUT_PAGE;
const RUN: RunLimits = RunLimits {
    steps_per_thread: 10_000,
    timeout: Duration::from_secs(3),
    quiescence_timeout: Duration::from_secs(3),
};
const IMPORT: u32 = 0x7100_0000;
static NEXT: AtomicU64 = AtomicU64::new(0x0000_0040_0000_0000);
static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct Code(Vec<u8>);
impl Code {
    fn emit(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }
    fn begin(&mut self) {
        self.emit(&[0x48, 0x83, 0xec, 8]); // sub rsp,8
    }
    fn end(&mut self) {
        self.emit(&[0x48, 0x83, 0xc4, 8, 0xc3]); // add rsp,8; ret
    }
    fn imm(&mut self, reg: u8, value: u64) {
        self.emit(&[0x48, 0xb8 + reg]);
        self.emit(&value.to_le_bytes());
    }
    fn call(&mut self, id: u32) {
        self.emit(&[0x41, 0xbb]); // mov r11d,imm32
        self.emit(&(IMPORT + id * 16).to_le_bytes());
        self.emit(&[0x41, 0xff, 0xd3]); // call r11
    }
    fn save_rax(&mut self, address: u64) {
        self.imm(1, address);
        self.emit(&[0x48, 0x89, 0x01]); // mov [rcx],rax
    }
    fn load_rax(&mut self, address: u64) {
        self.imm(1, address);
        self.emit(&[0x48, 0x8b, 0x01]); // mov rax,[rcx]
    }
    fn at(&mut self, offset: usize) {
        assert!(self.0.len() <= offset);
        self.0.resize(offset, 0xcc);
    }
}

struct Setup {
    memory: Memory,
    initial_data: (BackingId, u64),
    machine: Machine,
    coordinator: Coordinator<CheckedCanonicalPort>,
    pool: Arc<Mutex<ThreadPool>>,
    base: u64,
    kernel: Kernel,
}

fn range(at: u64, len: u64) -> ByteRange {
    ByteRange::new(GuestVa(at), len).unwrap()
}

impl Setup {
    fn new(
        native: bool,
        slots: usize,
        imports: usize,
        initial: &[u8],
        code: impl FnOnce(u64, u64, u64) -> Code,
    ) -> Self {
        let base = NEXT.fetch_add(0x1000000, Ordering::Relaxed);
        Self::new_at(native, slots, imports, initial, base, code)
    }

    fn new_at(
        native: bool,
        slots: usize,
        imports: usize,
        initial: &[u8],
        base: u64,
        code: impl FnOnce(u64, u64, u64) -> Code,
    ) -> Self {
        let data = base + PAGE;
        let alias = data + PAGE;
        let code = code(base, data, alias).0;
        let memory = Memory::with_backend(
            4 << 20,
            if native {
                Backend::Host
            } else {
                Backend::Model
            },
        );
        let backing = memory.allocate(PAGE as usize).unwrap();
        let executable = memory
            .map(range(base, PAGE), backing, 0, Protection::ReadWrite)
            .unwrap();
        memory.write_exact(GuestVa(base), &code).unwrap();
        memory.protect(executable, Protection::Read).unwrap();
        let backing = memory.allocate(PAGE as usize).unwrap();
        for address in [data, alias] {
            memory
                .map(range(address, PAGE), backing, 0, Protection::ReadWrite)
                .unwrap();
        }
        if !initial.is_empty() {
            memory.write_exact(GuestVa(data), initial).unwrap();
        }

        let initial_data = memory
            .try_lease_read(memory.resolve(range(data, PAGE)).unwrap())
            .unwrap()
            .backing_version()
            .unwrap();
        let tls = Tls {
            address: 0,
            initialized_bytes: 8,
            memory_bytes: 8,
            alignment: 16,
        };
        let plan = StaticTlsPlan::new(&[&tls], TlsLayout::FREEBSD_AMD64, TlsCaps::MAX).unwrap();
        let pool = ThreadPool::new(
            &memory,
            plan,
            &[&42u64.to_le_bytes()],
            PoolConfig {
                base: GuestVa(base + 0x100000),
                slots,
                stack_bytes: PAGE,
                guard_bytes: PAGE,
            },
        )
        .unwrap();
        let table: Vec<_> = (0..=imports as u32)
            .map(|id| (GuestVa(u64::from(IMPORT + id * 16)), ImportId(id)))
            .collect();
        let machine =
            Machine::from_ranges(&memory, &[range(base, code.len() as u64)], &table).unwrap();
        let (port, mode) = if native {
            (
                CheckedCanonicalPort::native(memory.clone()),
                AddressMode::ExactNative,
            )
        } else {
            (
                CheckedCanonicalPort::new(memory.clone()),
                AddressMode::CheckedTranslated,
            )
        };
        Self {
            memory,
            initial_data,
            machine,
            coordinator: Coordinator::start(port, mode).unwrap(),
            pool: Arc::new(Mutex::new(pool)),
            base,
            kernel: Kernel::new(false),
        }
    }

    fn dispatcher(&self, services: &[Service], trap: bool) -> Dispatcher {
        let clock = GuestClock::new(
            self.kernel.services(),
            NonZeroU64::new(1_000_000_000).unwrap(),
        );
        self.dispatcher_with_clock(services, trap, clock)
    }

    fn dispatcher_with_clock(
        &self,
        services: &[Service],
        trap: bool,
        clock: GuestClock,
    ) -> Dispatcher {
        const NIDS: [&[u8]; 16] = [
            b"service0000",
            b"service0001",
            b"service0002",
            b"service0003",
            b"service0004",
            b"service0005",
            b"service0006",
            b"service0007",
            b"service0008",
            b"service0009",
            b"service0010",
            b"service0011",
            b"service0012",
            b"service0013",
            b"service0014",
            b"service0015",
        ];
        let key = |nid| ProviderKey {
            module: b"service",
            library: b"startup",
            nid,
            module_version: 1,
            library_version: 1,
        };
        let catalog: Vec<_> = services
            .iter()
            .zip(NIDS)
            .map(|(&service, nid)| (key(nid), service))
            .collect();
        assert_eq!(catalog.len(), services.len());
        let mut providers: Vec<_> = catalog
            .iter()
            .map(|&(key, service)| service.provider(key))
            .collect();
        if trap {
            providers.push(Provider {
                key: key(b"serviceTrap"),
                signature: Service::ThreadSelf.signature(),
                status: Status::DiagnosticTrap,
            });
        }
        let registry = Registry::new(&providers).unwrap();
        let bindings: Vec<_> = providers
            .iter()
            .enumerate()
            .map(|(requirement, provider)| Bound {
                requirement,
                provider: registry.id(provider.key).unwrap(),
            })
            .collect();
        let files = self.kernel.services();
        Dispatcher::new(
            &registry,
            &bindings,
            &catalog,
            files,
            clock,
            Limits::DEFAULT,
            ReadPath {
                limits: ReadLimits {
                    sync_max: 0,
                    slice: 4096,
                    workers: 1,
                    buffers: 2,
                },
                notifier: self.coordinator.notifier(),
            },
        )
        .unwrap()
    }

    fn entry(&self) -> EntryRequest<'static> {
        EntryRequest {
            target: GuestVa(self.base),
            kind: EntryKind::Call,
            args: [Arg::Value(0); 6],
            block: None,
        }
    }

    fn run(&self, dispatcher: Dispatcher, limits: RunLimits) -> Result<u64, Error> {
        run_machine_session(
            &self.machine,
            &self.coordinator,
            dispatcher,
            &self.pool,
            &self.entry(),
            limits,
        )
    }

    fn done(&self, failure: Option<Error>) {
        assert_eq!(self.coordinator.failure(), failure);
        assert!(matches!(self.coordinator.enter(), Err(Error::Closed)));
        let mut pool = self.pool.lock().unwrap();
        assert_eq!(pool.running(), 0);
        if failure.is_none() {
            pool.close().unwrap();
        }
    }

    fn read(&self, offset: u64, bytes: &mut [u8]) {
        self.memory
            .read_exact(GuestVa(self.base + PAGE + offset), bytes)
            .unwrap();
    }

    fn word(&self, offset: u64) -> u64 {
        let mut bytes = [0; 8];
        self.read(offset, &mut bytes);
        u64::from_le_bytes(bytes)
    }
}

struct HostFile(PathBuf);
impl HostFile {
    fn create(bytes: &[u8]) -> (Self, File) {
        let directory = std::env::temp_dir().join(format!(
            "nw-machine-services-{}-{}",
            std::process::id(),
            NEXT_FILE.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&directory).unwrap();
        let owner = Self(directory);
        let path = owner.0.join("payload");
        fs::write(&path, bytes).unwrap();
        (owner, File::open(path).unwrap())
    }
}
impl Drop for HostFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("payload"));
        let _ = fs::remove_dir(&self.0);
    }
}

#[test]
fn asynchronous_file_reads_publish_into_cpu_aliases_and_preserve_guest_errors() {
    let services = [Service::FileOpen, Service::FileRead, Service::FileClose];
    for native in [false, true] {
        for size in [32, 4096, 12_288] {
            let bytes: Vec<_> = (0..size).map(|i| (i * 13 + 19) as u8).collect();
            let (_file, handle) = HostFile::create(&bytes);
            let mut initial = vec![0xa5; PAGE as usize];
            initial[..13].copy_from_slice(b"/app/payload\0");
            let s = Setup::new(native, 1, services.len(), &initial, |code, data, alias| {
                let mut asm = Code::default();
                asm.begin();
                asm.imm(7, data);
                asm.imm(6, 0);
                asm.call(0);
                asm.save_rax(data + 32);
                asm.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
                asm.imm(6, code); // read-only output range
                asm.imm(2, 8);
                asm.call(1);
                asm.save_rax(data + 40);
                asm.load_rax(data + 32);
                asm.emit(&[0x48, 0x89, 0xc7]);
                asm.imm(6, data + 256);
                asm.imm(2, size as u64);
                asm.call(1);
                asm.save_rax(data + 48);
                asm.load_rax(data + 32);
                asm.emit(&[0x48, 0x89, 0xc7]);
                asm.call(2);
                asm.save_rax(data + 56);
                asm.load_rax(alias + 256 + size as u64 - 8);
                asm.end();
                asm
            });
            s.kernel
                .services()
                .mount_files("app", vec![("payload".to_owned(), handle)])
                .unwrap();
            let expected = u64::from_le_bytes(bytes[size - 8..].try_into().unwrap());
            assert_eq!(s.run(s.dispatcher(&services, false), RUN), Ok(expected));
            s.done(None);
            assert_eq!(s.word(40), Errno::EFAULT.ret());
            assert_eq!(s.word(48), size as u64);
            assert_eq!(s.word(56), 0);
            let version = |address| {
                let mapping = s.memory.resolve(range(address, PAGE)).unwrap();
                s.memory
                    .try_lease_read(mapping)
                    .unwrap()
                    .backing_version()
                    .unwrap()
            };
            let source = version(s.base + PAGE);
            assert_eq!(source, version(s.base + 2 * PAGE));
            assert_eq!(source.0, s.initial_data.0);
            assert!(source.1 > s.initial_data.1);
            let mut copied = vec![0; size + 2];
            s.read(255, &mut copied);
            assert_eq!(&copied[1..=size], bytes);
            assert_eq!([copied[0], copied[size + 1]], [0xa5; 2]);
            assert_eq!(s.kernel.services().open_files().unwrap(), 0);
        }
    }
}

#[test]
fn created_thread_tls_destructor_and_join_run_real_guest_instructions() {
    let services = [
        Service::KeyCreate,
        Service::ErrnoLocation,
        Service::ThreadCreate,
        Service::ThreadJoin,
        Service::KeySetValue,
        Service::ThreadExit,
    ];
    for native in [false, true] {
        for explicit_exit in [false, true] {
            let s = Setup::new(native, 2, services.len(), &[0; 64], |base, data, _| {
                let mut asm = Code::default();
                asm.begin();
                asm.imm(7, base + 512);
                asm.call(0);
                asm.save_rax(data);
                asm.call(1);
                asm.save_rax(data + 8);
                asm.imm(7, base + 256);
                asm.imm(6, 7);
                asm.imm(2, 0);
                asm.call(2);
                asm.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
                asm.imm(6, data + 16);
                asm.call(3);
                asm.save_rax(data + 24);
                asm.load_rax(data + 16);
                asm.end();

                asm.at(256);
                asm.begin();
                asm.emit(&[0x48, 0x89, 0xf8]); // mov rax,rdi
                asm.save_rax(data + 32);
                asm.call(1);
                asm.save_rax(data + 40);
                asm.load_rax(data);
                asm.emit(&[0x48, 0x89, 0xc7]);
                asm.load_rax(data + 32);
                asm.emit(&[0x48, 0x89, 0xc6]); // mov rsi,rax
                asm.call(4);
                if explicit_exit {
                    asm.imm(7, 81);
                    asm.call(5);
                    asm.imm(0, 0xff);
                    asm.save_rax(data + 56); // must not run after ThreadExit
                }
                asm.imm(0, 81);
                asm.end();

                asm.at(512);
                asm.emit(&[0x64, 0x48, 0x8b, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff]); // mov rax,fs:[-16]
                asm.emit(&[0x48, 0x01, 0xf8]); // add rax,rdi
                asm.save_rax(data + 48);
                asm.emit(&[0xc3]);
                asm
            });
            assert_eq!(s.run(s.dispatcher(&services, false), RUN), Ok(81));
            s.done(None);
            assert_ne!(s.word(8), 0);
            assert_ne!(s.word(40), 0);
            assert_ne!(s.word(8), s.word(40));
            assert_eq!(s.word(24), 0);
            assert_eq!(s.word(32), 7);
            assert_eq!(s.word(48), 49);
            assert_eq!(s.word(56), 0);
        }
    }
}

#[test]
fn expired_guest_wait_wakes_without_another_request_and_host_timeout_cleans_up() {
    let services = [Service::EventCreate, Service::EventWait];
    for (wait, wall, result) in [
        (5_000_000, RUN.timeout, Ok(Errno::ETIMEDOUT.ret())),
        (u64::MAX, Duration::from_millis(100), Err(Error::Limit)),
    ] {
        let s = Setup::new(false, 1, services.len(), &[0; 8], |_, data, _| {
            let mut asm = Code::default();
            asm.begin();
            asm.imm(7, data);
            asm.imm(6, 0);
            asm.imm(2, 0);
            asm.call(0);
            asm.load_rax(data);
            asm.emit(&[0x48, 0x89, 0xc7]);
            asm.imm(6, wait);
            asm.call(1);
            asm.end();
            asm
        });
        let started = std::time::Instant::now();
        assert_eq!(
            s.run(
                s.dispatcher(&services, false),
                RunLimits {
                    timeout: wall,
                    ..RUN
                }
            ),
            result
        );
        s.done(None);
        if wait == u64::MAX {
            // A host deadline may pass before the guest reaches EventCreate.
            assert!(started.elapsed() >= wall);
        } else {
            assert_ne!(s.word(0), 0);
        }
    }
}

#[test]
fn traps_unknown_imports_and_unsupported_root_exit_stop_before_guest_continuation() {
    let services = [Service::ThreadExit];
    for (id, trap, error) in [
        (1, false, Error::MissingImport),
        (1, true, Error::MissingImport),
        (0, false, Error::UnsupportedProfile),
    ] {
        let s = Setup::new(false, 1, services.len(), &[0; 8], |_, data, _| {
            let mut asm = Code::default();
            asm.begin();
            asm.call(id);
            asm.imm(0, 1);
            asm.save_rax(data);
            asm.end();
            asm
        });
        assert_eq!(s.run(s.dispatcher(&services, trap), RUN), Err(error));
        s.done(Some(error));
        assert_eq!(s.word(0), 0);
    }
}

#[test]
fn bad_child_target_and_pool_capacity_are_guest_errors() {
    let services = [Service::ThreadCreate];
    for (entry, expected) in [(0, Errno::EINVAL), (64, Errno::EAGAIN)] {
        let s = Setup::new(false, 1, services.len(), &[0; 8], |base, _, _| {
            let mut asm = Code::default();
            asm.begin();
            asm.imm(7, if entry == 0 { 0 } else { base + entry });
            asm.imm(6, 0);
            asm.imm(2, 0);
            asm.call(0);
            asm.end();
            asm.at(64);
            asm.emit(&[0xc3]);
            asm
        });
        assert_eq!(
            s.run(s.dispatcher(&services, false), RUN),
            Ok(expected.ret())
        );
        s.done(None);
    }
}

#[test]
fn foreign_setup_and_live_roster_are_refused_before_guest_side_effects() {
    let prepared = || Setup::new(false, 1, 0, &[], |_, _, _| Code(vec![0xc3]));
    let a = prepared();
    let b = prepared();
    assert_eq!(
        a.run(b.dispatcher(&[], false), RUN),
        Err(Error::StaleCapability)
    );
    assert_eq!(
        run_machine_session(
            &a.machine,
            &a.coordinator,
            a.dispatcher(&[], false),
            &b.pool,
            &a.entry(),
            RUN
        ),
        Err(Error::StaleCapability),
    );
    let participant = a.coordinator.enter().unwrap();
    assert_eq!(a.run(a.dispatcher(&[], false), RUN), Err(Error::Busy));
    participant.exit();
    assert_eq!(a.run(a.dispatcher(&[], false), RUN), Ok(0));
    a.done(None);
    assert_eq!(b.run(b.dispatcher(&[], false), RUN), Ok(0));
    b.done(None);
}

#[test]
fn failed_worker_ends_session_without_copying_a_join_value() {
    let services = [Service::ThreadCreate, Service::ThreadJoin];
    let s = Setup::new(false, 2, services.len(), &[0xa5; 8], |base, data, _| {
        let mut asm = Code::default();
        asm.begin();
        asm.imm(7, base + 128);
        asm.imm(6, 0);
        asm.imm(2, 0);
        asm.call(0);
        asm.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
        asm.imm(6, data);
        asm.call(1);
        asm.end();
        asm.at(128);
        asm.emit(&[0xeb, 0xfe]); // worker loops until its instruction budget ends
        asm
    });
    let limits = RunLimits {
        steps_per_thread: 256,
        ..RUN
    };
    assert_eq!(
        s.run(s.dispatcher(&services, false), limits),
        Err(Error::Limit)
    );
    s.done(Some(Error::Limit));
    assert_eq!(s.word(0), u64::from_le_bytes([0xa5; 8]));
}

#[test]
fn initialized_session_runs_constructor_services_and_propagates_a_failed_call() {
    use nw_exec::{
        init::{self, InitCaps, InitModule, Lifecycle, State},
        services::{InitializedEntry, StartupError, run_initialized_machine_session},
    };
    use nw_loader::container::{
        dynamic::Initialization,
        sparse::{ModulePlacement, Role},
    };
    let services = [Service::EventCreate, Service::EventWait];
    for native in [false, true] {
        for failure in [
            None,
            Some(Error::UnsupportedInstruction),
            Some(Error::MissingImport),
        ] {
            let s = Setup::new(native, 1, services.len(), &[0xa5; 16], |_, data, alias| {
                let mut asm = Code::default();
                asm.begin();
                asm.load_rax(alias);
                asm.emit(&[0x48, 0x89, 0xc7]); // mov rdi,rax
                asm.imm(6, 0);
                asm.call(1);
                asm.save_rax(data + 8);
                asm.end();

                asm.at(128);
                asm.begin();
                asm.imm(7, data);
                asm.imm(6, 0);
                asm.imm(2, 1);
                asm.call(0);
                match failure {
                    Some(Error::UnsupportedInstruction) => asm.emit(&[0x0f, 0x0b]), // UD2
                    Some(Error::MissingImport) => asm.call(2),
                    _ => {}
                }
                asm.end();
                asm
            });
            let records = [Initialization {
                tag: 12,
                address: s.base + 128,
                values: vec![],
            }];
            let modules = [InitModule {
                placement: ModulePlacement {
                    ordinal: 0,
                    role: Role::Main,
                    bias: 0,
                },
                needed: &[],
                records: &records,
            }];
            let mut lifecycle =
                Lifecycle::new(&modules, &s.memory, InitCaps::MAX, |_| true).unwrap();
            let actual = run_initialized_machine_session(
                &s.machine,
                &s.coordinator,
                s.dispatcher(&services, false),
                &s.pool,
                InitializedEntry {
                    entry: s.entry(),
                    lifecycle: &mut lifecycle,
                    profiles: &[Some(nw_exec::init::CallerProfile::unchecked([0; 6])); 2],
                },
                RUN,
            );
            match failure {
                None => {
                    assert_eq!(actual, Ok(0));
                    assert_eq!(lifecycle.state(), State::Initialized);
                    assert_eq!(s.word(8), 0);
                }
                Some(Error::UnsupportedInstruction) => {
                    assert!(matches!(
                        actual,
                        Err(StartupError::Initialization(init::Error::Failed(failure)))
                            if failure.error == Error::UnsupportedInstruction
                                && failure.call.target == GuestVa(s.base + 128)
                    ));
                    assert!(matches!(lifecycle.state(), State::InitFailed(_)));
                }
                Some(Error::MissingImport) => {
                    assert_eq!(actual, Err(StartupError::Execution(Error::MissingImport)));
                    assert!(matches!(lifecycle.state(), State::InitFailed(_)));
                }
                other => panic!("unexpected case: {other:?}"),
            }
            assert_ne!(s.word(0), u64::from_le_bytes([0xa5; 8]));
            if failure.is_some() {
                assert_eq!(s.word(8), u64::from_le_bytes([0xa5; 8]));
            }
            s.done(failure);
        }
    }
}

#[test]
fn session_closes_its_open_files_after_return_and_abort() {
    let services = [Service::FileOpen];
    for abort in [false, true] {
        let (_file, mounted) = HostFile::create(b"readable");
        let s = Setup::new(false, 1, services.len(), b"/app/payload\0", |_, data, _| {
            let mut asm = Code::default();
            asm.begin();
            asm.imm(7, data);
            asm.imm(6, 0);
            asm.call(0);
            asm.save_rax(data + 16);
            if abort {
                asm.call(1);
            }
            asm.end();
            asm
        });
        let kernel = s.kernel.services();
        kernel
            .mount_files("app", vec![("payload".to_owned(), mounted)])
            .unwrap();
        let other = kernel.open_file("/app/payload").unwrap();
        let baseline = kernel.open_files().unwrap();
        let result = s.run(s.dispatcher(&services, false), RUN);
        let failure = if abort {
            assert_eq!(result, Err(Error::MissingImport));
            Some(Error::MissingImport)
        } else {
            assert_eq!(result, Ok(3));
            None
        };
        s.done(failure);
        assert_eq!(s.word(16), 3);
        assert_eq!(kernel.open_files().unwrap(), baseline);
        let mut bytes = [0; 8];
        assert_eq!(kernel.read_at(other, 0, &mut bytes).unwrap(), bytes.len());
        assert_eq!(&bytes, b"readable");
        kernel.close_file(other).unwrap();
        assert_eq!(kernel.open_files().unwrap(), 0);
    }
}

#[path = "machine_services/clock.rs"]
mod posix_clock;

#[path = "machine_services/posix_files.rs"]
mod posix_files;

#[path = "machine_services/report.rs"]
mod execution_report;

#[path = "machine_services/startup_integration.rs"]
mod startup_integration;

#[path = "machine_services/static_tls.rs"]
mod static_tls;

#[path = "machine_services/process_exit.rs"]
mod process_exit;

#[path = "machine_services/memory.rs"]
mod memory_services;
#[path = "machine_services/module_lifecycle.rs"]
mod module_lifecycle;
#[path = "machine_services/thread_hook.rs"]
mod thread_hook;
#[path = "machine_services/crt_profile.rs"]
mod crt_profile;
#[path = "machine_services/queued_reads.rs"]
mod queued_reads;

#[path = "machine_services/sleep_equeue.rs"]
mod sleep_equeue;
#[path = "machine_services/first_launch.rs"]
mod first_launch;
