//! Authored #143 fixtures: one retained owner from linking into a session.
//! Independently built containers and oracles; no private input.
use nw_exec::{
    Error,
    init::{InitCaps, InitModule},
    linking::{StaticTls, TlsProfile},
    services::{
        InitializedEntry, ProviderKey, ReadLimits, Registry, RunLimits, Service,
        catalog::{Catalog, Coverage},
        waits::Limits,
    },
    startup::{
        AdmissionError, CleanupError, CodeLimits, Error as AdmitError, LinkedImage, ParameterError,
        Preview, PreviewGate, Profile, RelocatedField, StartupOwner,
    },
    tls::{Arg, EntryKind, EntryRequest, PoolConfig, TlsCaps, TlsLayout},
};
use nw_kernel::{GuestClock, Kernel};
use nw_loader::container::{
    Container,
    parameters::Kind,
    sparse::{
        LAYOUT_PAGE, ModuleInput, ModulePlacement, Role, SparseProcessPlan,
        linked::services::Layout,
    },
    test_fixtures::*,
};
use nw_memory::{Backend, ByteRange, GuestVa, Protection};
use std::{num::NonZeroU64, time::Duration};

const BIAS: u64 = 0x2_0000_0000;
const POOL: u64 = 0x3_0000_0000;
const RESERVED: u64 = 16 << 20;
const SERVICE_BASE: u64 = 0x1000_0000;
const HEAD: usize = 24;
const MAGIC: u32 = 0x1357_9bdf;
const REVISION: u32 = 3;
const SDK: u64 = 0x0123_4567_89ab_cdef;
const ADDENDS: [i64; 2] = [0x8000, 0x18010];
const RUN: RunLimits = RunLimits {
    steps_per_thread: 10_000,
    timeout: Duration::from_secs(5),
    quiescence_timeout: Duration::from_secs(5),
};
const NIDS: [&[u8]; 7] = [
    b"ABCDEFGHIJK",
    b"BCDEFGHIJKL",
    b"CDEFGHIJKLM",
    b"DEFGHIJKLMN",
    b"EFGHIJKLMNO",
    b"FGHIJKLMNOP",
    b"GHIJKLMNOPQ",
];

/// The files family, one scope; NIDS[1] is FileClose.
fn catalog() -> Catalog {
    let catalog: Vec<_> = Service::ALL[..7].iter().copied().zip(NIDS).collect();
    assert_eq!(catalog[1].0, Service::FileClose);
    catalog_of(&catalog)
}

/// One scope binding each NID to its service. Every family must be complete.
fn catalog_of(services: &[(Service, &'static [u8])]) -> Catalog {
    let pairs: Vec<_> = services
        .iter()
        .map(|&(s, nid)| {
            (
                ProviderKey {
                    module: b"module",
                    library: b"library",
                    nid,
                    module_version: 0x102,
                    library_version: 7,
                },
                s,
            )
        })
        .collect();
    let providers: Vec<_> = pairs.iter().map(|(k, s)| s.provider(*k)).collect();
    Catalog::new(
        Registry::new(&providers).unwrap(),
        &pairs,
        &[Coverage {
            module: b"module",
            version: 0x102,
        }],
        &[],
        &[],
        1 << 20,
    )
    .unwrap()
}

fn tls() -> StaticTls {
    StaticTls::new(
        TlsLayout::FREEBSD_AMD64,
        TlsCaps::MAX,
        TlsProfile::CommonSubset,
    )
}

fn pool(base: u64) -> PoolConfig {
    PoolConfig {
        base: GuestVa(base),
        slots: 2,
        stack_bytes: LAYOUT_PAGE,
        guard_bytes: LAYOUT_PAGE,
    }
}

/// Main: TLS, two RELATIVE fields inside a process envelope, then a DTPMOD64
/// slot and a FileClose JUMP_SLOT outside it.
fn spec() -> Spec {
    let mut spec = Spec::importer();
    spec.attrs.clear();
    spec.tls = true;
    spec.symbols[0].name = b"BCDEFGHIJKL#B#C".to_vec();
    spec.relocs = vec![(8, 0), (8, 0), (16, 0), (7, 1)];
    spec
}

fn head() -> Vec<u8> {
    let mut head = Vec::new();
    head.extend_from_slice(&MAGIC.to_le_bytes());
    head.extend_from_slice(&REVISION.to_le_bytes());
    head.extend_from_slice(&SDK.to_le_bytes());
    head.extend_from_slice(&[0xa5; HEAD - 16]);
    head
}

fn extras(code: Vec<u8>) -> Extras {
    Extras {
        code,
        code_flags: None,
        envelope: Some(Envelope {
            kind: 0x6100_0001,
            head: head(),
            fields: 2,
            extra: 0,
            repeat: 0,
        }),
        seal_envelope: true,
        // A zero-filled code tail, which is never admitted code.
        code_tail: 64,
        data_tail: 0,
        code_relro: None,
        fill: 0,
    }
}

/// `sub rsp,8; mov rcx,slot; mov rax,[rcx]; mov rdi,12345; call rax;
/// add rsp,8; ret`: FileClose of a never-opened descriptor through the
/// relocated JUMP_SLOT.
fn code(slot: u64) -> Vec<u8> {
    let mut c = vec![0x48, 0x83, 0xec, 8, 0x48, 0xb9];
    c.extend_from_slice(&slot.to_le_bytes());
    c.extend_from_slice(&[0x48, 0x8b, 0x01, 0x48, 0xbf]);
    c.extend_from_slice(&12345u64.to_le_bytes());
    c.extend_from_slice(&[0xff, 0xd0, 0x48, 0x83, 0xc4, 8, 0xc3]);
    c
}

fn plan_with<'a>(inputs: &'a [Vec<u8>], bias: u64, headroom: usize) -> SparseProcessPlan<'a> {
    let modules: Vec<_> = inputs
        .iter()
        .enumerate()
        .map(|(i, bytes)| ModuleInput {
            bytes,
            placement: ModulePlacement {
                ordinal: 7 + i,
                role: if i == 0 { Role::Main } else { Role::Shared },
                bias: bias + (i as u64) * 0x4000_0000,
            },
        })
        .collect();
    SparseProcessPlan::new(&modules, Backend::Model, Default::default())
        .unwrap()
        .with_memory_headroom(headroom)
        .unwrap()
}

/// Relocation targets in module coordinates, from an authored build whose
/// code has the final length.
fn targets(extras: &Extras) -> Vec<u64> {
    let inputs = vec![bytes_with(&spec(), Role::Main, &ADDENDS, extras)];
    let plan = plan_with(&inputs, BIAS, 0);
    plan.modules()[0]
        .metadata()
        .relocations()
        .iter()
        .map(|r| r.target)
        .collect()
}

