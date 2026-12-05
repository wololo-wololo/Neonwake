//! Wire record format (`NWRUN006`) and consistency validation for `startup-run`.
use super::{
    DELEGATE_PREINIT_BIT, MAX_BUDGET, MAX_DEFERRED_ENTRIES, NATIVE_BIT, SYSTEM_MODULES_BIT,
};
use crate::startup::windows::{MAX_INPUT, MAX_MODULES};
use nw_exec::{
    coordinator::{ImportId, Request},
    init::MainOwner,
};
use nw_memory::GuestVa;

pub(super) const VERSION: &[u8; 8] = b"NWRUN006";
/// Nine private words: presence, import index, RSP, six integer arguments.
const CALL_AT: usize = 320;
const GPU_AT: usize = CALL_AT + 9 * 8;
const CPU_AT: usize = GPU_AT + 14 * 8;
const NATIVE_AT: usize = CPU_AT + 8;
pub(super) const RECORD_BYTES: usize = NATIVE_AT + 16;
/// Private stopping-import identity text at `[256..320]`.
pub(super) const IDENTITY_AT: usize = 256;
pub(super) const IDENTITY_BYTES: usize = 64;
pub(super) const CODE_BYTES: usize = 48;
pub(super) const PHASE_BYTES: usize = 16;
pub(super) const COUNTS: usize = 16;
pub(super) const PRIVATE: usize = 6;
pub(super) const NONE: u64 = u64::MAX;

/// Where the run stopped. Execution stages are only reached in order.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[repr(u8)]
pub(super) enum Stage {
    Input,
    Providers,
    Plan,
    Link,
    Admission,
    Lifecycle,
    Dispatcher,
    Run,
}
impl Stage {
    pub(super) const ALL: [Self; 8] = [
        Self::Input,
        Self::Providers,
        Self::Plan,
        Self::Link,
        Self::Admission,
        Self::Lifecycle,
        Self::Dispatcher,
        Self::Run,
    ];
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Providers => "providers",
            Self::Plan => "plan",
            Self::Link => "link",
            Self::Admission => "admission",
            Self::Lifecycle => "lifecycle",
            Self::Dispatcher => "dispatcher",
            Self::Run => "run",
        }
    }
}

/// What kind of stop ended the run. `Refused` is any stop before the first
/// guest call; the others come from the run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(super) enum Class {
    Refused,
    EntryReturned,
    DeferredImport,
    UnsupportedInstruction,
    MemoryFault,
    Budget,
    RunLimit,
    Initializer,
    Execution,
}
impl Class {
    pub(super) const ALL: [Self; 9] = [
        Self::Refused,
        Self::EntryReturned,
        Self::DeferredImport,
        Self::UnsupportedInstruction,
        Self::MemoryFault,
        Self::Budget,
        Self::RunLimit,
        Self::Initializer,
        Self::Execution,
    ];
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Refused => "refused-before-execution",
            Self::EntryReturned => "entry-returned",
            Self::DeferredImport => "deferred-import",
            Self::UnsupportedInstruction => "unsupported-instruction",
            Self::MemoryFault => "guest-memory-fault",
            Self::Budget => "budget-exhausted",
            Self::RunLimit => "run-limit",
            Self::Initializer => "initializer-refused",
            Self::Execution => "execution-stop",
        }
    }
}

pub(super) const PROVIDERS_FLAG: u8 = 1;
pub(super) const MAIN_BY_ENTRY: u8 = 1 << 1;
pub(super) const FIRST_REACHED: u8 = 1 << 2;
pub(super) const FIRST_RETIRED: u8 = 1 << 3;
pub(super) const INITIALIZED: u8 = 1 << 4;
pub(super) const ENTRY_STARTED: u8 = 1 << 5;
pub(super) const POOL_CLEANUP: u8 = 1 << 6;
pub(super) const STORAGE_CLEANUP: u8 = 1 << 7;

