//! Initial guest context for a started thread: entry PC, argument registers,
//! RSP, thread pointer and the stack frame, for the SysV x86-64 guest ABI.
//! See docs/TLS_LIFECYCLE.md.
//!
//! Building a context writes the frame to the thread's guest stack in one
//! checked copy and runs nothing. A [`GuestCaller`] (#63) consumes it.
#![forbid(unsafe_code)]

use nw_memory::{ByteRange, GuestVa};

use super::{Error, TcbGuard, ThreadBlock, ThreadPool, WORD, pool::Port};

/// argv plus envp strings.
pub const MAX_ENTRY_STRINGS: usize = 1024;
/// Auxiliary vector pairs, excluding the terminator.
pub const MAX_ENTRY_AUXV: usize = 64;
/// Whole frame: return address, argument block, strings and padding.
pub const MAX_ENTRY_FRAME_BYTES: u64 = 64 << 10;
/// Return address of a call entry. Non-canonical under 48- and 57-bit
/// addressing, so it is never a mapped guest address, and a native `ret` to it
/// faults. The #63 bridge recognises a return with a checked compare
/// ([`EntryContext::is_return`]) before the derived-code lookup of a `RET` or
/// indirect target; it never relies on the fault. That a missed compare still
/// faults depends on #63 stopping on a non-canonical target rather than
/// masking it.
pub const RETURN_SENTINEL: GuestVa = GuestVa(0x8000_0000_0000_0000);
const STACK_ALIGN: u64 = 16;

/// How the target is entered (SysV x86-64 psABI).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryKind {
    /// Function call: [`RETURN_SENTINEL`] at `[rsp]`, `(rsp + 8) % 16 == 0`.
    Call,
    /// Process entry (psABI 3.4.1): no return address, `rsp % 16 == 0` and
    /// `[rsp]` is argc. Requires an argument block.
    Process,
}

/// Value of one argument register.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arg {
    Value(u64),
    /// Guest address of the argument block (its argc word).
    Block,
    /// Guest address of argv[0]'s pointer word.
    Argv,
    /// Guest address of envp[0]'s pointer word.
    Envp,
    /// Guest address of the first auxv pair.
    Auxv,
}

/// psABI process argument block: argc, argv pointers, 0, envp pointers, 0,
/// auxv (type, value) pairs, (0, 0), then the NUL-terminated strings (argv then
/// envp, in order) and zero padding to 16 bytes. Strings must not contain NUL
/// and auxv types must be nonzero; the terminators are added here.
#[derive(Clone, Copy, Debug, Default)]
pub struct ArgBlock<'a> {
    pub argv: &'a [&'a [u8]],
    pub envp: &'a [&'a [u8]],
    pub auxv: &'a [(u64, u64)],
}

#[derive(Clone, Copy, Debug)]
pub struct EntryRequest<'a> {
    /// Entry PC. Not admitted here: the #63 call-target check owns that.
    pub target: GuestVa,
    pub kind: EntryKind,
    /// RDI, RSI, RDX, RCX, R8, R9.
    pub args: [Arg; 6],
    pub block: Option<ArgBlock<'a>>,
}
impl<'a> EntryRequest<'a> {
    /// The first-profile process entry, the FreeBSD amd64 start: a call entry
    /// (the sentinel at `[rsp]`, RSP + 8 16-byte aligned) with the argument
    /// block's address (its argc word) in RDI and the exit procedure in RSI,
    /// as `exec_setregs` and `rtld_start` do. Other registers are 0.
    pub fn freebsd_amd64_process(target: GuestVa, block: ArgBlock<'a>, exit: u64) -> Self {
        Self {
            target,
            kind: EntryKind::Call,
            args: [
                Arg::Block,
                Arg::Value(exit),
                Arg::Value(0),
                Arg::Value(0),
                Arg::Value(0),
                Arg::Value(0),
            ],
            block: Some(block),
        }
    }
    /// The main-CRT process entry admitted for #140: a call entry with the
    /// argument block's address in RDI and a callable `cleanup` in RSI, other
    /// registers 0. The block holds argc (whose low 32 bits the CRT reads)
    /// and the inline argv vector at +8, then an empty envp and auxv. The CRT
    /// passes main a null envp, and main stores its own `argv[0]` even when
    /// argc is 0: the block is on the writable stack. For argc 0 that store
    /// overwrites argv's terminator, and the empty envp's terminator at +16
    /// still ends the vector; for argc 1 or more the terminator is untouched.
    /// The argument getter services answer from this same block. Only
    /// the initialized session builds it, after checking that `cleanup` is
    /// callable on its Machine and the lifecycle leaves main's DT_INIT to
    /// the CRT.
    pub(crate) fn crt_process(target: GuestVa, argv: &'a [&'a [u8]], cleanup: GuestVa) -> Self {
        Self {
            target,
            kind: EntryKind::Call,
            args: [
                Arg::Block,
                Arg::Value(cleanup.0),
                Arg::Value(0),
                Arg::Value(0),
                Arg::Value(0),
                Arg::Value(0),
            ],
            block: Some(ArgBlock {
                argv,
                envp: &[],
                auxv: &[],
            }),
        }
    }
    /// The address of this request's argument block (its argc word) in the
    /// frame `entry` was prepared from it, `None` without a block. O(1).
    pub(crate) fn block_address(&self, entry: &Entry) -> Option<GuestVa> {
        self.block.as_ref()?;
        Some(GuestVa(entry.rsp.0 + head(self.kind)))
    }
}