struct Fixture {
    inputs: Vec<Vec<u8>>,
    targets: Vec<u64>,
}
impl Fixture {
    fn new(mut extras: Extras) -> Self {
        let placeholder = code(0);
        if extras.code.is_empty() {
            extras.code = placeholder.clone();
        }
        let targets = targets(&extras);
        if extras.code == placeholder {
            extras.code = code(BIAS + targets[3]);
        }
        Self {
            inputs: vec![bytes_with(&spec(), Role::Main, &ADDENDS, &extras)],
            targets,
        }
    }
    fn link(&self, headroom: usize, reserved: &[ByteRange]) -> LinkedImage<'_> {
        self.link_with(headroom, reserved, catalog())
    }
    fn link_with(
        &self,
        headroom: usize,
        reserved: &[ByteRange],
        catalog: Catalog,
    ) -> LinkedImage<'_> {
        plan_with(&self.inputs, BIAS, headroom)
            .link_diagnostic_with_services(
                Default::default(),
                tls(),
                catalog,
                Layout::new(GuestVa(SERVICE_BASE), reserved).unwrap(),
            )
            .unwrap()
    }
    fn image(&self) -> LinkedImage<'_> {
        self.link(1 << 20, &[reservation()])
    }
    fn owner(&self) -> StartupOwner<'_> {
        StartupOwner::admit(self.image(), Profile::new(pool(POOL))).unwrap()
    }
    /// Envelope start: the first field minus the size word and the head.
    fn envelope(&self) -> u64 {
        BIAS + self.targets[0] - 8 - HEAD as u64
    }
}

fn reservation() -> ByteRange {
    ByteRange::new(GuestVa(POOL), RESERVED).unwrap()
}

fn entry(target: GuestVa) -> EntryRequest<'static> {
    EntryRequest {
        target,
        kind: EntryKind::Call,
        args: [Arg::Value(0); 6],
        block: None,
    }
}

fn dispatcher(owner: &mut StartupOwner<'_>, kernel: &Kernel) -> nw_exec::services::Dispatcher {
    owner
        .dispatcher(
            kernel.services(),
            GuestClock::new(kernel.services(), NonZeroU64::new(1_000_000_000).unwrap()),
            Limits::DEFAULT,
            ReadLimits {
                sync_max: 0,
                slice: 4096,
                workers: 1,
                buffers: 2,
            },
        )
        .unwrap()
}

fn word(owner: &StartupOwner<'_>, address: u64) -> u64 {
    let mut bytes = [0; 8];
    owner.read(GuestVa(address), &mut bytes).unwrap();
    u64::from_le_bytes(bytes)
}

const ALIAS: u64 = 0x5_0000_0000;

/// Links, then maps a second read-only view of the envelope's backing at
/// `ALIAS` (same in-page offset) before admission freezes the space. Returns
/// the owner and the alias address of the envelope.
fn owner_with_alias(fixture: &Fixture) -> (StartupOwner<'_>, u64) {
    let image = fixture.image();
    let envelope = fixture.envelope();
    let view = image
        .segments()
        .iter()
        .find(|s| {
            s.mapping.range().start().0 <= envelope
                && envelope < s.mapping.range().start().0 + s.mapping.range().len()
        })
        .unwrap();
    let start = view.mapping.range().start().0;
    let alias = ALIAS + (start & (LAYOUT_PAGE - 1));
    image
        .memory()
        .map(
            ByteRange::new(GuestVa(alias), view.mapping.range().len()).unwrap(),
            view.backing,
            view.backing_offset as u64,
            Protection::Read,
        )
        .unwrap();
    let owner = StartupOwner::admit(image, Profile::new(pool(POOL))).unwrap();
    (owner, alias + (envelope - start))
}

fn refusal(result: Result<StartupOwner<'_>, AdmissionError>) -> AdmissionError {
    result.map(|_| ()).unwrap_err()
}

#[test]
fn one_owner_runs_its_catalog_service_through_the_relocated_slot_at_a_nonzero_bias() {
    let fixture = Fixture::new(extras(Vec::new()));
    let code_len = code(0).len() as u64;
    let mut owner = fixture.owner();
    assert_eq!(owner.entry(), GuestVa(BIAS + 0x8000));
    let accounting = owner.accounting();
    assert_eq!(
        (accounting.code_ranges, accounting.code_bytes),
        (1, code_len)
    );
    // Two slots, each one 16 KiB stack and one page-rounded TLS block page.
    assert_eq!(accounting.stack_bytes, 2 * LAYOUT_PAGE);
    assert_eq!(accounting.tls_bytes, 2 * LAYOUT_PAGE);
    assert_eq!(
        accounting.headroom_bytes,
        (1 << 20) - 4 * LAYOUT_PAGE as usize
    );
    assert_eq!(owner.services(), &[Service::FileClose]);
    // DTPMOD64 for the current module wrote the minted identity's index.
    let id = owner.tls_module_id(0).unwrap();
    assert_eq!(
        word(&owner, BIAS + fixture.targets[2]),
        u64::from(id.index())
    );
    let kernel = Kernel::new(false);
    let dispatcher = dispatcher(&mut owner, &kernel);
    let summary = owner.run(dispatcher, &entry(owner.entry()), RUN).unwrap();
    assert_eq!(summary.value, (-9i64) as u64, "EBADF from FileClose");
    assert_eq!(
        summary.steps, 7,
        "seven guest instructions; the service is not one"
    );
    assert_eq!(owner.pool().lock().unwrap().running(), 0);
    owner.close().unwrap();
}

#[test]
fn the_pool_owns_the_exact_plan_generation_that_relocation_used() {
    let fixture = Fixture::new(extras(Vec::new()));
    let owner = fixture.owner();
    let id = owner.tls_module_id(0).unwrap();
    {
        let mut pool = owner.pool().lock().unwrap();
        assert_eq!(pool.plan().generation(), id.generation());
        assert!(pool.plan().tp_offset(id).is_ok());
        // Before the session epoch, a started thread block is written directly:
        // its DTV generation word is the relocation's generation.
        let dtv = pool.plan().dtv_offset().unwrap();
        let block = pool.start().unwrap();
        assert_eq!(word(&owner, block.block().start().0 + dtv), id.generation());
        pool.exit(block).unwrap();
    }
    // The same inputs linked again mint a different generation.
    let other = fixture.image();
    let stale = other.tls_resolver().module_id(0).unwrap();
    assert_ne!(stale.generation(), id.generation());
    assert_eq!(
        owner.pool().lock().unwrap().plan().tp_offset(stale),
        Err(nw_exec::tls::Error::StaleModule)
    );
    other.close().unwrap();
    owner.close().unwrap();
}