/// The worker's single stdout record. Codes are static ASCII labels. Counts:
/// modules, input bytes, deferred dependency records, deferred entries,
/// deferred trap imports, catalog-bound services, loader-owned initializer
/// calls planned and completed, steps and budget used by the
/// failed (or successful) call, admitted code ranges and bytes, pool stack and
/// TLS bytes, the step budget and elapsed run milliseconds. Private
/// coordinates (module ordinal and module-relative offset of the first
/// instruction and of the stop PC, and the stopping deferred row's module and
/// symbol index; `u64::MAX` when absent) reach only `--evidence`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Record {
    pub(super) stage: Stage,
    pub(super) class: Class,
    pub(super) flags: u8,
    /// Selected options (`DELEGATE_PREINIT_BIT`).
    pub(super) options: u8,
    /// Shared modules whose preinit array was delegated to their DT_INIT.
    pub(super) delegated: u8,
    pub(super) code: String,
    pub(super) phase: String,
    pub(super) counts: [u64; COUNTS],
    pub(super) private: [u64; PRIVATE],
    /// Private: `nid:library:module` of the stopping deferred import, or empty.
    pub(super) identity: String,
    /// Private failed-call values; never copied to the public JSON report.
    pub(super) import_call: Option<Request>,
    pub(super) gpu: super::gpu_profile::Report,
    /// Zero means unconfigured; otherwise 1..=64 logical CPUs.
    pub(super) guest_cpus: u64,
    pub(super) native: [u64; 2],
}

const BACKSLASH: u8 = 0x5c;

/// Printable ASCII other than space, quote and backslash.
pub(super) fn identity_ok(text: &str) -> bool {
    text.len() <= IDENTITY_BYTES
        && text
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'"' && b != BACKSLASH)
}

pub(super) fn label_ok(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.len() <= max
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b':')
}

