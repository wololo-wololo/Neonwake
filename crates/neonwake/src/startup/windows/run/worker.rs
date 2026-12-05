//! Contained worker execution and classification for `startup-run`.
use super::record::{
    CODE_BYTES, Class, ENTRY_STARTED, FIRST_REACHED, FIRST_RETIRED, INITIALIZED, NONE,
    POOL_CLEANUP, Record, STORAGE_CLEANUP, Stage, identity_ok, label_ok,
};
use super::{
    BUDGET_DEFAULT_MAX, GUARD_BYTES, HEADROOM, OBJECT_BASE, POOL_BASE, POOL_RESERVED, POOL_SLOTS,
    PROGRAM, QUIESCENCE, RUN_TIMEOUT, RUNTIME_BASE, STACK_BYTES, STOP_BASE, VM_BASE,
    VM_DIRECT_BYTES, VM_FLEXIBLE_BYTES, VM_RESERVED, WORKER_MEMORY,
};
use crate::startup::windows::{
    MAX_MODULES, PROVIDERS, Reason, SERVICE_BASE, plan_inputs_backend, providers, read_inputs,
};
use nw_exec::{
    Error as ExecError,
    init::{InitCaps, InitModule, MainOwner, Ownership, State, crt_owned_shared_preinit},
    linking::{StaticTls, TlsProfile},
    machine::Phase,
    services::{
        InitializedEntry, ReadLimits, Registry, RunLimits, Service, StartupError, StartupFailure,
        catalog::Catalog,
        vm::{Vm, VmConfig},
        waits,
    },
    startup::{self, AdmissionError, CleanupError, Profile, SessionError, StartupOwner},
    tls::{ArgBlock, EntryRequest, PoolConfig, TlsCaps, TlsLayout},
};
use nw_kernel::Kernel;
use nw_loader::container::{
    linkage::{DeclarationKind, LinkageReport, Outcome},
    sparse::{SparseProcessPlan, linked::services::Layout},
};
use nw_memory::{ByteRange, GuestVa};
use std::{ffi::OsString, io::Write, process::ExitCode, time::Instant};

pub(crate) fn worker(args: &[OsString]) -> ExitCode {
    let native = args.get(3).is_some_and(|s| s == super::ENGINE)
        && args.get(4).is_some_and(|s| s == "native");
    let limits = if native {
        nw_host::worker::require_current_native_broker_limits(WORKER_MEMORY)
    } else {
        nw_host::worker::require_current_worker_limits(WORKER_MEMORY)
    };
    if limits.is_err() {
        return ExitCode::from(2);
    }
    let parsed = (|| {
        let [main, delegate, budget, rest @ ..] = args else {
            return None;
        };
        let main = match main.to_str()? {
            "entry" => MainOwner::EntryOwnsInitFini,
            "loader" => MainOwner::Loader,
            _ => return None,
        };
        let delegate = match delegate.to_str()? {
            "reject" => false,
            "delegate" => true,
            _ => return None,
        };
        let budget: u64 = budget
            .to_str()?
            .parse()
            .ok()
            .filter(|b| (1..=BUDGET_DEFAULT_MAX).contains(b))?;
        let rest = if native { rest.get(2..)? } else { rest };
        let (gpu, rest) = match rest {
            [flag, value, rest @ ..]
                if flag == super::gpu_profile::FLAG || flag == super::gpu_profile::PRESENT_FLAG =>
            {
                (
                    super::gpu_profile::parse_flag(flag.to_str()?, value.to_str()?)?,
                    rest,
                )
            }
            rest => ([0; 14], rest),
        };
        let (cpus, rest) = match rest {
            [flag, value, rest @ ..] if flag == super::GUEST_CPUS => {
                (super::parse_cpus(value)?, rest)
            }
            rest => (0, rest),
        };
        let (system_modules, rest) = match rest {
            [flag, path, rest @ ..] if flag == super::SYSTEM_MODULES => (Some(path), rest),
            rest => (None, rest),
        };
        let (manifest, inputs) = match rest {
            [flag, manifest, inputs @ ..] if flag == PROVIDERS => (Some(manifest), inputs),
            inputs => (None, inputs),
        };
        (1..=MAX_MODULES).contains(&inputs.len()).then_some((
            main,
            delegate,
            budget,
            manifest,
            inputs,
            gpu,
            system_modules,
            cpus,
        ))
    })();
    let Some((main, delegate, budget, manifest, inputs, gpu, system_modules, cpus)) = parsed else {
        return ExitCode::from(2);
    };
    let mut record = Record::new(inputs.len(), manifest.is_some(), main, delegate, budget);
    record.gpu = gpu;
    record.guest_cpus = u64::from(cpus);
    if native {
        record.options |= super::NATIVE_BIT;
    }
    if system_modules.is_some() {
        record.options |= super::SYSTEM_MODULES_BIT;
    }
    execute(
        main,
        delegate,
        budget,
        manifest,
        system_modules,
        inputs,
        &mut record,
    );
    match std::io::stdout().write_all(&record.encode()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(1),
    }
}