#[test]
fn relocated_parameter_fields_keep_their_backing_identity_and_final_permission() {
    let fixture = Fixture::new(extras(Vec::new()));
    let (mut owner, alias_at) = owner_with_alias(&fixture);
    assert_eq!(owner.parameters().len(), 1);
    let p = owner.process_parameters().unwrap();
    assert_eq!(p.kind(), Kind::Process);
    assert_eq!(p.module(), 0);
    let size = 8 + HEAD as u64 + 16;
    assert_eq!(
        p.range(),
        ByteRange::new(GuestVa(fixture.envelope()), size).unwrap()
    );
    assert_eq!(
        (p.raw_magic(), p.raw_revision(), p.raw_sdk_version()),
        (MAGIC, REVISION, SDK)
    );
    let offset = 8 + HEAD as u32;
    assert_eq!(
        p.relocated_fields(),
        &[
            RelocatedField { offset, kind: 8 },
            RelocatedField {
                offset: offset + 8,
                kind: 8
            }
        ]
    );
    // RELRO sealed the envelope after its relocations were written.
    assert_eq!(p.protection(), Protection::Read);
    assert_eq!(owner.memory().protection(p.mapping()), Ok(Protection::Read));
    assert_eq!(
        owner.memory().write_exact(p.range().start(), &[0]),
        Err(nw_memory::Error::Permission)
    );
    // Before the session epoch the owner reads storage directly.
    let mut before = vec![0; size as usize];
    owner.read_parameter(p, 0, &mut before).unwrap();
    let p = p.clone();
    let kernel = Kernel::new(false);
    let _dispatcher = dispatcher(&mut owner, &kernel);
    // The started coordinator's epoch owns the frozen space: plain copies are
    // Busy, and a guest write to the sealed envelope is refused.
    let mut plain = [0; 8];
    assert_eq!(
        owner.memory().read_exact(p.range().start(), &mut plain),
        Err(nw_memory::Error::Busy)
    );
    let mut participant = owner.coordinator().unwrap().enter().unwrap();
    let refused = participant.write(p.range().start(), &[0]);
    participant.exit();
    assert!(refused.is_err(), "{refused:?}");
    // Relocated values (B + A) through the owner's checked epoch and through a
    // second view of the same backing: one canonical backing identity.
    let mut bytes = vec![0; size as usize];
    owner.read_parameter(&p, 0, &mut bytes).unwrap();
    assert_eq!(bytes, before);
    assert_eq!(u64::from_le_bytes(bytes[..8].try_into().unwrap()), size);
    for (i, addend) in ADDENDS.iter().enumerate() {
        let at = offset as usize + 8 * i;
        let value = u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        assert_eq!(value, BIAS + *addend as u64);
    }
    assert_eq!(&bytes[32 - HEAD + 16..32], &[0xa5; HEAD - 16]);
    let mut alias = vec![0; size as usize];
    owner.read(GuestVa(alias_at), &mut alias).unwrap();
    assert_eq!(alias, bytes);
    let (backing, offset_in_backing) = p.backing();
    drop(_dispatcher);
    let view = owner
        .image()
        .segments()
        .iter()
        .find(|s| s.mapping == p.mapping())
        .unwrap();
    assert_eq!(view.backing, backing);
    assert_eq!(
        offset_in_backing,
        view.backing_offset + (p.range().start().0 - p.mapping().range().start().0) as usize
    );
    let mut short = [0; 8];
    assert_eq!(
        owner.read_parameter(&p, size - 4, &mut short),
        Err(Error::Range)
    );
    owner.close().unwrap();
}

#[test]
fn an_unsealed_envelope_keeps_its_writable_permission_and_opaque_bytes() {
    let mut extras = extras(Vec::new());
    extras.seal_envelope = false;
    let fixture = Fixture::new(extras);
    let (mut owner, alias_at) = owner_with_alias(&fixture);
    let p = owner.process_parameters().unwrap().clone();
    assert_eq!(p.protection(), Protection::ReadWrite);
    let kernel = Kernel::new(false);
    let _dispatcher = dispatcher(&mut owner, &kernel);
    // A guest write to an opaque byte is visible through the owner and the
    // second view: reads are live canonical bytes, not a snapshot.
    let mut participant = owner.coordinator().unwrap().enter().unwrap();
    participant
        .write(GuestVa(p.range().start().0 + 24), &[0x5a; 8])
        .unwrap();
    participant.exit();
    let mut live = [0; 8];
    owner.read_parameter(&p, 24, &mut live).unwrap();
    assert_eq!(live, [0x5a; 8]);
    owner.read(GuestVa(alias_at + 24), &mut live).unwrap();
    assert_eq!(live, [0x5a; 8]);
    drop(_dispatcher);
    owner.close().unwrap();
}

#[test]
fn parameter_envelopes_refuse_relocated_prefixes_straddles_and_bad_extents() {
    let short_head = |len: usize| {
        let mut e = extras(Vec::new());
        e.envelope.as_mut().unwrap().head.truncate(len);
        e
    };
    // A field at offset 16 overlaps the typed prefix.
    let fixture = Fixture::new(short_head(8));
    assert_eq!(
        refusal(StartupOwner::admit(
            fixture.image(),
            Profile::new(pool(POOL))
        )),
        AdmissionError {
            cause: AdmitError::Parameters(ParameterError::RelocatedPrefix),
            cleanup: None
        }
    );
    // Rewrite the size word: four bytes short (the last field straddles) and
    // beyond the declared memory size.
    let fixture = Fixture::new(extras(Vec::new()));
    let envelope = fixture.envelope() - BIAS;
    let size = 8 + HEAD as u64 + 16;
    for (word, expected) in [
        (size - 4, ParameterError::Straddle),
        (size + 8, ParameterError::Extent),
        (23, ParameterError::Extent),
    ] {
        let mut inputs = fixture.inputs.clone();
        data_write(&mut inputs[0], envelope, word);
        let changed = Fixture {
            inputs,
            targets: fixture.targets.clone(),
        };
        assert_eq!(
            refusal(StartupOwner::admit(
                changed.image(),
                Profile::new(pool(POOL))
            ))
            .cause,
            AdmitError::Parameters(expected),
            "{word}"
        );
    }
    // Unsealed, the data view holds the larger word, so only the declared
    // memory size refuses it.
    let mut unsealed = extras(Vec::new());
    unsealed.seal_envelope = false;
    let fixture = Fixture::new(unsealed.clone());
    let mut inputs = fixture.inputs.clone();
    data_write(&mut inputs[0], envelope, size + 8);
    let changed = Fixture {
        inputs,
        targets: fixture.targets.clone(),
    };
    assert_eq!(
        refusal(StartupOwner::admit(
            changed.image(),
            Profile::new(pool(POOL))
        ))
        .cause,
        AdmitError::Parameters(ParameterError::Extent)
    );
    // An envelope reaching into the data LOAD's zero-filled tail is refused
    // even though the view and the declared memory size hold it.
    unsealed.data_tail = 4096;
    unsealed.envelope.as_mut().unwrap().extra = 4096;
    let fixture = Fixture::new(unsealed);
    let plan = plan_with(&fixture.inputs, BIAS, 0);
    let data = plan.modules()[0]
        .layout()
        .segments()
        .iter()
        .find(|s| s.declared_flags() == 6)
        .unwrap();
    let file = data.file_range();
    let initialized_end = data.range().start().0 + (file.end - file.start);
    assert!(data.range().len() > file.end - file.start);
    let mut inputs = fixture.inputs.clone();
    data_write(
        &mut inputs[0],
        envelope,
        initialized_end + 8 - fixture.envelope(),
    );
    drop(plan);
    let changed = Fixture {
        inputs,
        targets: fixture.targets.clone(),
    };
    assert_eq!(
        refusal(StartupOwner::admit(
            changed.image(),
            Profile::new(pool(POOL))
        ))
        .cause,
        AdmitError::Parameters(ParameterError::Extent)
    );
    // Declared memory beyond the envelope admits the envelope size.
    let mut extra = extras(Vec::new());
    extra.envelope.as_mut().unwrap().extra = 64;
    let fixture = Fixture::new(extra);
    let owner = fixture.owner();
    assert_eq!(owner.process_parameters().unwrap().size(), size);
    owner.close().unwrap();
}