impl Record {
    pub(super) fn new(
        modules: usize,
        providers: bool,
        main: MainOwner,
        delegate: bool,
        budget: u64,
    ) -> Self {
        let mut counts = [0; COUNTS];
        counts[0] = modules as u64;
        counts[14] = budget;
        Self {
            stage: Stage::Input,
            class: Class::Refused,
            flags: if providers { PROVIDERS_FLAG } else { 0 }
                | if main == MainOwner::EntryOwnsInitFini {
                    MAIN_BY_ENTRY
                } else {
                    0
                },
            options: if delegate { DELEGATE_PREINIT_BIT } else { 0 },
            delegated: 0,
            code: "not-evaluated".into(),
            phase: "none".into(),
            counts,
            private: [NONE; PRIVATE],
            identity: String::new(),
            import_call: None,
            gpu: [0; 14],
            guest_cpus: 0,
            native: [0; 2],
        }
    }
    pub(super) fn refuse(&mut self, stage: Stage, code: impl Into<String>) {
        self.stage = stage;
        self.class = Class::Refused;
        self.code = code.into();
    }
    pub(super) fn encode(&self) -> [u8; RECORD_BYTES] {
        let mut bytes = [0; RECORD_BYTES];
        bytes[..8].copy_from_slice(VERSION);
        bytes[8] = self.stage as u8;
        bytes[9] = self.class as u8;
        bytes[10] = self.flags;
        bytes[11] = self.options;
        bytes[12] = self.delegated;
        let code = self.code.as_bytes();
        let phase = self.phase.as_bytes();
        bytes[16..16 + code.len().min(CODE_BYTES)]
            .copy_from_slice(&code[..code.len().min(CODE_BYTES)]);
        let at = 16 + CODE_BYTES;
        bytes[at..at + phase.len().min(PHASE_BYTES)]
            .copy_from_slice(&phase[..phase.len().min(PHASE_BYTES)]);
        let at = at + PHASE_BYTES;
        for (out, value) in bytes[at..]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(self.counts.iter().chain(&self.private))
        {
            out.copy_from_slice(&value.to_le_bytes());
        }
        let identity = self.identity.as_bytes();
        let len = identity.len().min(IDENTITY_BYTES);
        bytes[IDENTITY_AT..IDENTITY_AT + len].copy_from_slice(&identity[..len]);
        if let Some(call) = self.import_call {
            let words = [
                1,
                u64::from(call.import.0),
                call.rsp.0,
                call.args[0],
                call.args[1],
                call.args[2],
                call.args[3],
                call.args[4],
                call.args[5],
            ];
            for (out, word) in bytes[CALL_AT..GPU_AT]
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip(words)
            {
                out.copy_from_slice(&word.to_le_bytes());
            }
        }
        for (out, word) in bytes[GPU_AT..CPU_AT]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(self.gpu)
        {
            out.copy_from_slice(&word.to_le_bytes());
        }
        bytes[CPU_AT..NATIVE_AT].copy_from_slice(&self.guest_cpus.to_le_bytes());
        for (out, word) in bytes[NATIVE_AT..]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(self.native)
        {
            out.copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }
    pub(super) fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != RECORD_BYTES || &bytes[..8] != VERSION || bytes[13..16] != [0; 3] {
            return None;
        }
        let stage = *Stage::ALL.get(usize::from(bytes[8]))?;
        let class = *Class::ALL.get(usize::from(bytes[9]))?;
        let flags = bytes[10];
        let (options, delegated) = (bytes[11], bytes[12]);
        let text = |field: &[u8], max| {
            let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
            let text = std::str::from_utf8(&field[..end]).ok()?;
            (label_ok(text, max) && field[end..].iter().all(|&b| b == 0)).then(|| text.to_owned())
        };
        let code = text(&bytes[16..16 + CODE_BYTES], CODE_BYTES)?;
        let at = 16 + CODE_BYTES;
        let phase = text(&bytes[at..at + PHASE_BYTES], PHASE_BYTES)?;
        let at = at + PHASE_BYTES;
        let identity = {
            let field = &bytes[IDENTITY_AT..CALL_AT];
            let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
            let text = std::str::from_utf8(&field[..end]).ok()?;
            (identity_ok(text) && field[end..].iter().all(|&b| b == 0)).then(|| text.to_owned())?
        };
        let words: Vec<u64> = bytes[at..IDENTITY_AT]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|w| u64::from_le_bytes(*w))
            .collect();
        if words.len() != COUNTS + PRIVATE {
            return None;
        }
        let counts: [u64; COUNTS] = words[..COUNTS].try_into().ok()?;
        let private: [u64; PRIVATE] = words[COUNTS..].try_into().ok()?;
        let call_words = bytes[CALL_AT..GPU_AT].as_chunks::<8>().0;
        let word = |i: usize| u64::from_le_bytes(call_words[i]);
        let import_call = match word(0) {
            0 if bytes[CALL_AT..GPU_AT].iter().all(|&b| b == 0) => None,
            1 => Some(Request {
                import: ImportId(u32::try_from(word(1)).ok()?),
                rsp: GuestVa(word(2)),
                args: std::array::from_fn(|i| word(i + 3)),
            }),
            _ => return None,
        };
        let record = Self {
            stage,
            class,
            flags,
            options,
            delegated,
            code,
            phase,
            counts,
            private,
            identity,
            import_call,
            guest_cpus: u64::from_le_bytes(bytes[CPU_AT..NATIVE_AT].try_into().ok()?),
            native: std::array::from_fn(|i| {
                u64::from_le_bytes(
                    bytes[NATIVE_AT + i * 8..NATIVE_AT + (i + 1) * 8]
                        .try_into()
                        .unwrap(),
                )
            }),
            gpu: std::array::from_fn(|i| {
                u64::from_le_bytes(
                    bytes[GPU_AT + i * 8..GPU_AT + (i + 1) * 8]
                        .try_into()
                        .unwrap(),
                )
            }),
        };
        record.consistent().then_some(record)
    }
    /// Cross-field rules the parent requires before reporting anything.
    pub(super) fn consistent(&self) -> bool {
        let c = &self.counts;
        let executed = self.stage == Stage::Run;
        let retired = self.flags & FIRST_RETIRED != 0;
        let reached = self.flags & FIRST_REACHED != 0;
        let initialized = self.flags & INITIALIZED != 0;
        let entry = self.flags & ENTRY_STARTED != 0;
        self.guest_cpus <= 64
            && self.native[0] <= self.native[1]
            && (self.options & NATIVE_BIT != 0 || self.native == [0;2])
            && (executed || self.native == [0;2])
            && super::gpu_profile::consistent(&self.gpu)
            && (self.gpu[3] == 0 || self.stage >= Stage::Dispatcher)
            && (self.stage == Stage::Run || (self.gpu[5..8] == [0; 3] && self.gpu[11..14] == [0; 3]))
            && c[0] != 0
            && c[0] <= MAX_MODULES as u64
            && c[1] <= MAX_INPUT
            && c[14] != 0
            && c[14] <= MAX_BUDGET
            && c[8] <= c[9]
            && c[9] <= c[14].saturating_add(c[6]).saturating_add(1)
            && c[4] <= c[3]
            && c[7] <= c[6]
            // Completed initialization ran every loader-owned call.
            && (!initialized || c[7] == c[6])
            && c[3] <= MAX_DEFERRED_ENTRIES
            && (self.class != Class::DeferredImport || self.phase == "import")
            && self.options & !(DELEGATE_PREINIT_BIT | SYSTEM_MODULES_BIT | NATIVE_BIT) == 0
            && u64::from(self.delegated) < c[0]
            && (self.options & DELEGATE_PREINIT_BIT != 0 || self.delegated == 0)
            && (self.stage > Stage::Lifecycle || self.delegated == 0)
            // Only a run reaches, retires, initializes or enters.
            && (executed
                || self.flags & (FIRST_REACHED | FIRST_RETIRED | INITIALIZED | ENTRY_STARTED) == 0)
            && (executed == (self.class != Class::Refused))
            && (!retired || reached)
            && (!entry || initialized)
            && (self.class != Class::EntryReturned || (entry && retired))
            && (self.class != Class::DeferredImport || (c[4] != 0 && self.private[4] != NONE))
            && (self.identity.is_empty() || self.class == Class::DeferredImport)
            && (self.import_call.is_none() || (executed && self.phase == "import" && self.class != Class::EntryReturned))
            && (executed || (c[8] == 0 && c[9] == 0 && self.phase == "none"))
            && (self.stage >= Stage::Link || c[2..8] == [0; 6])
    }
}