fn reason_code(reason: Reason) -> &'static str {
    reason.labels().1
}

/// Module dependency edges for the initializer graph: DT_NEEDED and newer
/// module-import declarations with one exact supplied candidate module other
/// than the declaring one, in declaration order. Deferred (missing) providers
/// have no module, so no edge. O(D) for D dependency records.
fn needed_edges(plan: &SparseProcessPlan<'_>) -> Result<Vec<Vec<usize>>, &'static str> {
    let report = LinkageReport::new(plan, Default::default()).map_err(|e| match e {
        nw_loader::container::linkage::Error::Limit => "linkage-limit",
        nw_loader::container::linkage::Error::Allocation => "linkage-allocation",
        nw_loader::container::linkage::Error::MetadataInvariant => "linkage-invariant",
    })?;
    let mut edges = vec![Vec::new(); plan.modules().len()];
    for (i, d) in report.dependencies().iter().enumerate() {
        if d.outcome != Outcome::ExactCandidate {
            continue;
        }
        let declaration = &report.declarations()[d.declaration_index];
        if !matches!(
            declaration.kind,
            DeclarationKind::Needed | DeclarationKind::ModuleImport
        ) {
            continue;
        }
        let mut candidates = report.dependency_candidates(i).ok_or("linkage-invariant")?;
        let (Some(provider), None) = (candidates.next(), candidates.next()) else {
            return Err("linkage-invariant");
        };
        if provider.module_index != declaration.module_index {
            edges[declaration.module_index].push(provider.module_index);
        }
    }
    Ok(edges)
}

fn admission_code(error: startup::Error) -> String {
    use startup::Error as E;
    match error {
        E::Tls => "admission-tls".into(),
        E::Layout => "admission-layout".into(),
        E::NoCode => "admission-no-code".into(),
        E::Permission => "admission-permission".into(),
        E::SplitCode => "admission-split-code".into(),
        E::Code(e) => format!("admission-code:{}", e.code()),
        E::Entry => "admission-entry".into(),
        E::Services => "admission-services".into(),
        E::Imports => "admission-imports".into(),
        E::Parameters(_) => "admission-parameters".into(),
        E::Placement => "admission-placement".into(),
        E::Capacity => "admission-capacity".into(),
        E::Workspace => "admission-workspace".into(),
        E::Pool(_) => "admission-pool".into(),
        E::Accounting => "admission-accounting".into(),
        E::Memory(_) => "admission-memory".into(),
        E::Allocation => "admission-allocation".into(),
    }
}

fn record_cleanup(record: &mut Record, cleanup: Option<CleanupError>) {
    if let Some(cleanup) = cleanup {
        if cleanup.pool.is_some() {
            record.flags |= POOL_CLEANUP;
        }
        if cleanup.storage.is_some() {
            record.flags |= STORAGE_CLEANUP;
        }
    }
}

/// The module a lifecycle refusal names, if any; private evidence only.
fn init_module(error: &nw_exec::init::Error) -> Option<usize> {
    use nw_exec::init::Error as E;
    match *error {
        E::PreinitOwnership { module }
        | E::Dependency { module }
        | E::Unreachable { module }
        | E::Record { module }
        | E::Address { module, .. }
        | E::Memory { module, .. } => Some(module),
        nw_exec::init::Error::Failed(ref f) => Some(f.call.module),
        _ => None,
    }
}

/// `nid:library:module` of requirement `row`, for private evidence only;
/// empty when the row has no checked identity or the text is unprintable.
/// Rebuilds the linkage report once, after the run. O(report).
fn row_identity(plan: &SparseProcessPlan<'_>, row: usize) -> String {
    let Ok(report) = LinkageReport::new(plan, Default::default()) else {
        return String::new();
    };
    let Some(identity) = report.symbols().get(row).and_then(|r| r.identity) else {
        return String::new();
    };
    let text = [identity.nid, identity.library, identity.module]
        .iter()
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect::<Vec<_>>()
        .join(":");
    if identity_ok(&text) {
        text
    } else {
        String::new()
    }
}

fn phase_label(phase: Phase) -> &'static str {
    match phase {
        Phase::Admission => "admission",
        Phase::Safepoint => "safepoint",
        Phase::Fetch => "fetch",
        Phase::Decode => "decode",
        Phase::Instruction => "instruction",
        Phase::Import => "import",
        Phase::ServiceReply => "service-reply",
        Phase::CallbackEntry => "callback-entry",
        Phase::CallbackReturn => "callback-return",
        Phase::EntryReturn => "entry-return",
        Phase::ThreadExit => "thread-exit",
        Phase::Budget => "budget",
    }
}