/// Writes a word into an authored data LOAD through its explicit physical map.
fn data_write(bytes: &mut [u8], address: u64, word: u64) {
    let physical = get64(bytes, 32 + 3 * 32 + 8) as usize;
    put64(bytes, physical + (address - 0x18000) as usize, word);
}

#[test]
fn only_main_supplies_process_parameters_and_each_kind_appears_once() {
    // A companion declaring a process envelope.
    let main = Fixture::new(extras(Vec::new()));
    let mut companion = Spec::provider();
    companion.symbols.clear();
    // A scope the catalog does not cover, so no service conflict arises.
    companion.names[0].3 = b"companion".to_vec();
    let process = Extras {
        envelope: Some(Envelope {
            kind: 0x6100_0001,
            head: head(),
            fields: 0,
            extra: 0,
            repeat: 0,
        }),
        ..Extras::default()
    };
    let module = Extras {
        envelope: Some(Envelope {
            kind: 0x6100_0002,
            ..process.envelope.clone().unwrap()
        }),
        ..Extras::default()
    };
    for (extras, expected) in [
        (&process, Err(ParameterError::CompanionProcess)),
        (&module, Ok(())),
    ] {
        let inputs = vec![
            main.inputs[0].clone(),
            bytes_with(&companion, Role::Shared, &[], extras),
        ];
        let image = plan_with(&inputs, BIAS, 1 << 20)
            .link_diagnostic_with_services(
                Default::default(),
                tls(),
                catalog(),
                Layout::new(GuestVa(SERVICE_BASE), &[reservation()]).unwrap(),
            )
            .unwrap();
        match (
            StartupOwner::admit(image, Profile::new(pool(POOL))),
            expected,
        ) {
            (Ok(owner), Ok(())) => {
                let kinds: Vec<_> = owner
                    .parameters()
                    .iter()
                    .map(|p| (p.module(), p.kind()))
                    .collect();
                assert_eq!(kinds, [(0, Kind::Process), (1, Kind::Module)]);
                assert!(owner.parameters()[1].relocated_fields().is_empty());
                assert_eq!(owner.process_parameters().unwrap().module(), 0);
                owner.close().unwrap();
            }
            (Err(e), Err(expected)) => {
                assert_eq!(e.cause, AdmitError::Parameters(expected));
                assert_eq!(e.cleanup, None);
            }
            (result, expected) => panic!(
                "unexpected admission result {:?} for {expected:?}",
                result.map(|o| o.parameters().len())
            ),
        }
    }
    // The same kind twice in one module.
    let mut twice = extras(Vec::new());
    twice.envelope.as_mut().unwrap().repeat = 1;
    let fixture = Fixture::new(twice);
    assert_eq!(
        refusal(StartupOwner::admit(
            fixture.image(),
            Profile::new(pool(POOL))
        ))
        .cause,
        AdmitError::Parameters(ParameterError::Duplicate)
    );
}

/// A main process descriptor whose address lands inside a companion's
/// initialized view (exactly on the companion's own module envelope) is
/// refused: the envelope must lie in a view of the declaring module.
#[test]
fn a_process_descriptor_pointing_into_another_module_is_refused() {
    let main = Fixture::new(extras(Vec::new()));
    let mut companion = Spec::provider();
    companion.symbols.clear();
    companion.names[0].3 = b"companion".to_vec();
    let module = Extras {
        envelope: Some(Envelope {
            kind: 0x6100_0002,
            head: head(),
            fields: 0,
            extra: 0,
            repeat: 0,
        }),
        ..Extras::default()
    };
    let mut inputs = vec![
        main.inputs[0].clone(),
        bytes_with(&companion, Role::Shared, &[], &module),
    ];
    let target = plan_with(&inputs, BIAS, 1 << 20).modules()[1]
        .layout()
        .descriptors()
        .iter()
        .find(|d| d.kind == 0x6100_0002)
        .and_then(|d| d.memory.clone())
        .unwrap()
        .start;
    // The main module's process descriptor (fifth program header); its
    // address field is redirected to the companion envelope.
    let at = 160 + 64 + 4 * 56;
    assert_eq!(
        u32::from_le_bytes(inputs[0][at..at + 4].try_into().unwrap()),
        0x6100_0001
    );
    put64(&mut inputs[0], at + 16, target - BIAS);
    let image = plan_with(&inputs, BIAS, 1 << 20)
        .link_diagnostic_with_services(
            Default::default(),
            tls(),
            catalog(),
            Layout::new(GuestVa(SERVICE_BASE), &[reservation()]).unwrap(),
        )
        .unwrap();
    let refused = refusal(StartupOwner::admit(image, Profile::new(pool(POOL))));
    assert_eq!(
        refused.cause,
        AdmitError::Parameters(ParameterError::Extent)
    );
    assert_eq!(refused.cleanup, None);
}