/// Bytes below the argument block: the return address of a call entry.
fn head(kind: EntryKind) -> u64 {
    match kind {
        EntryKind::Call => WORD,
        EntryKind::Process => 0,
    }
}

/// The ABI-defined initial state of an outermost guest entry: PC, argument
/// registers, RSP, FS base and the stack frame. The rest of the SysV entry
/// state (RFLAGS.DF clear, MXCSR 0x1F80, x87 control word 0x37F, RBP 0 for a
/// process entry, AL for varargs calls) is the [`GuestCaller`]'s job. Holds
/// its thread mutably: one context per thread, and the thread cannot exit
/// while it exists.
#[derive(Debug)]
pub struct EntryContext<'t> {
    thread: &'t mut ThreadBlock,
    pc: GuestVa,
    rsp: GuestVa,
    args: [u64; 6],
    return_to: Option<GuestVa>,
    frame: ByteRange,
}
impl EntryContext<'_> {
    pub fn pc(&self) -> GuestVa {
        self.pc
    }
    pub fn rsp(&self) -> GuestVa {
        self.rsp
    }
    /// RDI, RSI, RDX, RCX, R8, R9.
    pub fn args(&self) -> [u64; 6] {
        self.args
    }
    /// FS base: the thread pointer of the started thread.
    pub fn tp(&self) -> GuestVa {
        self.thread.tp()
    }
    /// [`RETURN_SENTINEL`] for a call entry, `None` for a process entry.
    pub fn return_to(&self) -> Option<GuestVa> {
        self.return_to
    }
    /// Whether a `RET` or indirect transfer to `target`, leaving the stack
    /// pointer at `rsp_after` (after the return address was popped), is this
    /// entry's return. `Ok(true)` only for a call entry, only for
    /// [`RETURN_SENTINEL`] and only with `rsp_after == rsp() + 8`, the stack
    /// as the entry left it. The sentinel with any other stack pointer is
    /// [`Error::UnbalancedReturn`], never a clean return. Any other target, or
    /// a process entry, is `Ok(false)`. The bridge checks this before any
    /// derived-code lookup. O(1).
    pub fn is_return(&self, target: GuestVa, rsp_after: GuestVa) -> Result<bool, Error> {
        self.entry().is_return(target, rsp_after)
    }
    /// Stack bytes written for this entry: `[rsp, stack end)`.
    pub fn frame(&self) -> ByteRange {
        self.frame
    }
    /// The context's register values, without the thread borrow, for a
    /// runner that owns the thread itself (a guest thread). O(1).
    pub fn entry(&self) -> Entry {
        Entry {
            pc: self.pc,
            rsp: self.rsp,
            args: self.args,
            tp: self.thread.tp(),
            tcb: self.thread.tcb(),
            return_to: self.return_to,
        }
    }
}

/// The register values of an [`EntryContext`]: PC, RSP, argument registers,
/// thread pointer and return target. Plain values; whoever holds one must
/// own the thread it was prepared for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry {
    pub pc: GuestVa,
    pub rsp: GuestVa,
    /// RDI, RSI, RDX, RCX, R8, R9.
    pub args: [u64; 6],
    pub tp: GuestVa,
    /// The pool's emulator-written TCB/DTV words that a run refuses to touch
    /// ([`TcbGuard`]); [`TcbGuard::NONE`] without a pooled block.
    pub tcb: TcbGuard,
    /// [`RETURN_SENTINEL`] for a call entry, `None` for a process entry.
    pub return_to: Option<GuestVa>,
}
impl Entry {
    /// [`EntryContext::is_return`]. O(1).
    pub fn is_return(&self, target: GuestVa, rsp_after: GuestVa) -> Result<bool, Error> {
        if self.return_to != Some(target) {
            return Ok(false);
        }
        if self.rsp.0.checked_add(WORD) == Some(rsp_after.0) {
            Ok(true)
        } else {
            Err(Error::UnbalancedReturn)
        }
    }
}