/// Module ordinal and module-relative offset of a guest address inside a
/// module's owned pages, or `(NONE, NONE)`. O(M + P).
fn locate(plan: &SparseProcessPlan<'_>, address: GuestVa) -> (u64, u64) {
    for (m, module) in plan.modules().iter().enumerate() {
        let bias = module.layout().placement().bias;
        if module
            .layout()
            .pages()
            .iter()
            .any(|r| r.start <= address.0 && address.0 < r.end)
        {
            return (m as u64, address.0 - bias);
        }
    }
    (NONE, NONE)
}

fn execute(
    main: MainOwner,
    delegate: bool,
    budget: u64,
    manifest: Option<&OsString>,
    system_modules: Option<&OsString>,
    inputs: &[OsString],
    record: &mut Record,
) {
    record.stage = Stage::Providers;
    // An empty catalog when no manifest is supplied: nothing is covered.
    let catalog = match manifest {
        Some(path) => providers(path.as_os_str(), Some(&OsString::from(PROGRAM)), &mut false),
        None => Registry::new(&[])
            .ok()
            .and_then(|r| Catalog::new(r, &[], &[], &[], &[], 1 << 20).ok())
            .ok_or(Reason::CatalogRefused),
    };
    let catalog = match catalog {
        Ok(catalog) => catalog,
        Err(reason) => return record.refuse(Stage::Providers, reason_code(reason)),
    };
    let buffers = match read_inputs(inputs, &mut record.counts[1]) {
        Ok(buffers) => buffers,
        Err(reason) => return record.refuse(Stage::Input, reason_code(reason)),
    };
    let backend = if record.options & super::NATIVE_BIT != 0 {
        nw_memory::Backend::Host
    } else {
        nw_memory::Backend::Model
    };
    let plan = match plan_inputs_backend(&buffers, HEADROOM, backend) {
        Ok(plan) => plan,
        Err(reason) => return record.refuse(Stage::Plan, reason_code(reason)),
    };
    let needed = match needed_edges(&plan) {
        Ok(needed) => needed,
        Err(code) => return record.refuse(Stage::Plan, code),
    };
    let layout = match ByteRange::new(GuestVa(POOL_BASE), POOL_RESERVED)
        .ok()
        .and_then(|pool| {
            Layout::with_deferred_stops(
                GuestVa(SERVICE_BASE),
                &[
                    pool,
                    ByteRange::new(GuestVa(VM_BASE), VM_RESERVED).ok()?,
                    ByteRange::new(
                        GuestVa(RUNTIME_BASE),
                        nw_loader::container::sparse::LAYOUT_PAGE,
                    )
                    .ok()?,
                ],
                GuestVa(STOP_BASE),
            )
            .and_then(|layout| layout.with_objects(GuestVa(OBJECT_BASE)))
            .ok()
        }) {
        Some(layout) => layout,
        None => return record.refuse(Stage::Link, "services-refused"),
    };
    let image = match plan.link_diagnostic_with_services(
        Default::default(),
        StaticTls::new(
            TlsLayout::FREEBSD_AMD64,
            TlsCaps::MAX,
            TlsProfile::CommonSubset,
        ),
        catalog,
        layout,
    ) {
        Ok(image) => image,
        Err(error) => {
            if error.cleanup.is_some() {
                record.flags |= STORAGE_CLEANUP;
            }
            return record.refuse(
                Stage::Link,
                reason_code(crate::startup::windows::link_reason(error.cause)),
            );
        }
    };
    record.counts[2] = image.usage().deferred_dependencies as u64;
    record.counts[3] = image.usage().deferred_entries as u64;
    let profile = Profile::new(PoolConfig {
        base: GuestVa(POOL_BASE),
        slots: POOL_SLOTS,
        stack_bytes: STACK_BYTES,
        guard_bytes: GUARD_BYTES,
    });
    let mut owner = match StartupOwner::admit(image, profile) {
        Ok(owner) => owner,
        Err(AdmissionError { cause, cleanup }) => {
            record_cleanup(record, cleanup);
            return record.refuse(Stage::Admission, admission_code(cause));
        }
    };
    if record.options & super::NATIVE_BIT != 0 {
        let configured = owner
            .enable_native(nw_exec::machine::NativeConfig {
                process_memory: WORKER_MEMORY,
                block_timeout: std::time::Duration::from_secs(2),
            })
            .ok();
        if configured.is_none() {
            record_cleanup(record, owner.close().err());
            return record.refuse(Stage::Admission, "native-configuration");
        }
    }
    record.counts[4] = owner.deferred_imports() as u64;
    record.counts[5] = owner.services().len() as u64;
    let accounting = owner.accounting();
    record.counts[10] = accounting.code_ranges as u64;
    record.counts[11] = accounting.code_bytes;
    record.counts[12] = accounting.stack_bytes;
    record.counts[13] = accounting.tls_bytes;
    let outcome = run_owned(
        &mut owner,
        main,
        delegate,
        budget,
        &needed,
        system_modules,
        record,
    );
    record.native = owner.native_counts();
    let cleanup = owner.close().err();
    record_cleanup(record, cleanup);
    if let Err((stage, code)) = outcome {
        record.refuse(stage, code);
    }
}