fn image_view(image: &LinkedImage<'_>, address: u64) -> nw_memory::Mapping {
    image
        .segments()
        .iter()
        .map(|s| s.mapping)
        .find(|m| m.range().start().0 <= address && address < m.range().start().0 + m.range().len())
        .unwrap()
}

#[test]
fn executable_extents_come_from_final_read_only_views() {
    let code_len = code(0).len() as u64;
    // A code view made writable after linking is refused from the live table.
    let fixture = Fixture::new(extras(Vec::new()));
    let image = fixture.image();
    image
        .memory()
        .protect(image_view(&image, BIAS + 0x8000), Protection::ReadWrite)
        .unwrap();
    assert_eq!(
        refusal(StartupOwner::admit(image, Profile::new(pool(POOL)))).cause,
        AdmitError::Permission
    );
    // Execute-only (PF_X alone) is admitted with read-only storage, and the
    // Machine's leases pin it read-only for the owner's life.
    let mut exec_only = extras(Vec::new());
    exec_only.code_flags = Some(1);
    let fixture = Fixture::new(exec_only);
    let owner = fixture.owner();
    let code_view = image_view(owner.image(), BIAS + 0x8000);
    assert_eq!(owner.memory().protection(code_view), Ok(Protection::Read));
    assert_eq!(
        owner.memory().protect(code_view, Protection::ReadWrite),
        Err(nw_memory::Error::Busy)
    );
    // Only initialized code bytes of LOAD views are admitted: the declared
    // zero tail, data, the envelope, service entries and the pool are not.
    assert!(owner.admits(owner.entry()));
    assert!(owner.admits(GuestVa(BIAS + 0x8000 + code_len - 1)));
    assert!(!owner.admits(GuestVa(BIAS + 0x8000 + code_len)));
    assert!(!owner.admits(GuestVa(fixture.envelope())));
    assert!(!owner.admits(GuestVa(BIAS + fixture.targets[3])));
    assert!(!owner.admits(GuestVa(SERVICE_BASE)));
    assert!(!owner.admits(GuestVa(POOL + LAYOUT_PAGE)));
    owner.close().unwrap();
    // A main module without an executable LOAD never reaches admission:
    // planning already refuses its entry, so `NoCode` stays defensive.
}

#[test]
fn code_limits_are_explicit_and_can_only_be_lowered() {
    let code_len = code(0).len() as u64;
    let fixture = Fixture::new(extras(Vec::new()));
    let with = |code: CodeLimits| {
        let mut profile = Profile::new(pool(POOL));
        profile.code = code;
        StartupOwner::admit(fixture.image(), profile)
    };
    for code in [
        CodeLimits {
            ranges: 0,
            ..CodeLimits::DEFAULT
        },
        CodeLimits {
            bytes: code_len - 1,
            ..CodeLimits::DEFAULT
        },
    ] {
        assert_eq!(refusal(with(code)).cause, AdmitError::Code(Error::Limit));
        // Limits are checked before any workspace is charged.
        let mut profile = Profile::new(pool(POOL));
        profile.code = code;
        profile.workspace = 0;
        assert_eq!(
            refusal(StartupOwner::admit(fixture.image(), profile)).cause,
            AdmitError::Code(Error::Limit)
        );
    }
    // Exact limits admit; larger requests are clamped to the defaults.
    with(CodeLimits {
        ranges: 1,
        bytes: code_len,
    })
    .unwrap()
    .close()
    .unwrap();
    with(CodeLimits {
        ranges: usize::MAX,
        bytes: u64::MAX,
    })
    .unwrap()
    .close()
    .unwrap();
}

#[test]
fn pool_placement_capacity_and_workspace_are_checked_before_allocation() {
    let fixture = Fixture::new(extras(Vec::new()));
    // Outside every link-time reservation, or straddling its end.
    for base in [POOL + RESERVED, POOL + RESERVED - LAYOUT_PAGE] {
        assert_eq!(
            refusal(StartupOwner::admit(
                fixture.image(),
                Profile::new(pool(base))
            ))
            .cause,
            AdmitError::Placement,
            "{base:#x}"
        );
    }
    // No reservation at all.
    assert_eq!(
        refusal(StartupOwner::admit(
            fixture.link(1 << 20, &[]),
            Profile::new(pool(POOL))
        ))
        .cause,
        AdmitError::Placement
    );
    // Two slots need four pages of stack and TLS block storage.
    let image = fixture.link(4 * LAYOUT_PAGE as usize - 1, &[reservation()]);
    let before = image.memory().allocated_bytes().unwrap();
    let memory = image.memory().clone();
    assert_eq!(
        refusal(StartupOwner::admit(image, Profile::new(pool(POOL)))),
        AdmissionError {
            cause: AdmitError::Capacity,
            cleanup: Some(CleanupError {
                pool: None,
                storage: Some(nw_memory::CleanupFailure {
                    failed_views: 0,
                    failed_backings: 0,
                    indeterminate: true
                })
            })
        },
        "the outstanding clone makes storage cleanup indeterminate"
    );
    assert_eq!(
        memory.allocated_bytes().unwrap(),
        before,
        "nothing allocated"
    );
    drop(memory);
    let owner = StartupOwner::admit(
        fixture.link(4 * LAYOUT_PAGE as usize, &[reservation()]),
        Profile::new(pool(POOL)),
    )
    .unwrap();
    assert_eq!(owner.accounting().headroom_bytes, 0);
    owner.close().unwrap();
    let mut profile = Profile::new(pool(POOL));
    profile.workspace = 0;
    assert_eq!(
        refusal(StartupOwner::admit(fixture.image(), profile)).cause,
        AdmitError::Workspace
    );
}

#[test]
fn a_consumed_tls_plan_is_refused() {
    let fixture = Fixture::new(extras(Vec::new()));
    let mut image = fixture.image();
    let plan = image.tls_resolver_mut().take_plan().unwrap();
    drop(plan);
    assert!(image.tls_resolver_mut().take_plan().is_none());
    assert_eq!(
        refusal(StartupOwner::admit(image, Profile::new(pool(POOL)))),
        AdmissionError {
            cause: AdmitError::Tls,
            cleanup: None
        }
    );
}

#[test]
fn an_unreadable_envelope_is_refused() {
    let fixture = Fixture::new(extras(Vec::new()));
    let image = fixture.image();
    image
        .memory()
        .protect(image_view(&image, fixture.envelope()), Protection::None)
        .unwrap();
    assert_eq!(
        refusal(StartupOwner::admit(image, Profile::new(pool(POOL)))).cause,
        AdmitError::Parameters(ParameterError::Unreadable)
    );
}

