//! Initializer/finalizer lifecycle: a pure order planner and a one-call-at-a-time
//! state machine over a caller trait. See docs/INIT_LIFECYCLE.md.
//!
//! Planning reads loader-owned DT_PREINIT_ARRAY/DT_INIT_ARRAY/DT_FINI_ARRAY entries from
//! relocated guest memory through checked `nw-memory` reads, never from the
//! loader's pre-relocation `Initialization::values`. Nothing runs until every
//! loader-owned target has been read and admitted. Explicit CRT-owned preinit
//! spans are retained without reading their slots; actual guest reads and calls
//! are checked during execution. Initializer side effects are not rolled back:
//! a failure records its call and stops.
#![forbid(unsafe_code)]

use nw_loader::container::dynamic::{Initialization, MAX_ARRAY_ENTRIES, MAX_PROCESS_ARRAY_ENTRIES};
use nw_loader::container::linkage::MAX_DECLARATIONS;
use nw_loader::container::sparse::{ModulePlacement, Role};
use nw_memory::{GuestVa, Memory};

mod ownership;
mod watch;
pub use ownership::{DelegatedPreinit, Ownership, crt_owned_shared_preinit};
pub(crate) use watch::SlotWatch;

/// Hard upper bounds, shared with the loader so they cannot drift. A caller's
/// [`InitCaps`] may be lower, never higher.
pub const MAX_INIT_MODULES: usize = nw_loader::MAX_MODULES;
/// Dependency edges across the set: each is one linkage declaration.
pub const MAX_INIT_EDGES: usize = MAX_DECLARATIONS;
/// Array entries across every module and phase: the inspection array budget.
pub const MAX_INIT_ENTRIES: usize = MAX_PROCESS_ARRAY_ENTRIES;

const DT_INIT: u64 = 12;
const DT_FINI: u64 = 13;
const DT_INIT_ARRAY: u64 = 25;
const DT_FINI_ARRAY: u64 = 26;
const DT_PREINIT_ARRAY: u64 = 32;
const TAGS: [u64; 5] = [
    DT_INIT,
    DT_FINI,
    DT_INIT_ARRAY,
    DT_FINI_ARRAY,
    DT_PREINIT_ARRAY,
];
const WORD: u64 = 8;

/// Caller limits, checked before ordering or reading memory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InitCaps {
    pub modules: usize,
    pub edges: usize,
    pub entries: usize,
}
impl InitCaps {
    pub const MAX: Self = Self {
        modules: MAX_INIT_MODULES,
        edges: MAX_INIT_EDGES,
        entries: MAX_INIT_ENTRIES,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Preinit,
    Init,
    InitArray,
    FiniArray,
    Fini,
}

/// Explicit ownership selected by a researched entry/CRT profile, never inferred
/// from the ELF OSABI or from an empty array in unrelocated input.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MainOwner {
    #[default]
    Loader,
    /// The entry/CRT calls main DT_INIT and owns DT_FINI. Nonempty standard
    /// main arrays are unsupported in this bounded policy. Main is excluded
    /// from this lifecycle's loader-owned completion and finalization lists.
    EntryOwnsInitFini,
}

/// One module of the set. Its position in the input slice is its identity, as
/// in `LinkageReport` module indexes. `placement` supplies role and bias.
pub struct InitModule<'a> {
    pub placement: ModulePlacement,
    /// Dependencies (positions in the input slice), in declaration order.
    pub needed: &'a [usize],
    /// The module's `dynamic::Metadata::initialization()` records.
    pub records: &'a [Initialization],
}

/// One guest call. `index` is the entry's position in its original array
/// (skipped entries keep their positions); it is 0 for DT_INIT/DT_FINI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InitCall {
    pub module: usize,
    pub phase: Phase,
    pub index: usize,
    pub target: GuestVa,
}

/// How one module's initializers are called (#140): the argument registers
/// every one of its calls receives and, optionally, the C `int` status its
/// DT_INIT must return. A runner takes one optional profile per module
/// position; a module without one has no verified caller convention, so
/// none of its initializers runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CallerProfile {
    /// RDI, RSI, RDX, RCX, R8, R9.
    pub args: [u64; 6],
    /// When set, the module's DT_INIT must return this status in EAX (the
    /// psABI leaves RAX's upper half undefined for an `int`), else the call
    /// fails with [`crate::Error::InitStatus`]. Array entries return
    /// nothing, so their RAX is never read.
    pub init_status: Option<i32>,
}
impl CallerProfile {
    /// The companion C-library initializer: three zero arguments and status
    /// 0. Its DT_INIT passes its first two arguments only to a nonnull
    /// third-argument callback and otherwise returns 0, so null arguments
    /// select the callback-free path and its status is checked, not ignored.
    pub const C_LIBRARY: Self = Self {
        args: [0; 6],
        init_status: Some(0),
    };
    /// Authored registers whose status is not consumed.
    pub const fn unchecked(args: [u64; 6]) -> Self {
        Self {
            args,
            init_status: None,
        }
    }
}