/// Lifecycle, dispatcher and the single run on an admitted owner. A refusal
/// before the run is returned; the caller closes the owner on every path.
fn run_owned(
    owner: &mut StartupOwner<'_>,
    main: MainOwner,
    delegate: bool,
    budget: u64,
    needed: &[Vec<usize>],
    system_modules: Option<&OsString>,
    record: &mut Record,
) -> Result<(), (Stage, String)> {
    // By default every shared module with a nonempty preinit array hands it
    // to its own DT_INIT (docs/PREINIT_OWNERSHIP.md). The lifecycle refuses a
    // missing DT_INIT, and the run fails an owner that does not read every
    // slot. `reject` keeps the strict refusal.
    let plan = owner.image().plan();
    let modules: Vec<_> = plan
        .modules()
        .iter()
        .zip(needed)
        .map(|(m, needed)| InitModule {
            placement: m.layout().placement(),
            needed,
            records: m.metadata().initialization(),
        })
        .collect();
    let shared = if delegate {
        crt_owned_shared_preinit(&modules)
    } else {
        Vec::new()
    };
    let lifecycle = owner.lifecycle(
        &modules,
        InitCaps::MAX,
        Ownership {
            main,
            shared_preinit: &shared,
        },
    );
    let mut lifecycle = lifecycle.map_err(|e| {
        record.private[2] = init_module(&e).map_or(NONE, |m| m as u64);
        (Stage::Lifecycle, e.code().to_owned())
    })?;
    record.delegated = shared.len() as u8;
    record.counts[6] = lifecycle.init_calls().len() as u64;
    let first = lifecycle
        .init_calls()
        .first()
        .map_or(owner.entry(), |call| call.target);
    let (module, offset) = locate(owner.image().plan(), first);
    record.private[0] = module;
    record.private[1] = offset;
    if owner.services().contains(&Service::HeapTraceInfo) {
        owner
            .prepare_heap_trace(GuestVa(RUNTIME_BASE))
            .map_err(|e| (Stage::Dispatcher, e.code().to_owned()))?;
    }
    let vm = Vm::new(
        owner.memory().clone(),
        VmConfig {
            direct_size: VM_DIRECT_BYTES,
            flexible_size: VM_FLEXIBLE_BYTES,
            arena: GuestVa(VM_BASE),
            arena_len: VM_RESERVED,
        },
    )
    .map_err(|error| (Stage::Dispatcher, ExecError::from(error).code().to_owned()))?;
    let table = system_modules
        .map(|path| {
            let bytes = crate::startup::windows::read_manifest(path.as_os_str())
                .map_err(|e| (Stage::Dispatcher, reason_code(e).to_owned()))?;
            nw_exec::services::manifest::parse_system_modules(
                bytes.leak(),
                owner.image().service_resolver(),
            )
            .map_err(|e| (Stage::Dispatcher, e.code().to_owned()))
        })
        .transpose()?;
    let kernel = Kernel::new(false);
    let clock = super::host_services::clock(kernel.services())
        .map_err(|code| (Stage::Dispatcher, code.to_owned()))?;
    if record.guest_cpus != 0 {
        let topology = nw_exec::coordinator::CpuTopology::new(record.guest_cpus as u8)
            .map_err(|e| (Stage::Dispatcher, e.code().to_owned()))?;
        owner
            .set_cpu_topology(topology)
            .map_err(|e| (Stage::Dispatcher, e.code().to_owned()))?;
    }
    let mut dispatcher = owner
        .dispatcher(
            kernel.services(),
            clock,
            waits::Limits::DEFAULT,
            ReadLimits {
                sync_max: 0,
                slice: 4096,
                workers: 1,
                buffers: 2,
            },
        )
        .map_err(|e| {
            (
                Stage::Dispatcher,
                match e {
                    SessionError::Coordinator(e) => format!("coordinator:{}", e.code()),
                    SessionError::Dispatch(e) => e.code().to_owned(),
                },
            )
        })?
        .with_memory(vm);
    if let Some(table) = table {
        dispatcher
            .attach_system_modules(owner.image().service_resolver(), table)
            .map_err(|e| (Stage::Dispatcher, e.code().to_owned()))?;
    }
    dispatcher
        .install_entropy(Box::new(super::host_services::HostEntropy))
        .map_err(|error| (Stage::Dispatcher, error.code().to_owned()))?;
    let capture = super::gpu_profile::install(&mut dispatcher, owner.memory(), &mut record.gpu)
        .map_err(|code| (Stage::Dispatcher, code.to_owned()))?;
    let argv: [&[u8]; 1] = [PROGRAM.as_bytes()];
    let entry = EntryRequest::freebsd_amd64_process(
        owner.entry(),
        ArgBlock {
            argv: &argv,
            envp: &[],
            auxv: &[],
        },
        0,
    );
    record.stage = Stage::Run;
    let started = Instant::now();
    let result = owner.run_initialized(
        dispatcher,
        InitializedEntry::authored(
            entry,
            &mut lifecycle,
            &[Some(nw_exec::init::CallerProfile::unchecked([0; 6])); MAX_MODULES],
        ),
        RunLimits {
            steps_per_thread: budget,
            timeout: RUN_TIMEOUT,
            quiescence_timeout: QUIESCENCE,
        },
    );
    capture.record(&mut record.gpu);
    record.counts[15] = started.elapsed().as_millis() as u64;
    let initialized = matches!(lifecycle.state(), State::Initialized);
    record.counts[7] = completed_calls(&lifecycle) as u64;
    if initialized {
        record.flags |= INITIALIZED;
    }
    classify(owner, &result, initialized, record);
    Ok(())
}