#[cfg(test)]
mod tests {
    use super::super::DEFAULT_BUDGET;
    use super::*;

    fn sample() -> Record {
        let mut record = Record::new(3, true, MainOwner::EntryOwnsInitFini, true, DEFAULT_BUDGET);
        record.delegated = 1;
        record.stage = Stage::Run;
        record.class = Class::DeferredImport;
        record.code = "missing-import".into();
        record.phase = "import".into();
        record.flags |= FIRST_REACHED | FIRST_RETIRED | INITIALIZED | ENTRY_STARTED;
        record.counts[1..14].copy_from_slice(&[1024, 2, 3, 2, 1, 4, 4, 10, 12, 3, 64, 1, 1]);
        record.private = [0, 16, 0, 32, 0, 5];
        record.identity = "AAAAAAAAAAA:libX:libX".into();
        record
    }

    #[test]
    fn presentation_counts_require_execution_even_when_profile_is_installed() {
        let mut r = Record::new(1, false, MainOwner::Loader, false, 1);
        r.refuse(Stage::Dispatcher, "x-y");
        r.gpu = super::super::gpu_profile::parse_flag(
            super::super::gpu_profile::PRESENT_FLAG,
            "0:rgba8-srgb:0x1",
        )
        .unwrap();
        r.gpu[3] = 1;
        r.gpu[4] = 1;
        assert_eq!(Record::decode(&r.encode()), Some(r.clone()));
        for field in [11, 12, 13] {
            let mut bad = r.clone();
            bad.gpu[11] = 1;
            bad.gpu[field] = 1;
            assert!(super::super::gpu_profile::consistent(&bad.gpu));
            assert_eq!(Record::decode(&bad.encode()), None);
        }
    }

    #[test]
    fn the_record_round_trips_and_every_stage_and_class_is_encodable() {
        let good = sample();
        assert_eq!(Record::decode(&good.encode()), Some(good));
        for stage in Stage::ALL {
            let mut r = Record::new(1, false, MainOwner::Loader, false, 1);
            r.refuse(stage, "x-y");
            if stage == Stage::Run {
                continue;
            }
            assert_eq!(Record::decode(&r.encode()), Some(r), "{stage:?}");
        }
        for class in Class::ALL {
            assert_eq!(Class::ALL[class as usize], class);
        }
    }

    #[test]
    fn private_import_calls_round_trip_and_refuse_stale_or_malformed_payloads() {
        let call = Request {
            import: ImportId(0xfedc_1234),
            rsp: GuestVa(u64::MAX),
            args: [0, 1, u64::MAX, 1 << 63, 7, 9],
        };
        let mut good = sample();
        good.import_call = Some(call);
        assert_eq!(Record::decode(&good.encode()), Some(good.clone()));
        for (word, value) in [(0, 2u64), (1, u64::from(u32::MAX) + 1)] {
            let mut bad = good.encode();
            bad[CALL_AT + word * 8..CALL_AT + (word + 1) * 8].copy_from_slice(&value.to_le_bytes());
            assert_eq!(Record::decode(&bad), None);
        }
        // An absent payload must be entirely zero, not hidden trailing data.
        let mut absent = sample().encode();
        absent[CALL_AT + 24] = 1;
        assert_eq!(Record::decode(&absent), None);
        good.class = Class::Execution;
        good.identity.clear();
        good.phase = "instruction".into();
        assert_eq!(Record::decode(&good.encode()), None);
        good.import_call = None;
        assert_eq!(Record::decode(&good.encode()), Some(good));
        let mut before_run = Record::new(1, false, MainOwner::Loader, false, 1);
        before_run.import_call = Some(call);
        assert_eq!(Record::decode(&before_run.encode()), None);
    }

