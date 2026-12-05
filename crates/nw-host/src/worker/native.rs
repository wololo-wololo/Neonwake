//! Native guest compartment. Guest instructions execute only in an owned child
//! process. The debugger thread owns every stop, context update and resume.
//! This is process containment, not an operating-system security sandbox.
use super::windows;
use crate::invalid;
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io,
    marker::PhantomData,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, DBG_CONTINUE, DBG_EXCEPTION_NOT_HANDLED, EXCEPTION_BREAKPOINT},
    System::{
        Diagnostics::Debug::*,
        Memory::*,
        Threading::{
            OpenThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_SET_CONTEXT,
            THREAD_SUSPEND_RESUME,
        },
    },
};

const READY: u32 = 0xe04e_5701;
const MAX_EVENTS: usize = 4096;
const MAX_REGIONS: usize = 4096;
mod blocks;
mod bootstrap;
mod vectors;
pub use blocks::{BlockProcess, Fault};

/// Internal helper entry: raise the rendezvous event before any guest executes.
/// The supervisor replaces this thread's context; this Rust frame never resumes.
pub fn rendezvous() -> ! {
    // SAFETY: zero arguments requires no argument array. The OS reports this
    // application exception to the debugger; no Rust pointer is published.
    unsafe { RaiseException(READY, 0, 0, std::ptr::null()) };
    // SAFETY: INT3/UD2 access no Rust memory or stack. This block never returns:
    // the debugger replaces the context at INT3, or UD2 terminates the helper.
    // Use a hardware breakpoint: RaiseException's continuation restores registers.
    unsafe { std::arch::asm!("int3", "ud2", options(noreturn, nostack)) }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Permission {
    Read,
    ReadWrite,
    ReadExecute,
}
impl Permission {
    fn windows(self) -> u32 {
        match self {
            Self::Read => PAGE_READONLY,
            Self::ReadWrite => PAGE_READWRITE,
            Self::ReadExecute => PAGE_EXECUTE_READ,
        }
    }
}

/// Integer state only. The OS keeps vector/x87 state across debugger stops;
/// updating this record does not overwrite that state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Registers {
    /// RAX, RCX, RDX, RBX, RSP, RBP, RSI, RDI, R8..R15.
    pub gpr: [u64; 16],
    pub rip: u64,
    pub flags: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stop {
    Created,
    Exception {
        code: u32,
        address: u64,
        first_chance: bool,
    },
    Exited(u32),
}

#[repr(C, align(16))]
struct AlignedContext(CONTEXT);
struct Region {
    len: usize,
    permission: Permission,
}

/// Thread-affine debug owner. All public memory/context operations require a
/// pending debug event, which suspends every child thread. No child pointer is
/// ever dereferenced by Rust. Drop requests termination and drains debug events.
pub struct Process {
    child: windows::Child,
    _output: [OwnedHandle; 2],
    threads: BTreeMap<u32, OwnedHandle>,
    pending: Option<DEBUG_EVENT>,
    regions: BTreeMap<u64, Region>,
    primary: u32,
    pid: u32,
    image_base: u64,
    image_file: Option<OwnedHandle>,
    entered: bool,
    dead: bool,
    terminating: bool,
    stop_at_creation: bool,
    _thread: PhantomData<Rc<()>>,
}

impl Process {
    pub fn launch(
        executable: &Path,
        args: &[&OsStr],
        memory_bytes: usize,
        timeout: Duration,
    ) -> io::Result<Self> {
        Self::launch_mode(executable, args, memory_bytes, timeout, false)
    }
    fn launch_mode(
        executable: &Path,
        args: &[&OsStr],
        memory_bytes: usize,
        timeout: Duration,
        stop_at_creation: bool,
    ) -> io::Result<Self> {
        if memory_bytes == 0 || timeout.is_zero() {
            return Err(invalid());
        }
        let deadline = Instant::now().checked_add(timeout).ok_or_else(invalid)?;
        let (child, output) =
            windows::spawn_debug(executable, args, memory_bytes).map_err(io::Error::other)?;
        let mut this = Self {
            child,
            _output: output,
            threads: BTreeMap::new(),
            pending: None,
            regions: BTreeMap::new(),
            primary: 0,
            pid: 0,
            image_base: 0,
            image_file: None,
            entered: false,
            dead: false,
            terminating: false,
            stop_at_creation,
            _thread: PhantomData,
        };
        this.child.verify_job()?;
        this.child.resume()?;
        let mut announced = false;
        for _ in 0..MAX_EVENTS {
            match this.wait(deadline)? {
                Stop::Created if stop_at_creation => return Ok(this),
                Stop::Exception { code: READY, .. } => {
                    announced = true;
                    this.continue_event(DBG_CONTINUE)?;
                }
                Stop::Exception { code, .. }
                    if code == EXCEPTION_BREAKPOINT as u32 && announced =>
                {
                    let thread = this.event()?.dwThreadId;
                    if thread != this.primary {
                        return Err(io::Error::other("rendezvous on wrong thread"));
                    }
                    // Loader helper threads must not execute while the main thread
                    // is repurposed for guest code. All are stopped by this event.
                    for (&id, handle) in &this.threads {
                        if id != thread {
                            // SAFETY: each owned handle names a thread of this child
                            // and was opened with THREAD_SUSPEND_RESUME. No local pointer.
                            if unsafe { SuspendThread(handle.as_raw_handle()) } == u32::MAX {
                                return Err(io::Error::last_os_error());
                            }
                        }
                    }
                    return Ok(this);
                }
                Stop::Exception { code, .. } if code == EXCEPTION_BREAKPOINT as u32 => {
                    this.continue_event(DBG_CONTINUE)?
                }
                _ => return Err(io::Error::other("native helper failed before rendezvous")),
            }
        }
        Err(io::Error::other("native bootstrap event limit"))
    }

    fn event(&self) -> io::Result<&DEBUG_EVENT> {
        self.pending
            .as_ref()
            .ok_or_else(|| io::Error::other("guest is not stopped"))
    }
    fn continue_event(&mut self, status: i32) -> io::Result<()> {
        let e = self.event()?;
        // SAFETY: this thread created the debuggee and owns exactly this pending
        // event. The process/thread IDs came from WaitForDebugEvent, not callers.
        if unsafe { ContinueDebugEvent(e.dwProcessId, e.dwThreadId, status) } == 0 {
            return Err(io::Error::last_os_error());
        }
        self.pending = None;
        Ok(())
    }

    fn add_thread(&mut self, id: u32) -> io::Result<()> {
        if self.threads.len() >= 64 {
            return Err(io::Error::other("native thread limit"));
        }
        // SAFETY: ID came from a live CREATE_* event for this debuggee. The event
        // keeps the thread stopped/alive while OpenThread acquires an owned handle.
        let raw = unsafe {
            OpenThread(
                THREAD_GET_CONTEXT | THREAD_SET_CONTEXT | THREAD_SUSPEND_RESUME,
                0,
                id,
            )
        };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenThread transferred one unique CloseHandle-managed handle.
        self.threads
            .insert(id, unsafe { OwnedHandle::from_raw_handle(raw) });
        Ok(())
    }

    fn wait(&mut self, deadline: Instant) -> io::Result<Stop> {
        if self.pending.is_some() {
            return Err(io::Error::other("debug event still pending"));
        }
        for _ in 0..MAX_EVENTS {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let mut e = DEBUG_EVENT::default();
            // SAFETY: writable DEBUG_EVENT storage, finite timeout. Debug events
            // are read and continued exclusively by the thread that created it.
            if unsafe { WaitForDebugEvent(&mut e, remaining.as_millis().clamp(1, 1000) as u32) }
                == 0
            {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(121) {
                    continue;
                }
                return Err(error);
            }
            self.pending = Some(e);
            if self.pid != 0 && e.dwProcessId != self.pid {
                return Err(io::Error::other("event from another process"));
            }
            if self.entered
                && !self.terminating
                && !matches!(
                    e.dwDebugEventCode,
                    EXCEPTION_DEBUG_EVENT | EXIT_PROCESS_DEBUG_EVENT
                )
            {
                // Close transferred file ownership even on terminal refusal.
                if e.dwDebugEventCode == LOAD_DLL_DEBUG_EVENT {
                    // SAFETY: discriminator selects the transferred LoadDll file handle.
                    close_file(unsafe { e.u.LoadDll.hFile });
                }
                return Err(io::Error::other("unexpected native debug event"));
            }
            match e.dwDebugEventCode {
                CREATE_PROCESS_DEBUG_EVENT => {
                    self.pid = e.dwProcessId;
                    self.primary = e.dwThreadId;
                    self.add_thread(e.dwThreadId)?;
                    // SAFETY: event discriminator selects CreateProcessInfo. Its
                    // hFile is debugger-owned, unlike its auto-closed process/thread handles.
                    let file = unsafe { e.u.CreateProcessInfo.hFile };
                    // SAFETY: the same CREATE_PROCESS discriminator selects this base.
                    self.image_base = unsafe { e.u.CreateProcessInfo.lpBaseOfImage } as u64;
                    if self.stop_at_creation && !file.is_null() {
                        // SAFETY: this CREATE_PROCESS file handle is uniquely
                        // transferred to the debugger and has not been closed.
                        self.image_file = Some(unsafe { OwnedHandle::from_raw_handle(file) });
                    } else {
                        close_file(file);
                    }
                    if self.stop_at_creation {
                        return Ok(Stop::Created);
                    }
                }
                CREATE_THREAD_DEBUG_EVENT => {
                    if self.entered && !self.terminating {
                        return Err(io::Error::other("unbrokered native thread creation"));
                    }
                    self.add_thread(e.dwThreadId)?;
                }
                LOAD_DLL_DEBUG_EVENT => {
                    // SAFETY: discriminator selects LoadDll; hFile ownership is transferred.
                    close_file(unsafe { e.u.LoadDll.hFile });
                }
                EXIT_THREAD_DEBUG_EVENT => {
                    self.threads.remove(&e.dwThreadId);
                }
                EXCEPTION_DEBUG_EVENT => {
                    // SAFETY: EXCEPTION_DEBUG_EVENT selects Exception's initialized fields.
                    let info = unsafe { e.u.Exception };
                    return Ok(Stop::Exception {
                        code: info.ExceptionRecord.ExceptionCode as u32,
                        address: info.ExceptionRecord.ExceptionAddress as u64,
                        first_chance: info.dwFirstChance != 0,
                    });
                }
                EXIT_PROCESS_DEBUG_EVENT => {
                    // SAFETY: event discriminator selects ExitProcess.
                    let code = unsafe { e.u.ExitProcess.dwExitCode };
                    self.continue_event(DBG_CONTINUE)?;
                    self.dead = self.child.signaled(2000)?;
                    if !self.dead {
                        return Err(io::Error::other("native exit not confirmed"));
                    }
                    return Ok(Stop::Exited(code));
                }
                _ => {}
            }
            self.continue_event(DBG_CONTINUE)?;
        }
        Err(io::Error::other("native event limit"))
    }

    /// Copy an immutable code image or initialize data in owned remote pages.
    /// Address placement is exact; OS mappings already present are never replaced.
    pub fn map(
        &mut self,
        address: u64,
        len: usize,
        bytes: &[u8],
        permission: Permission,
    ) -> io::Result<()> {
        self.event()?;
        if self.entered {
            return Err(invalid());
        }
        self.map_stopped(address, len, bytes, permission)
    }

    // The verified block owner may add immutable code while stopped. Generic
    // callers retain the pre-entry-only mapping API.
    fn map_stopped(
        &mut self,
        address: u64,
        len: usize,
        bytes: &[u8],
        permission: Permission,
    ) -> io::Result<()> {
        self.event()?;
        if address == 0
            || !address.is_multiple_of(65536)
            || len == 0
            || !len.is_multiple_of(4096)
            || bytes.len() > len
            || self.regions.len() >= MAX_REGIONS
            || address
                .checked_add(len as u64)
                .is_none_or(|end| end > 1 << 47)
        {
            return Err(invalid());
        }
        // SAFETY: this owned child handle has VM_OPERATION rights. The requested
        // address is a remote integer, never a local pointer. MEM_RESERVE does not replace mappings.
        let p = unsafe {
            VirtualAllocEx(
                self.child.process.as_raw_handle(),
                address as *const _,
                len,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        if p.is_null() {
            return Err(io::Error::last_os_error());
        }
        if p as u64 != address {
            return Err(io::Error::other("remote placement changed"));
        }
        self.regions.insert(
            address,
            Region {
                len,
                permission: Permission::ReadWrite,
            },
        );
        self.write(address, bytes)?;
        let mut old = 0;
        // SAFETY: exact extent of this owner's remote allocation; process is
        // stopped. old is writable DWORD storage. No executable+write protection is used.
        if unsafe {
            VirtualProtectEx(
                self.child.process.as_raw_handle(),
                p,
                len,
                permission.windows(),
                &mut old,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        self.regions
            .get_mut(&address)
            .expect("inserted region")
            .permission = permission;
        // SAFETY: live child handle and owned remote allocation; flush reads no local bytes.
        if unsafe { FlushInstructionCache(self.child.process.as_raw_handle(), p, len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn check(&self, address: u64, len: usize, permission: Option<Permission>) -> io::Result<()> {
        self.event()?;
        let (&start, region) = self
            .regions
            .range(..=address)
            .next_back()
            .ok_or_else(invalid)?;
        if address
            .checked_add(len as u64)
            .is_none_or(|end| end > start + region.len as u64)
            || permission.is_some_and(|p| p != region.permission)
        {
            return Err(invalid());
        }
        Ok(())
    }
    /// Append to a broker-owned code page while stopped. The block owner has
    /// proved this byte span does not overlap any previously published block.
    fn append_code(&mut self, page: u64, address: u64, bytes: &[u8]) -> io::Result<()> {
        self.check(address, bytes.len(), Some(Permission::ReadExecute))?;
        let region = self.regions.get(&page).ok_or_else(invalid)?;
        if region.len != 65536 {
            return Err(invalid());
        }
        let handle = self.child.process.as_raw_handle();
        let mut old = 0;
        // SAFETY: this exact private cache page is owned and every child thread
        // is stopped. Removing execute before adding write prevents RWX access.
        if unsafe { VirtualProtectEx(handle, page as *const _, 65536, PAGE_READWRITE, &mut old) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        self.regions.get_mut(&page).expect("owned page").permission = Permission::ReadWrite;
        self.write(address, bytes)?;
        // SAFETY: same owned, stopped private page; caller's disjointness proof
        // keeps all existing block bytes unchanged. No guest has write access.
        if unsafe { VirtualProtectEx(handle, page as *const _, 65536, PAGE_EXECUTE_READ, &mut old) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        self.regions.get_mut(&page).expect("owned page").permission = Permission::ReadExecute;
        // SAFETY: the live child handle and freshly written exact remote span
        // remain owned. No local pointer is read and execution is still stopped.
        if unsafe { FlushInstructionCache(handle, address as *const _, bytes.len()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    pub fn write(&mut self, address: u64, bytes: &[u8]) -> io::Result<()> {
        self.check(address, bytes.len(), Some(Permission::ReadWrite))?;
        let mut written = 0;
        // SAFETY: source slice and out count are valid local buffers, remote
        // destination belongs to this stopped process. The kernel copies bytes;
        // Rust never dereferences address. No local alias can refer to child pages.
        if unsafe {
            WriteProcessMemory(
                self.child.process.as_raw_handle(),
                address as *mut _,
                bytes.as_ptr().cast(),
                bytes.len(),
                &mut written,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if written != bytes.len() {
            return Err(io::Error::other("short remote write"));
        }
        Ok(())
    }
    pub fn read(&self, address: u64, out: &mut [u8]) -> io::Result<()> {
        self.check(address, out.len(), None)?;
        let mut read = 0;
        // SAFETY: destination slice is exclusive, count is writable, and the
        // source is an integer in the stopped child. Kernel validates remote access.
        if unsafe {
            ReadProcessMemory(
                self.child.process.as_raw_handle(),
                address as *const _,
                out.as_mut_ptr().cast(),
                out.len(),
                &mut read,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if read != out.len() {
            return Err(io::Error::other("short remote read"));
        }
        Ok(())
    }

    fn context(&self) -> io::Result<AlignedContext> {
        let thread = self
            .threads
            .get(&self.event()?.dwThreadId)
            .ok_or_else(invalid)?;
        let mut context = AlignedContext(CONTEXT {
            ContextFlags: CONTEXT_CONTROL_AMD64 | CONTEXT_INTEGER_AMD64,
            ..CONTEXT::default()
        });
        // SAFETY: the pending debug event suspends this thread; the owned handle
        // has GET_CONTEXT rights. Storage has x64's required 16-byte alignment.
        if unsafe { GetThreadContext(thread.as_raw_handle(), &mut context.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(context)
    }
    pub fn registers(&self) -> io::Result<Registers> {
        let c = self.context()?.0;
        Ok(Registers {
            gpr: [
                c.Rax, c.Rcx, c.Rdx, c.Rbx, c.Rsp, c.Rbp, c.Rsi, c.Rdi, c.R8, c.R9, c.R10, c.R11,
                c.R12, c.R13, c.R14, c.R15,
            ],
            rip: c.Rip,
            flags: c.EFlags,
        })
    }
    pub fn set_registers(&mut self, r: Registers) -> io::Result<()> {
        self.check(r.rip, 1, Some(Permission::ReadExecute))?;
        self.check(r.gpr[4], 8, Some(Permission::ReadWrite))?;
        self.set_block_registers(r)
    }
    fn set_block_registers(&mut self, r: Registers) -> io::Result<()> {
        self.check(r.rip, 1, Some(Permission::ReadExecute))?;
        let mut c = self.context()?;
        [
            c.0.Rax, c.0.Rcx, c.0.Rdx, c.0.Rbx, c.0.Rsp, c.0.Rbp, c.0.Rsi, c.0.Rdi, c.0.R8, c.0.R9,
            c.0.R10, c.0.R11, c.0.R12, c.0.R13, c.0.R14, c.0.R15,
        ] = r.gpr;
        c.0.Rip = r.rip;
        c.0.EFlags = r.flags;
        let thread = self
            .threads
            .get(&self.event()?.dwThreadId)
            .ok_or_else(invalid)?;
        // SAFETY: owned SET_CONTEXT handle, thread suspended by pending event;
        // aligned context initialized by GetThreadContext preserves segment state.
        // Only integer/control flags are selected; OS-owned FP/XSTATE is untouched.
        if unsafe { SetThreadContext(thread.as_raw_handle(), &c.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        self.entered = true;
        Ok(())
    }
    pub fn run(&mut self, timeout: Duration) -> io::Result<Stop> {
        if !self.entered || self.dead || self.terminating {
            return Err(invalid());
        }
        let deadline = Instant::now().checked_add(timeout).ok_or_else(invalid)?;
        self.continue_event(DBG_CONTINUE)?;
        match self.wait(deadline) {
            Ok(stop) => Ok(stop),
            Err(error) => {
                let _ = self.terminate();
                Err(error)
            }
        }
    }
    pub fn terminate(&mut self) -> io::Result<()> {
        if self.dead {
            return Ok(());
        }
        if !self.terminating {
            if let Err(error) = self.child.request_termination() {
                self.dead = self.child.signaled(0)?;
                if self.dead {
                    return Ok(());
                }
                // Never resume an unconfirmed live process after a failed kill.
                return Err(error);
            }
            self.terminating = true;
        }
        if self.pending.is_some() {
            self.continue_event(DBG_EXCEPTION_NOT_HANDLED)?;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if self.child.signaled(0)? {
                self.dead = true;
                return Ok(());
            }
            match self.wait(deadline) {
                Ok(Stop::Exited(_)) => return Ok(()),
                Ok(_) => self.continue_event(DBG_EXCEPTION_NOT_HANDLED)?,
                Err(_) => break,
            }
        }
        self.dead = self.child.signaled(0)?;
        if self.dead {
            Ok(())
        } else {
            Err(io::Error::other("native termination unconfirmed"))
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

fn close_file(file: windows_sys::Win32::Foundation::HANDLE) {
    if !file.is_null() {
        // SAFETY: callers supply the debugger-owned file handle from a matching
        // CREATE_PROCESS/LOAD_DLL event, exactly once. No other owner retains it.
        unsafe { CloseHandle(file) };
    }
}