/// Loader-owned initializer calls that returned. Calls finish in order, so a
/// failed call's position is the number before it. A module without calls
/// completes without running anything, so modules are not counted. O(C).
fn completed_calls(lifecycle: &nw_exec::init::Lifecycle) -> usize {
    match lifecycle.state() {
        State::Initialized => lifecycle.init_calls().len(),
        State::InitFailed(failure) => lifecycle
            .init_calls()
            .iter()
            .position(|call| *call == failure.call)
            .unwrap_or(0),
        _ => 0,
    }
}

/// Progress flags from measured evidence only. A completed initializer call
/// retired at least its return (admitted constructor targets are code, never
/// imports). The entry started only when initialization completed and the
/// entry's own execution produced guest evidence; a host setup failure after
/// initialization carries none.
fn progress(
    completed_calls: u64,
    initialized: bool,
    entry_failure: bool,
    steps: Option<u64>,
) -> u8 {
    let mut flags = 0;
    if steps.is_some() || completed_calls > 0 {
        flags |= FIRST_REACHED;
    }
    if steps.is_some_and(|s| s > 0) || completed_calls > 0 {
        flags |= FIRST_RETIRED;
    }
    if initialized && entry_failure && steps.is_some() {
        flags |= ENTRY_STARTED;
    }
    flags
}