/// Runs guest code from a context. #63 implements it; tests use a model that
/// checks bytes and registers without native execution.
pub trait GuestCaller {
    /// Runs until the guest returns to [`RETURN_SENTINEL`] or exits. Returns RAX.
    fn run(&mut self, context: &EntryContext<'_>) -> Result<u64, crate::Error>;
}

/// Byte sizes of one argument block.
struct Sizes {
    words: u64,
    strings: u64,
    block: u64,
}
/// Caps first, then one O(n + b) pass. Bounded by the caps, so the sums
/// cannot overflow, but they stay checked.
fn sizes(block: &ArgBlock) -> Result<Sizes, Error> {
    let count = block
        .argv
        .len()
        .checked_add(block.envp.len())
        .ok_or(Error::Overflow)?;
    if count > MAX_ENTRY_STRINGS || block.auxv.len() > MAX_ENTRY_AUXV {
        return Err(Error::Limit);
    }
    if block.auxv.iter().any(|&(kind, _)| kind == 0) {
        return Err(Error::Entry);
    }
    // Lengths first (O(count)), so the NUL scan is bounded by the byte cap.
    let mut strings = 0u64;
    for s in block.argv.iter().chain(block.envp) {
        strings = strings
            .checked_add(s.len() as u64 + 1)
            .ok_or(Error::Overflow)?;
        if strings > MAX_ENTRY_FRAME_BYTES {
            return Err(Error::Limit);
        }
    }
    if block.argv.iter().chain(block.envp).any(|s| s.contains(&0)) {
        return Err(Error::Entry);
    }
    // argc, argv, 0, envp, 0, auxv pairs, (0, 0).
    let words = (count as u64 + 2 * block.auxv.len() as u64 + 5) * WORD;
    let block = words
        .checked_add(strings)
        .and_then(|n| n.checked_next_multiple_of(STACK_ALIGN))
        .ok_or(Error::Overflow)?;
    Ok(Sizes {
        words,
        strings,
        block,
    })
}

/// Appends the block for guest address `at`. O(n + b).
fn encode(out: &mut Vec<u8>, block: &ArgBlock, sizes: &Sizes, at: u64) {
    let put = |out: &mut Vec<u8>, value: u64| out.extend_from_slice(&value.to_le_bytes());
    let mut string = at + sizes.words;
    put(out, block.argv.len() as u64);
    for list in [block.argv, block.envp] {
        for s in list {
            put(out, string);
            string += s.len() as u64 + 1;
        }
        put(out, 0);
    }
    for &(kind, value) in block.auxv.iter().chain(&[(0, 0)]) {
        put(out, kind);
        put(out, value);
    }
    for s in block.argv.iter().chain(block.envp) {
        out.extend_from_slice(s);
        out.push(0);
    }
    let pad = sizes.block - sizes.words - sizes.strings;
    out.resize(out.len() + pad as usize, 0);
}

impl ThreadPool {
    /// Builds the outermost entry context of a running thread from this pool
    /// and writes its frame at the top of the thread's (idle) stack in one
    /// checked write. Nested entries (callbacks below RSP - 128) are a later
    /// slice. Caps are checked before any work; on failure nothing is written
    /// and no context exists. O(n + b) time and transient memory for n
    /// argv/envp/auxv entries and b string bytes, plus one O(log M + b) write.
    ///
    /// The context borrows the thread mutably, so one thread cannot have two
    /// live contexts (whose frames would overlap):
    ///
    /// ```compile_fail,E0499
    /// # use nw_exec::tls::{EntryRequest, ThreadBlock, ThreadPool};
    /// fn two(pool: &ThreadPool, thread: &mut ThreadBlock, request: &EntryRequest) {
    ///     let first = pool.prepare_entry(thread, request).unwrap();
    ///     let second = pool.prepare_entry(thread, request).unwrap();
    ///     drop((first, second));
    /// }
    /// ```
    ///
    /// One after the other is fine:
    ///
    /// ```
    /// # use nw_exec::tls::{EntryRequest, ThreadBlock, ThreadPool};
    /// fn one_by_one(pool: &ThreadPool, thread: &mut ThreadBlock, request: &EntryRequest) {
    ///     let first = pool.prepare_entry(thread, request).unwrap();
    ///     drop(first);
    ///     let second = pool.prepare_entry(thread, request).unwrap();
    ///     drop(second);
    /// }
    /// ```
    pub fn prepare_entry<'t>(
        &self,
        thread: &'t mut ThreadBlock,
        request: &EntryRequest,
    ) -> Result<EntryContext<'t>, Error> {
        self.prepare_entry_with(self.memory(), thread, request)
    }
    pub(super) fn prepare_entry_with<'t>(
        &self,
        port: &impl Port,
        thread: &'t mut ThreadBlock,
        request: &EntryRequest,
    ) -> Result<EntryContext<'t>, Error> {
        self.prepare_entry_by(thread, request, |at, bytes| {
            port.write(at, bytes).map_err(Error::from)
        })
    }
    /// [`Self::prepare_entry`] with the frame written by one call of `write`,
    /// for a writer other than this pool's `Memory` (a coordinator
    /// participant). Nothing is written when a check fails.
    pub(crate) fn prepare_entry_by<'t, E: From<Error>>(
        &self,
        thread: &'t mut ThreadBlock,
        request: &EntryRequest,
        write: impl FnOnce(GuestVa, &[u8]) -> Result<(), E>,
    ) -> Result<EntryContext<'t>, E> {
        let (entry, frame, bytes) = self.frame(thread, request)?;
        write(entry.rsp, &bytes)?;
        Ok(EntryContext {
            thread,
            pc: entry.pc,
            rsp: entry.rsp,
            args: entry.args,
            return_to: entry.return_to,
            frame,
        })
    }
    /// [`Self::start_by`] then [`Self::prepare_entry_by`], with every write
    /// (the block, then the frame) done by `write`: a whole thread start
    /// for a writer other than this pool's `Memory` (a participant, or a
    /// service's checked access in a sealed epoch). On an error after the
    /// slot was taken the slot is free again, so a failed start leaves
    /// nothing. Returns the published block and its entry. O(S + K + n + b).
    #[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
    pub(crate) fn start_entry_by(
        &mut self,
        request: &EntryRequest,
        mut write: impl FnMut(GuestVa, &[u8]) -> Result<(), crate::Error>,
    ) -> Result<(ThreadBlock, Entry), crate::Error> {
        let mut block = self.start_by(&mut write)?;
        match self.prepare_entry_by(&mut block, request, &mut write) {
            Ok(context) => {
                let entry = context.entry();
                Ok((block, entry))
            }
            Err(error) => {
                // The slot was taken: give it back.
                let _ = self.exit(block);
                Err(error)
            }
        }
    }
    /// Checks a request and encodes its frame. O(n + b).
    fn frame(
        &self,
        thread: &ThreadBlock,
        request: &EntryRequest,
    ) -> Result<(Entry, ByteRange, Vec<u8>), Error> {
        if !self.is_running(thread) {
            return Err(Error::StaleThread);
        }
        let sizes = request.block.as_ref().map(sizes).transpose()?;
        let block_bytes = sizes.as_ref().map_or(0, |s| s.block);
        let return_to = match request.kind {
            EntryKind::Call => Some(RETURN_SENTINEL),
            EntryKind::Process if sizes.is_some() => None,
            EntryKind::Process => return Err(Error::Entry),
        };
        let head = head(request.kind);
        let length = head + block_bytes;
        if length > MAX_ENTRY_FRAME_BYTES {
            return Err(Error::Limit);
        }
        let stack = thread.stack();
        let end = stack
            .start()
            .0
            .checked_add(stack.len())
            .ok_or(Error::Overflow)?;
        // Pool invariant: stacks are whole layout pages.
        debug_assert!(end.is_multiple_of(STACK_ALIGN));
        let rsp = end
            .checked_sub(length)
            .filter(|&rsp| rsp >= stack.start().0)
            .ok_or(Error::Stack)?;
        let frame = ByteRange::new(GuestVa(rsp), length)?;
        let at = rsp + head;
        let (argc, envc) = request
            .block
            .as_ref()
            .map_or((0, 0), |b| (b.argv.len() as u64, b.envp.len() as u64));
        let mut args = [0; 6];
        for (out, arg) in args.iter_mut().zip(request.args) {
            *out = match (arg, &sizes) {
                (Arg::Value(value), _) => value,
                (_, None) => return Err(Error::Entry),
                (Arg::Block, Some(_)) => at,
                (Arg::Argv, Some(_)) => at + WORD,
                (Arg::Envp, Some(_)) => at + WORD * (argc + 2),
                (Arg::Auxv, Some(_)) => at + WORD * (argc + envc + 3),
            };
        }
        let mut bytes = Vec::with_capacity(length as usize);
        if let Some(sentinel) = return_to {
            bytes.extend_from_slice(&sentinel.0.to_le_bytes());
        }
        if let (Some(block), Some(sizes)) = (&request.block, &sizes) {
            encode(&mut bytes, block, sizes, at);
        }
        let entry = Entry {
            pc: request.target,
            rsp: GuestVa(rsp),
            args,
            tp: thread.tp(),
            tcb: thread.tcb(),
            return_to,
        };
        Ok((entry, frame, bytes))
    }
}

#[cfg(test)]
mod tests;