    #[test]
    fn the_parent_refuses_malformed_or_inconsistent_records() {
        let good = sample().encode();
        let mut cases: Vec<[u8; RECORD_BYTES]> = Vec::new();
        for (index, value) in [
            (0, b'X'),
            (8, 99),
            (9, 99),
            (11, 2),
            (12, 9),
            (13, 1),
            (15, 1),
            (16, b'A'),
            (17, b' '),
        ] {
            let mut bad = good;
            bad[index] = value;
            cases.push(bad);
        }
        let mutate = |f: &dyn Fn(&mut Record)| {
            let mut r = sample();
            f(&mut r);
            r.encode()
        };
        // Refused stages carry no execution flags, steps or phase; a deferred
        // import needs a trap import and its row; an entry needs initialization;
        // steps never exceed budget used; the budget and input bytes stay bounded.
        cases.push(mutate(&|r| r.stage = Stage::Admission));
        cases.push(mutate(&|r| r.counts[1] = MAX_INPUT + 1));
        cases.push(mutate(&|r| r.counts[4] = 0));
        cases.push(mutate(&|r| r.private[4] = NONE));
        cases.push(mutate(&|r| r.flags &= !INITIALIZED));
        cases.push(mutate(&|r| r.flags &= !FIRST_REACHED));
        cases.push(mutate(&|r| r.counts[8] = r.counts[9] + 1));
        cases.push(mutate(&|r| r.counts[14] = 0));
        cases.push(mutate(&|r| r.counts[14] = MAX_BUDGET + 1));
        cases.push(mutate(&|r| r.counts[0] = 0));
        cases.push(mutate(&|r| r.class = Class::Refused));
        // Delegation needs the option, a reached lifecycle and fewer
        // modules than the set; unknown option bits refuse.
        cases.push(mutate(&|r| r.options = 0));
        // Completed calls never exceed planned calls; a deferred import stops in
        // the import phase; deferred entries stay within the loader cap.
        cases.push(mutate(&|r| r.counts[7] = r.counts[6] + 1));
        cases.push(mutate(&|r| r.counts[7] = r.counts[6] - 1));
        cases.push(mutate(&|r| r.phase = "instruction".into()));
        cases.push(mutate(&|r| r.counts[3] = MAX_DEFERRED_ENTRIES + 1));
        cases.push(mutate(&|r| r.identity = "a b".into()));
        cases.push(mutate(&|r| {
            r.class = Class::Budget;
            r.private[4] = NONE;
        }));
        cases.push(mutate(&|r| r.options = 8));
        cases.push(mutate(&|r| r.delegated = 3));
        cases.push(mutate(&|r| {
            r.refuse(Stage::Lifecycle, "init-record");
            r.flags &= !(FIRST_REACHED | FIRST_RETIRED | INITIALIZED | ENTRY_STARTED);
            r.counts[8] = 0;
            r.counts[9] = 0;
            r.phase = "none".into();
        }));
        cases.push(mutate(&|r| {
            r.class = Class::EntryReturned;
            r.flags &= !ENTRY_STARTED;
        }));
        // More trap imports than deferred entries; budget used beyond the
        // step budget plus one per planned initializer call and the entry.
        cases.push(mutate(&|r| r.counts[4] = r.counts[3] + 1));
        cases.push(mutate(&|r| r.counts[9] = r.counts[14] + r.counts[6] + 2));
        // A refusal before linking carries no link, admission or lifecycle
        // counts; the same refusal without them is a valid record.
        let before_link = |counts: [u64; 6]| {
            let mut r = sample();
            r.refuse(Stage::Plan, "plan-limit");
            r.flags &= !(FIRST_REACHED | FIRST_RETIRED | INITIALIZED | ENTRY_STARTED);
            r.delegated = 0;
            r.identity.clear();
            r.counts[2..8].copy_from_slice(&counts);
            r.counts[8] = 0;
            r.counts[9] = 0;
            r.phase = "none".into();
            r
        };
        let valid = before_link([0; 6]);
        assert_eq!(Record::decode(&valid.encode()), Some(valid));
        cases.push(before_link([2, 3, 2, 1, 4, 4]).encode());
        for (i, bad) in cases.iter().enumerate() {
            assert_eq!(Record::decode(bad), None, "case {i}");
        }
        assert_eq!(Record::decode(&good[..RECORD_BYTES - 1]), None);
    }
}