fn classify(
    owner: &StartupOwner<'_>,
    result: &Result<nw_exec::machine::Summary, StartupFailure>,
    initialized: bool,
    record: &mut Record,
) {
    let plan = owner.image().plan();
    match result {
        Ok(summary) => {
            record.class = Class::EntryReturned;
            record.code = "entry-returned".into();
            record.phase = "entry-return".into();
            record.counts[8] = summary.steps;
            record.counts[9] = summary.budget_used;
            record.flags |= FIRST_REACHED | FIRST_RETIRED | ENTRY_STARTED;
        }
        Err(failure) => {
            // An initializer's own execution error keeps its code, marked as
            // an initializer stop; other lifecycle errors keep theirs.
            record.code = match &failure.cause {
                StartupError::Initialization(nw_exec::init::Error::Failed(f)) => {
                    format!("init:{}", f.error.code())
                }
                cause => cause.to_string(),
            };
            let execution = failure.execution.as_ref().map(|g| &g.failure);
            // Setup, the first safepoint and a zero-budget entry can fail
            // before a fetch. A retired instruction or the immediate
            // fetch/decode/instruction phase supplies guest evidence.
            record.flags |= progress(
                record.counts[7],
                initialized,
                matches!(failure.cause, StartupError::Execution(_)),
                execution
                    .filter(|f| {
                        f.steps != 0
                            || matches!(f.phase, Phase::Fetch | Phase::Decode | Phase::Instruction)
                    })
                    .map(|f| f.steps),
            );
            if let Some(f) = execution {
                record.import_call = f.import_call.as_deref().copied();
                record.phase = phase_label(f.phase).into();
                record.counts[8] = f.steps;
                record.counts[9] = f.budget_used;
                let (module, offset) = locate(plan, f.pc);
                record.private[2] = if module == NONE
                    && let StartupError::Initialization(ref e) = failure.cause
                {
                    init_module(e).map_or(NONE, |m| m as u64)
                } else {
                    module
                };
                record.private[3] = offset;
                record.class = match (f.error, f.phase) {
                    (ExecError::MissingImport, Phase::Import) => {
                        if let Some(row) = owner.image().deferred_row(f.pc) {
                            if let Some((m, s)) = owner.image().row_symbol(row) {
                                record.private[4] = m as u64;
                                record.private[5] = s as u64;
                            }
                            record.identity = row_identity(plan, row);
                            Class::DeferredImport
                        } else if matches!(failure.cause, StartupError::Initialization(_)) {
                            Class::Initializer
                        } else {
                            Class::Execution
                        }
                    }
                    (ExecError::UnsupportedInstruction, _) => Class::UnsupportedInstruction,
                    (ExecError::Memory(_), _) => Class::MemoryFault,
                    (ExecError::Limit, Phase::Budget) => Class::Budget,
                    _ if matches!(failure.cause, StartupError::Initialization(_)) => {
                        Class::Initializer
                    }
                    _ => Class::Execution,
                };
            } else {
                record.class = match failure.cause {
                    StartupError::Execution(ExecError::Limit) => Class::RunLimit,
                    StartupError::Initialization(_) => Class::Initializer,
                    StartupError::Execution(_) => Class::Execution,
                };
            }
        }
    }
    if !label_ok(&record.code, CODE_BYTES) {
        record.code = "unlabelled-stop".into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_flags_follow_measured_calls_and_steps_only() {
        // No initializer calls (a module without them completes vacuously) and
        // an entry refused at its first instruction: reached, not retired.
        assert_eq!(
            progress(0, true, true, Some(0)),
            FIRST_REACHED | ENTRY_STARTED
        );
        // An earlier call returned, a later one failed at its first instruction.
        assert_eq!(
            progress(1, false, false, Some(0)),
            FIRST_REACHED | FIRST_RETIRED
        );
        // A run limit with no guest evidence and nothing completed.
        assert_eq!(progress(0, false, false, None), 0);
        // A host failure after initialization: no entry evidence.
        assert_eq!(progress(2, true, true, None), FIRST_REACHED | FIRST_RETIRED);
        assert_eq!(
            progress(0, true, true, Some(3)),
            FIRST_REACHED | FIRST_RETIRED | ENTRY_STARTED
        );
        // An initializer's own failure never marks the entry.
        assert_eq!(
            progress(0, true, false, Some(3)),
            FIRST_REACHED | FIRST_RETIRED
        );
    }
}