fn execution(failure: nw_exec::services::StartupFailure) -> Error {
    match failure.cause {
        nw_exec::services::StartupError::Execution(error) => error,
        other => panic!("{other:?}"),
    }
}

#[test]
fn stale_and_foreign_owner_capabilities_are_refused() {
    let fixture = Fixture::new(extras(Vec::new()));
    let kernel = Kernel::new(false);
    let mut first = fixture.owner();
    let mut second = fixture.owner();
    // A parameter range from another owner.
    let foreign = second.process_parameters().unwrap().clone();
    let mut out = [0; 8];
    assert_eq!(
        first.read_parameter(&foreign, 0, &mut out),
        Err(Error::StaleCapability)
    );
    // Without a session epoch there is no coordinator, and a dispatcher of
    // another owner's coordinator is stale.
    assert!(first.coordinator().is_none());
    let other = dispatcher(&mut second, &kernel);
    let mine = dispatcher(&mut first, &kernel);
    let entry_request = entry(first.entry());
    assert_eq!(
        execution(first.run(other, &entry_request, RUN).unwrap_err()),
        Error::StaleCapability
    );
    // Only the main entry.
    let mine2 = dispatcher(&mut first, &kernel);
    assert_eq!(
        execution(
            first
                .run(mine2, &entry(GuestVa(first.entry().0 + 4)), RUN)
                .unwrap_err()
        ),
        Error::UnsupportedProfile
    );
    // One run per owner.
    assert_eq!(
        first.run(mine, &entry_request, RUN).unwrap().value,
        (-9i64) as u64
    );
    let again = dispatcher(&mut first, &kernel);
    assert_eq!(
        execution(first.run(again, &entry_request, RUN).unwrap_err()),
        Error::OutOfOrder
    );
    first.close().unwrap();
    second.close().unwrap();
}

/// A run refused because the session coordinator is not idle (a caller still
/// holds a participant) consumes nothing: after release the single run
/// proceeds.
#[test]
fn a_run_refused_by_an_outstanding_participant_consumes_nothing() {
    let fixture = Fixture::new(extras(Vec::new()));
    let mut owner = fixture.owner();
    let kernel = Kernel::new(false);
    let first = dispatcher(&mut owner, &kernel);
    let held = owner.coordinator().unwrap().enter().unwrap();
    let request = entry(owner.entry());
    assert_eq!(
        execution(owner.run(first, &request, RUN).unwrap_err()),
        Error::Busy
    );
    held.exit();
    let retry = dispatcher(&mut owner, &kernel);
    assert_eq!(
        owner.run(retry, &request, RUN).unwrap().value,
        (-9i64) as u64,
        "EBADF from FileClose"
    );
    owner.close().unwrap();
}

#[test]
fn the_initialized_run_uses_a_lifecycle_planned_against_the_owner() {
    let fixture = Fixture::new(extras(Vec::new()));
    let mut owner = fixture.owner();
    let placement = owner.image().plan().modules()[0].layout().placement();
    let modules = [InitModule {
        placement,
        needed: &[],
        records: &[],
    }];
    let mut lifecycle = owner
        .lifecycle(&modules, InitCaps::MAX, Default::default())
        .unwrap();
    let kernel = Kernel::new(false);
    let dispatcher = dispatcher(&mut owner, &kernel);
    let summary = owner
        .run_initialized(
            dispatcher,
            InitializedEntry::authored(
                entry(owner.entry()),
                &mut lifecycle,
                &[Some(nw_exec::init::CallerProfile::unchecked([0; 6]))],
            ),
            RUN,
        )
        .unwrap();
    assert_eq!(summary.value, (-9i64) as u64);
    owner.close().unwrap();
}

#[test]
fn cleanup_failures_stay_typed_and_separate() {
    let fixture = Fixture::new(extras(Vec::new()));
    // An outstanding storage clone: the pool closes, storage is indeterminate.
    let owner = fixture.owner();
    let memory = owner.memory().clone();
    let cleanup = owner.close().unwrap_err();
    assert_eq!(cleanup.pool, None);
    assert!(cleanup.storage.unwrap().indeterminate);
    drop(memory);
    // A still-shared pool: the pool is busy and its storage clone keeps the
    // space open.
    let owner = fixture.owner();
    let pool = owner.pool().clone();
    let cleanup = owner.close().unwrap_err();
    assert_eq!(cleanup.pool, Some(nw_exec::tls::Error::Busy));
    assert!(cleanup.storage.unwrap().indeterminate);
    drop(pool);
}

fn preview_of(fixture: &Fixture, limits: CodeLimits) -> Preview {
    let plan = plan_with(&fixture.inputs, BIAS, 0);
    let parameters: Vec<_> = fixture
        .inputs
        .iter()
        .map(|bytes| {
            Container::parse(bytes)
                .unwrap()
                .program_payloads()
                .unwrap()
                .inspect_parameters()
        })
        .collect();
    nw_exec::startup::preview(&plan, &parameters, limits)
}

#[test]
fn the_pre_link_preview_projects_the_same_rules_as_admission() {
    let code_len = code(0).len() as u64;
    let fixture = Fixture::new(extras(Vec::new()));
    let preview = preview_of(&fixture, CodeLimits::DEFAULT);
    let owner = fixture.owner();
    let p = owner.process_parameters().unwrap();
    assert_eq!(
        preview,
        Preview {
            code_ranges: owner.accounting().code_ranges,
            code_bytes: code_len,
            process_parameter_bytes: p.size(),
            relocated_parameter_fields: p.relocated_fields().len(),
            gate: PreviewGate::WithinProfile,
        }
    );
    owner.close().unwrap();
    assert_eq!(
        preview_of(
            &fixture,
            CodeLimits {
                bytes: code_len - 1,
                ..CodeLimits::DEFAULT
            }
        )
        .gate,
        PreviewGate::CodeLimit
    );
    // Refusals agree with admission on the same inputs.
    let mut prefix = extras(Vec::new());
    prefix.envelope.as_mut().unwrap().head.truncate(8);
    let mut twice = extras(Vec::new());
    twice.envelope.as_mut().unwrap().repeat = 1;
    for (extras, expected) in [
        (prefix, ParameterError::RelocatedPrefix),
        (twice, ParameterError::Duplicate),
    ] {
        let fixture = Fixture::new(extras);
        let preview = preview_of(&fixture, CodeLimits::DEFAULT);
        assert_eq!(preview.gate, PreviewGate::Parameters(expected));
        assert_eq!(
            (
                preview.process_parameter_bytes,
                preview.relocated_parameter_fields
            ),
            (0, 0)
        );
        assert_eq!(
            refusal(StartupOwner::admit(
                fixture.image(),
                Profile::new(pool(POOL))
            ))
            .cause,
            AdmitError::Parameters(expected)
        );
    }
    // No envelope: nothing to report, still within the profile.
    let fixture = Fixture::new(Extras {
        envelope: None,
        ..extras(Vec::new())
    });
    let preview = preview_of(&fixture, CodeLimits::DEFAULT);
    assert_eq!(
        (preview.gate, preview.process_parameter_bytes),
        (PreviewGate::WithinProfile, 0)
    );
}