/// Makes guest calls. #63 implements it over the admitted CPU profile; tests
/// use a recording model.
pub trait InitCaller {
    fn call(&mut self, call: InitCall) -> Result<(), crate::Error>;
}

/// The failed call and its error. Earlier calls' side effects remain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Failure {
    pub call: InitCall,
    pub error: crate::Error,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    /// A cap was exceeded, or a cap itself is above its hard bound.
    Limit,
    /// The set does not contain exactly one `Role::Main` module.
    MainModule,
    /// Entry-owned main init/fini combined with nonempty standard main
    /// arrays; or a CRT entry (`InitializedEntry::crt`) whose lifecycle is
    /// not entry-owned, so the loader would run main's DT_INIT a second time.
    MainOwnership,
    /// Invalid shared-module preinit delegation, or no nonempty preinit/DT_INIT.
    PreinitOwnership { module: usize },
    /// A dependency outside the set.
    Dependency { module: usize },
    /// Dependency cycle, as module positions: each one needs the next, and
    /// the last needs the first. Rejected in the first profile.
    Cycle(Box<[usize]>),
    /// Not reachable from main through dependencies. Preloading is not
    /// supported in the first profile.
    Unreachable { module: usize },
    /// Unknown/repeated tag, or nonempty shared preinit without explicit ownership.
    Record { module: usize },
    /// Misaligned or overflowing array, or an overflowing DT_INIT/DT_FINI.
    Address { module: usize, phase: Phase },
    Memory {
        module: usize,
        phase: Phase,
        error: nw_memory::Error,
    },
    /// The caller does not admit this target. Nothing ran.
    Unadmitted(InitCall),
    /// A call is already in flight.
    Reentry,
    /// This phase already ran (or finalization already started).
    Duplicate,
    /// Out of order: no call in flight, or finalization before initialization ended.
    Order,
    /// A guest call failed; the lifecycle records it and stops.
    Failed(Failure),
}
impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Limit => "init-limit",
            Self::MainModule => "init-main-module",
            Self::MainOwnership => "init-main-ownership",
            Self::PreinitOwnership { .. } => "init-preinit-ownership",
            Self::Dependency { .. } => "init-dependency",
            Self::Cycle(_) => "init-dependency-cycle",
            Self::Unreachable { .. } => "init-unreachable-module",
            Self::Record { .. } => "init-record",
            Self::Address { .. } => "init-address",
            Self::Memory { .. } => "guest-memory-error",
            Self::Unadmitted(_) => "init-unadmitted-target",
            Self::Reentry => "init-reentry",
            Self::Duplicate => "init-duplicate-run",
            Self::Order => "init-order",
            Self::Failed(_) => "init-call-failed",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    /// Initialization not finished; no call in flight.
    Initializing,
    InitCall(InitCall),
    Initialized,
    InitFailed(Failure),
    /// The owner stopped initialization between calls (for example the
    /// contained process was cancelled).
    InitAborted,
    /// Finalization not finished; no call in flight.
    Finalizing,
    FiniCall(InitCall),
    Finalized,
    FiniFailed(Failure),
}

/// The planned calls and their progress for one process.
#[derive(Debug)]
pub struct Lifecycle {
    main_owner: MainOwner,
    shared_preinit: Box<[DelegatedPreinit]>,
    /// Loader-owned module positions, dependencies first, loader-owned main last.
    order: Box<[usize]>,
    /// Preinit, then each module's DT_INIT and DT_INIT_ARRAY in `order`.
    init: Box<[InitCall]>,
    /// `init[..ends[p]]` must succeed for `order[p]` to have completed.
    ends: Box<[usize]>,
    /// Each module's DT_FINI_ARRAY (reversed) then DT_FINI, in reverse `order`.
    fini: Box<[InitCall]>,
    /// Start of `order[p]`'s block in `fini`.
    fini_starts: Box<[usize]>,
    state: State,
    /// Next or in-flight initializer; frozen once initialization ends.
    cursor: usize,
    fini_cursor: usize,
}

struct Records<'a>([Option<&'a Initialization>; 5]);
impl<'a> Records<'a> {
    fn new(
        module: usize,
        m: &'a InitModule<'_>,
        main: bool,
        delegated: bool,
    ) -> Result<Self, Error> {
        let mut slots = [None; 5];
        for r in m.records {
            let slot = TAGS
                .iter()
                .position(|&t| t == r.tag)
                .ok_or(Error::Record { module })?;
            if slots[slot].replace(r).is_some()
                || (r.tag == DT_PREINIT_ARRAY && !main && !delegated && !r.values.is_empty())
            {
                return Err(Error::Record { module });
            }
        }
        Ok(Self(slots))
    }
    fn get(&self, tag: u64) -> Option<&'a Initialization> {
        self.0[TAGS.iter().position(|&t| t == tag)?]
    }
}

/// Dependency post-order from main, as rtld's startup
/// `initlist_for_loaded_obj(main, preload_tail)`: main has no preloaded
/// successors, so every library is reached through `initlist_add_neededs`,
/// which visits a module's dependencies in reverse declaration order.
/// Iterative, O(M + E). A gray dependency is a back edge, so a cycle; a module
/// left white is unreachable from main.
fn post_order(modules: &[InitModule<'_>], main: usize) -> Result<Vec<usize>, Error> {
    const WHITE: u8 = 0;
    const GRAY: u8 = 1;
    const BLACK: u8 = 2;
    let mut colour = vec![WHITE; modules.len()];
    let mut depth = vec![0usize; modules.len()];
    let mut stack: Vec<(usize, usize)> = Vec::with_capacity(modules.len());
    let mut order = Vec::with_capacity(modules.len());
    colour[main] = GRAY;
    stack.push((main, modules[main].needed.len()));
    while let Some(top) = stack.last_mut() {
        let (module, cursor) = *top;
        if cursor == 0 {
            stack.pop();
            colour[module] = BLACK;
            order.push(module);
            continue;
        }
        top.1 -= 1;
        let dependency = modules[module].needed[cursor - 1];
        match colour[dependency] {
            WHITE => {
                colour[dependency] = GRAY;
                depth[dependency] = stack.len();
                stack.push((dependency, modules[dependency].needed.len()));
            }
            GRAY => {
                let cycle = stack[depth[dependency]..].iter().map(|&(m, _)| m);
                return Err(Error::Cycle(cycle.collect()));
            }
            _ => {}
        }
    }
    if let Some(module) = colour.iter().position(|&c| c == WHITE) {
        return Err(Error::Unreachable { module });
    }
    Ok(order)
}

/// Planning context: the module set, where arrays are read and who admits targets.
struct Builder<'a, A> {
    modules: &'a [InitModule<'a>],
    memory: &'a Memory,
    admit: A,
}
impl<A: Fn(GuestVa) -> bool> Builder<'_, A> {
    fn address(&self, module: usize, offset: u64, phase: Phase) -> Result<u64, Error> {
        let bias = self.modules[module].placement.bias;
        bias.checked_add(offset)
            .ok_or(Error::Address { module, phase })
    }

    /// The relocated, word-aligned, non-wrapping span of a nonempty array
    /// record. Shared by loader-read and CRT-delegated arrays. O(1).
    fn span(
        &self,
        module: usize,
        record: &Initialization,
        phase: Phase,
    ) -> Result<nw_memory::ByteRange, Error> {
        let start = self.address(module, record.address, phase)?;
        // values.len() <= MAX_ARRAY_ENTRIES, checked by the caps pass.
        let bytes = record.values.len() as u64 * WORD;
        if !start.is_multiple_of(WORD) {
            return Err(Error::Address { module, phase });
        }
        nw_memory::ByteRange::new(GuestVa(start), bytes)
            .map_err(|_| Error::Address { module, phase })
    }

    /// Reads one array's entries and appends the calls it makes, skipping the
    /// entries FreeBSD rtld skips. `reverse` yields the entries last to first.
    fn array(
        &self,
        out: &mut Vec<InitCall>,
        module: usize,
        record: Option<&Initialization>,
        phase: Phase,
        reverse: bool,
    ) -> Result<(), Error> {
        let count = record.map_or(0, |r| r.values.len());
        let Some(record) = record.filter(|_| count != 0) else {
            return Ok(());
        };
        let span = self.span(module, record, phase)?;
        let mut raw = vec![0u8; span.len() as usize];
        self.memory
            .read_exact(span.start(), &mut raw)
            .map_err(|error| Error::Memory {
                module,
                phase,
                error,
            })?;
        let entries = raw
            .as_chunks::<8>()
            .0
            .iter()
            .map(|b| u64::from_le_bytes(*b));
        let mut push = |(index, value): (usize, u64)| {
            // rtld: init/fini arrays skip 0, 1 and -1; the preinit array 0 and 1.
            if value == 0 || value == 1 || (value == u64::MAX && phase != Phase::Preinit) {
                return Ok(());
            }
            self.single(out, module, phase, index, value)
        };
        if reverse {
            entries.enumerate().rev().try_for_each(&mut push)
        } else {
            entries.enumerate().try_for_each(&mut push)
        }
    }

    /// DT_INIT/DT_FINI hold module-relative addresses; 0 means none.
    fn function(
        &self,
        out: &mut Vec<InitCall>,
        module: usize,
        record: Option<&Initialization>,
        phase: Phase,
    ) -> Result<(), Error> {
        match record {
            Some(r) if r.address != 0 => {
                let target = self.address(module, r.address, phase)?;
                self.single(out, module, phase, 0, target)
            }
            _ => Ok(()),
        }
    }

    fn single(
        &self,
        out: &mut Vec<InitCall>,
        module: usize,
        phase: Phase,
        index: usize,
        target: u64,
    ) -> Result<(), Error> {
        let call = InitCall {
            module,
            phase,
            index,
            target: GuestVa(target),
        };
        if !(self.admit)(call.target) {
            return Err(Error::Unadmitted(call));
        }
        out.push(call);
        Ok(())
    }
}