#[test]
fn a_relro_split_executable_load_is_refused_by_admission_and_the_preview() {
    // An instruction crossing a split would fail at run time, because the
    // Machine decodes within one code range.
    let mut split = extras(Vec::new());
    split.code_relro = Some((0x8008, 0x8010));
    let fixture = Fixture::new(split);
    assert_eq!(
        preview_of(&fixture, CodeLimits::DEFAULT).gate,
        PreviewGate::SplitCode
    );
    assert_eq!(
        refusal(StartupOwner::admit(
            fixture.image(),
            Profile::new(pool(POOL))
        ))
        .cause,
        AdmitError::SplitCode
    );
    // A RELRO interval covering the whole code LOAD leaves one view.
    let code_len = code(0).len() as u64;
    let mut whole = extras(Vec::new());
    whole.code_relro = Some((0x8000, 0x8000 + code_len + 64));
    let fixture = Fixture::new(whole);
    assert_eq!(
        preview_of(&fixture, CodeLimits::DEFAULT).gate,
        PreviewGate::WithinProfile
    );
    let mut owner = fixture.owner();
    assert_eq!(owner.accounting().code_ranges, 1);
    let kernel = Kernel::new(false);
    let dispatcher = dispatcher(&mut owner, &kernel);
    let entry_request = entry(owner.entry());
    assert_eq!(
        owner.run(dispatcher, &entry_request, RUN).unwrap().value,
        (-9i64) as u64
    );
    owner.close().unwrap();
}

#[test]
fn pool_capacity_is_the_live_remainder_of_the_image_headroom() {
    let fixture = Fixture::new(extras(Vec::new()));
    let page = LAYOUT_PAGE as usize;
    // Four pages of headroom, one already taken by another owner.
    let image = fixture.link(4 * page, &[reservation()]);
    image.memory().allocate(page).unwrap();
    assert_eq!(
        refusal(StartupOwner::admit(image, Profile::new(pool(POOL)))),
        AdmissionError {
            cause: AdmitError::Capacity,
            cleanup: None
        }
    );
    // Eight pages, two taken: the pool's four leave two.
    let image = fixture.link(8 * page, &[reservation()]);
    image.memory().allocate(2 * page).unwrap();
    let owner = StartupOwner::admit(image, Profile::new(pool(POOL))).unwrap();
    assert_eq!(owner.accounting().headroom_bytes, 2 * page);
    owner.close().unwrap();
}

#[test]
fn a_dispatcher_not_built_by_the_owner_is_stale_even_on_its_coordinator() {
    let fixture = Fixture::new(extras(Vec::new()));
    let mut owner = fixture.owner();
    let kernel = Kernel::new(false);
    let own = dispatcher(&mut owner, &kernel);
    // Bound to the owner's own coordinator, but with a reconstructed (here
    // empty) import table.
    let foreign = nw_exec::services::Dispatcher::new(
        &Registry::new(&[]).unwrap(),
        &[],
        &[],
        kernel.services(),
        GuestClock::new(kernel.services(), NonZeroU64::new(1_000_000_000).unwrap()),
        Limits::DEFAULT,
        nw_exec::services::ReadPath {
            limits: ReadLimits {
                sync_max: 0,
                slice: 4096,
                workers: 1,
                buffers: 2,
            },
            notifier: owner.coordinator().unwrap().notifier(),
        },
    )
    .unwrap();
    let entry_request = entry(owner.entry());
    assert_eq!(
        execution(owner.run(foreign, &entry_request, RUN).unwrap_err()),
        Error::StaleCapability
    );
    // The refusal consumed nothing: the owner's dispatcher still runs once.
    assert_eq!(
        owner.run(own, &entry_request, RUN).unwrap().value,
        (-9i64) as u64
    );
    owner.close().unwrap();
}

#[test]
fn a_run_refused_by_request_bounds_or_entry_kind_consumes_nothing() {
    let fixture = Fixture::new(extras(Vec::new()));
    let mut owner = fixture.owner();
    let kernel = Kernel::new(false);
    let process = EntryRequest {
        kind: nw_exec::tls::EntryKind::Process,
        ..entry(owner.entry())
    };
    let d1 = dispatcher(&mut owner, &kernel);
    assert_eq!(
        execution(owner.run(d1, &process, RUN).unwrap_err()),
        Error::UnsupportedProfile
    );
    let zero_steps = RunLimits {
        steps_per_thread: 0,
        ..RUN
    };
    let d2 = dispatcher(&mut owner, &kernel);
    assert_eq!(
        execution(
            owner
                .run(d2, &entry(owner.entry()), zero_steps)
                .unwrap_err()
        ),
        Error::Limit
    );
    // Neither preflight refusal consumed the owner's single run.
    let d3 = dispatcher(&mut owner, &kernel);
    assert_eq!(
        owner.run(d3, &entry(owner.entry()), RUN).unwrap().value,
        (-9i64) as u64
    );
    owner.close().unwrap();
}

#[test]
fn owner_workspace_is_charged_exactly_and_bounds_admission() {
    use nw_exec::{coordinator::ImportId, startup::ParameterRange};
    use std::mem::size_of;
    let fixture = Fixture::new(extras(Vec::new()));
    let owner = fixture.owner();
    let a = owner.accounting();
    // Code ranges (twice: views and Machine input), one bound import, one
    // envelope with two fields, the pool's block image and one template.
    let expected = 2 * size_of::<ByteRange>()
        + size_of::<(GuestVa, ImportId)>()
        + size_of::<Service>()
        + size_of::<ParameterRange>()
        + 2 * size_of::<RelocatedField>()
        + (a.tls_bytes / 2) as usize
        + size_of::<&[u8]>();
    assert_eq!(a.workspace_bytes, expected);
    owner.close().unwrap();
    let with = |workspace| {
        let mut profile = Profile::new(pool(POOL));
        profile.workspace = workspace;
        StartupOwner::admit(fixture.image(), profile)
    };
    assert_eq!(refusal(with(expected - 1)).cause, AdmitError::Workspace);
    with(expected).unwrap().close().unwrap();
}

#[test]
fn a_pool_reservation_over_module_pages_is_refused() {
    let fixture = Fixture::new(extras(Vec::new()));
    let over = ByteRange::new(GuestVa(BIAS), RESERVED).unwrap();
    match plan_with(&fixture.inputs, BIAS, 1 << 20).link_diagnostic_with_services(
        Default::default(),
        tls(),
        catalog(),
        Layout::new(GuestVa(SERVICE_BASE), &[over]).unwrap(),
    ) {
        Ok(image) => assert_eq!(
            refusal(StartupOwner::admit(image, Profile::new(pool(BIAS)))).cause,
            AdmitError::Placement
        ),
        Err(e) => panic!("link refused the reservation: {:?}", e.cause),
    }
}

#[test]
fn replacing_a_parameter_mapping_invalidates_its_envelope_in_both_epochs() {
    let fixture = Fixture::new(extras(Vec::new()));
    let mut owner = fixture.owner();
    let parameter = owner.process_parameters().unwrap().clone();
    let mut word = [0; 8];
    owner.read_parameter(&parameter, 0, &mut word).unwrap();
    assert_eq!(u64::from_le_bytes(word), parameter.size());

    let old = parameter.mapping();
    let memory = owner.memory();
    let replacement = memory.allocate(old.range().len() as usize).unwrap();
    memory.unmap(old).unwrap();
    memory
        .map(old.range(), replacement, 0, Protection::ReadWrite)
        .unwrap();
    memory
        .write_exact(parameter.range().start(), &99u64.to_le_bytes())
        .unwrap();
    assert_eq!(self::word(&owner, parameter.range().start().0), 99);

    let guard = [0x71; 8];
    let mut before = guard;
    let before_result = owner.read_parameter(&parameter, 0, &mut before);
    let kernel = Kernel::new(false);
    let _dispatcher = dispatcher(&mut owner, &kernel);
    let mut during = guard;
    let during_result = owner.read_parameter(&parameter, 0, &mut during);
    assert_eq!(before_result, Err(Error::StaleCapability));
    assert_eq!(during_result, Err(Error::StaleCapability));
    assert_eq!((before, during), (guard, guard));
}

#[test]
fn heap_trace_preparation_requires_its_own_reservation_and_precedes_the_epoch() {
    let fixture = Fixture::new(extras(Vec::new()));
    let base = GuestVa(POOL + RESERVED);
    let runtime = ByteRange::new(base, LAYOUT_PAGE).unwrap();
    for (reserved, frozen) in [(false, false), (true, false), (true, true)] {
        let mut regions = vec![reservation()];
        if reserved {
            regions.push(runtime);
        }
        let image = fixture.link(1 << 20, &regions);
        let mut owner = StartupOwner::admit(image, Profile::new(pool(POOL))).unwrap();
        let before = owner.accounting().headroom_bytes;
        let allocated = owner.memory().allocated_bytes().unwrap();
        let kernel = Kernel::new(false);
        let driver = frozen.then(|| dispatcher(&mut owner, &kernel));
        let result = owner.prepare_heap_trace(base);
        if frozen {
            assert_eq!(result, Err(Error::OutOfOrder));
        } else if !reserved {
            assert_eq!(result, Err(Error::Range));
        } else {
            assert_eq!(result, Ok(()));
            assert_eq!(owner.prepare_heap_trace(base), Err(Error::OutOfOrder));
            assert_eq!(
                owner.accounting().headroom_bytes,
                before - LAYOUT_PAGE as usize
            );
            let mut state = [1; 520];
            owner.read(base, &mut state).unwrap();
            assert_eq!(state, [0; 520]);
        }
        let added = if reserved && !frozen {
            LAYOUT_PAGE as usize
        } else {
            0
        };
        assert_eq!(owner.memory().allocated_bytes().unwrap(), allocated + added);
        drop(driver);
        owner.close().unwrap();
    }
}

#[test]
fn the_owner_names_the_main_process_envelope_to_its_dispatcher() {
    let fixture = Fixture::new(extras(Vec::new()));
    let (mut owner, _) = owner_with_alias(&fixture);
    let kernel = Kernel::new(false);
    let start = owner.process_parameters().unwrap().range().start();
    assert_eq!(start, GuestVa(fixture.envelope()));
    let d = dispatcher(&mut owner, &kernel);
    assert_eq!(d.process_parameters(), Some(start));
    drop(d);
    owner.close().unwrap();
}

/// An owner whose only import, called by the fixture code, is the process
/// parameter getter; the entry returns the getter's answer.
fn getter_owner(fixture: &Fixture) -> StartupOwner<'_> {
    let image = fixture.link_with(
        1 << 20,
        &[reservation()],
        // NIDS[1] is the fixture's only import; the getter is its own family.
        catalog_of(&[(Service::ProcessParameters, NIDS[1])]),
    );
    StartupOwner::admit(image, Profile::new(pool(POOL))).unwrap()
}

#[test]
fn guest_code_reads_the_admitted_envelope_address_from_the_getter() {
    let fixture = Fixture::new(extras(Vec::new()));
    let mut owner = getter_owner(&fixture);
    assert_eq!(owner.services(), &[Service::ProcessParameters]);
    let kernel = Kernel::new(false);
    let dispatcher = dispatcher(&mut owner, &kernel);
    let summary = owner.run(dispatcher, &entry(owner.entry()), RUN).unwrap();
    assert_eq!(summary.value, fixture.envelope());
    assert_eq!(owner.pool().lock().unwrap().running(), 0);
    owner.close().unwrap();
}

#[test]
fn a_replaced_or_unreadable_envelope_stops_the_getter_instead_of_answering() {
    let fixture = Fixture::new(extras(Vec::new()));
    let kernel = Kernel::new(false);
    // Replaced: the same addresses now hold another backing.
    let mut owner = getter_owner(&fixture);
    let old = owner.process_parameters().unwrap().mapping();
    let memory = owner.memory();
    let replacement = memory.allocate(old.range().len() as usize).unwrap();
    memory.unmap(old).unwrap();
    memory
        .map(old.range(), replacement, 0, Protection::Read)
        .unwrap();
    let d = dispatcher(&mut owner, &kernel);
    assert_eq!(
        execution(owner.run(d, &entry(owner.entry()), RUN).unwrap_err()),
        Error::StaleCapability
    );
    owner.close().unwrap();
    // Unreadable: the admitted view, but no longer readable.
    let mut owner = getter_owner(&fixture);
    let view = owner.process_parameters().unwrap().mapping();
    owner.memory().protect(view, Protection::None).unwrap();
    let d = dispatcher(&mut owner, &kernel);
    let error = execution(owner.run(d, &entry(owner.entry()), RUN).unwrap_err());
    assert_eq!(error, Error::Memory(nw_memory::Error::Permission));
    owner.close().unwrap();
}