impl Lifecycle {
    /// Plans every call. For M modules, E edges and A array entries:
    /// O(M + E + A) time and O(M + A) memory, with at most 2M + 1 checked
    /// reads (one per array). Runs after relocation, so array entries are final
    /// guest addresses. `admit` decides, for every target of every phase before
    /// the first call, whether it is an admitted call target (#63).
    pub fn new(
        modules: &[InitModule<'_>],
        memory: &Memory,
        caps: InitCaps,
        admit: impl Fn(GuestVa) -> bool,
    ) -> Result<Self, Error> {
        Self::with_main_owner(modules, memory, caps, MainOwner::Loader, admit)
    }

    /// Plans only loader-owned work under an explicit main ownership policy.
    /// Graph, record and count validation still includes main. Entry-owned main
    /// is absent from `order`, `completed` and every call list; `Initialized` and
    /// `Finalized` never claim that delegated CRT work executed.
    ///
    /// Nonempty main preinit/init/fini arrays reject even when their raw or
    /// relocated slots are all zero. Their ownership is not specified here.
    /// Filtering adds O(M) to `new`'s existing O(M+E+A) time, no new allocation.
    pub fn with_main_owner(
        modules: &[InitModule<'_>],
        memory: &Memory,
        caps: InitCaps,
        main_owner: MainOwner,
        admit: impl Fn(GuestVa) -> bool,
    ) -> Result<Self, Error> {
        Self::with_ownership(
            modules,
            memory,
            caps,
            Ownership {
                main: main_owner,
                shared_preinit: &[],
            },
            admit,
        )
    }

    /// Plans loader calls under explicit main and shared-preinit ownership.
    /// Delegated preinit slots are neither read nor separately scheduled: their
    /// module's retained DT_INIT owns them. Its actual guest accesses and calls
    /// remain subject to canonical execution checks. No code pattern selects
    /// this policy, and it does not prove that the CRT executes its arrays.
    ///
    /// # Errors
    /// Returns [`Error::PreinitOwnership`] for duplicate/invalid module choices
    /// or missing nonempty preinit/nonzero DT_INIT. All existing graph, record,
    /// cap, memory and call-admission errors still apply to loader-owned work.
    pub fn with_ownership(
        modules: &[InitModule<'_>],
        memory: &Memory,
        caps: InitCaps,
        ownership: Ownership<'_>,
        admit: impl Fn(GuestVa) -> bool,
    ) -> Result<Self, Error> {
        let main_owner = ownership.main;
        if caps.modules > MAX_INIT_MODULES
            || caps.edges > MAX_INIT_EDGES
            || caps.entries > MAX_INIT_ENTRIES
            || modules.len() > caps.modules
        {
            return Err(Error::Limit);
        }
        let (mut edges, mut entries) = (0usize, 0usize);
        for (i, m) in modules.iter().enumerate() {
            if m.records.len() > TAGS.len() {
                return Err(Error::Record { module: i });
            }
            edges += m.needed.len();
            for r in m.records {
                if r.values.len() > MAX_ARRAY_ENTRIES {
                    return Err(Error::Limit);
                }
                entries += r.values.len();
            }
            if edges > caps.edges || entries > caps.entries {
                return Err(Error::Limit);
            }
        }
        let mut mains = modules
            .iter()
            .enumerate()
            .filter(|(_, m)| m.placement.role == Role::Main);
        let main = match (mains.next(), mains.next()) {
            (Some((i, _)), None) => i,
            _ => return Err(Error::MainModule),
        };
        let delegated = ownership::delegated(modules, ownership.shared_preinit)?;
        let mut records = Vec::with_capacity(modules.len());
        for (i, m) in modules.iter().enumerate() {
            if m.needed.iter().any(|&d| d >= modules.len()) {
                return Err(Error::Dependency { module: i });
            }
            let r = Records::new(i, m, i == main, delegated[i])?;
            if delegated[i]
                && (r.get(DT_PREINIT_ARRAY).is_none_or(|r| r.values.is_empty())
                    || r.get(DT_INIT).is_none_or(|r| r.address == 0))
            {
                return Err(Error::PreinitOwnership { module: i });
            }
            records.push(r);
        }
        let mut order = post_order(modules, main)?;
        if main_owner == MainOwner::EntryOwnsInitFini {
            if [DT_PREINIT_ARRAY, DT_INIT_ARRAY, DT_FINI_ARRAY]
                .iter()
                .any(|&tag| records[main].get(tag).is_some_and(|r| !r.values.is_empty()))
            {
                return Err(Error::MainOwnership);
            }
            order.retain(|&i| i != main);
        }

        let b = Builder {
            modules,
            memory,
            admit,
        };
        let mut shared_preinit = Vec::with_capacity(ownership.shared_preinit.len());
        for &module in ownership.shared_preinit {
            let r = &records[module];
            let preinit = r
                .get(DT_PREINIT_ARRAY)
                .ok_or(Error::PreinitOwnership { module })?;
            let init = r.get(DT_INIT).ok_or(Error::PreinitOwnership { module })?;
            let array = b.span(module, preinit, Phase::Preinit)?;
            shared_preinit.push(DelegatedPreinit {
                module,
                array,
                initializer: GuestVa(b.address(module, init.address, Phase::Init)?),
            });
        }
        let mut init = Vec::with_capacity(entries + 2 * modules.len());
        let mut ends = Vec::with_capacity(modules.len());
        if main_owner == MainOwner::Loader {
            let preinit = records[main].get(DT_PREINIT_ARRAY);
            b.array(&mut init, main, preinit, Phase::Preinit, false)?;
        }
        for &i in &order {
            let r = &records[i];
            b.function(&mut init, i, r.get(DT_INIT), Phase::Init)?;
            b.array(&mut init, i, r.get(DT_INIT_ARRAY), Phase::InitArray, false)?;
            ends.push(init.len());
        }
        let mut fini = Vec::with_capacity(entries + modules.len());
        let mut fini_starts = vec![0; order.len()];
        for (p, &i) in order.iter().enumerate().rev() {
            fini_starts[p] = fini.len();
            let r = &records[i];
            b.array(&mut fini, i, r.get(DT_FINI_ARRAY), Phase::FiniArray, true)?;
            b.function(&mut fini, i, r.get(DT_FINI), Phase::Fini)?;
        }
        Ok(Self {
            main_owner,
            shared_preinit: shared_preinit.into_boxed_slice(),
            order: order.into_boxed_slice(),
            init: init.into_boxed_slice(),
            ends: ends.into_boxed_slice(),
            fini: fini.into_boxed_slice(),
            fini_starts: fini_starts.into_boxed_slice(),
            state: State::Initializing,
            cursor: 0,
            fini_cursor: 0,
        })
    }

    /// The selected ownership, retained even after all loader-owned work ends.
    pub fn main_owner(&self) -> MainOwner {
        self.main_owner
    }
    /// Exact preinit spans and DT_INIT owners, in caller-selected module order.
    /// Retained after failure/finalization; this records policy, not execution.
    pub fn shared_preinit(&self) -> &[DelegatedPreinit] {
        &self.shared_preinit
    }
    /// Loader-owned module positions in initialization order.
    pub fn order(&self) -> &[usize] {
        &self.order
    }
    pub fn init_calls(&self) -> &[InitCall] {
        &self.init
    }
    /// Finalization calls of every loader-owned module, as if all had completed.
    pub fn fini_calls(&self) -> &[InitCall] {
        &self.fini
    }
    pub fn state(&self) -> State {
        self.state
    }
    /// The canonical startup owner must execute every initializer itself;
    /// externally advanced progress is not proof of calls on that thread.
    pub(crate) fn is_fresh(&self) -> bool {
        self.state == State::Initializing && self.cursor == 0
    }
    /// Modules whose every initializer returned, in initialization order.
    /// Observable at any time: during initialization it grows as calls return.
    /// O(log M).
    pub fn completed(&self) -> &[usize] {
        // Calls before `cursor` returned; the in-flight or failed one did not.
        &self.order[..self.ends.partition_point(|&end| end <= self.cursor)]
    }

    /// Next initializer, marking it in flight, or `None` once all returned.
    pub fn begin_init(&mut self) -> Result<Option<InitCall>, Error> {
        match self.state {
            State::Initializing => {}
            State::InitCall(_) | State::FiniCall(_) => return Err(Error::Reentry),
            _ => return Err(Error::Duplicate),
        }
        let Some(&call) = self.init.get(self.cursor) else {
            self.state = State::Initialized;
            return Ok(None);
        };
        self.state = State::InitCall(call);
        Ok(Some(call))
    }

    /// Stops initialization between calls. Completed modules stay completed
    /// and can be finalized; the remaining initializers never run.
    pub fn abort(&mut self) -> Result<(), Error> {
        match self.state {
            State::Initializing => {
                self.state = State::InitAborted;
                Ok(())
            }
            State::InitCall(_) | State::FiniCall(_) => Err(Error::Reentry),
            _ => Err(Error::Order),
        }
    }

    /// Starts or continues finalization of the completed modules, in reverse.
    pub fn begin_fini(&mut self) -> Result<Option<InitCall>, Error> {
        match self.state {
            State::Initialized | State::InitFailed(_) | State::InitAborted => {
                self.fini_cursor = match self.completed().len() {
                    0 => self.fini.len(),
                    c => self.fini_starts[c - 1],
                };
                self.state = State::Finalizing;
            }
            State::Finalizing => {}
            State::InitCall(_) | State::FiniCall(_) => return Err(Error::Reentry),
            State::Initializing => return Err(Error::Order),
            State::Finalized | State::FiniFailed(_) => return Err(Error::Duplicate),
        }
        let Some(&call) = self.fini.get(self.fini_cursor) else {
            self.state = State::Finalized;
            return Ok(None);
        };
        self.state = State::FiniCall(call);
        Ok(Some(call))
    }

    /// Records the in-flight call's result.
    pub fn finish(&mut self, result: Result<(), crate::Error>) -> Result<(), Error> {
        let (call, fini) = match self.state {
            State::InitCall(c) => (c, false),
            State::FiniCall(c) => (c, true),
            _ => return Err(Error::Order),
        };
        if let Err(error) = result {
            let failure = Failure { call, error };
            self.state = if fini {
                State::FiniFailed(failure)
            } else {
                State::InitFailed(failure)
            };
            return Err(Error::Failed(failure));
        }
        if fini {
            self.fini_cursor += 1;
            self.state = State::Finalizing;
        } else {
            self.cursor += 1;
            self.state = State::Initializing;
        }
        Ok(())
    }

    /// Runs every remaining initializer, one call at a time. A delegated
    /// preinit span is not checked for consumption here; use
    /// `GuestThread::run_initialized` for that guarantee.
    pub fn run_init(&mut self, caller: &mut impl InitCaller) -> Result<(), Error> {
        while let Some(call) = self.begin_init()? {
            self.finish(caller.call(call))?;
        }
        Ok(())
    }

    /// Runs the finalizers of the completed modules, one call at a time.
    pub fn run_fini(&mut self, caller: &mut impl InitCaller) -> Result<(), Error> {
        while let Some(call) = self.begin_fini()? {
            self.finish(caller.call(call))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
