use super::{CHUNK_BYTES, LaunchError, LaunchStage};
use std::{
    ffi::OsStr,
    io,
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
    sync::atomic::{AtomicU64, Ordering},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_BROKEN_PIPE, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_DATA, ERROR_PIPE_CONNECTED,
        ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
        WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::SECURITY_ATTRIBUTES,
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING, PIPE_ACCESS_INBOUND, ReadFile, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT,
    },
    System::{
        JobObjects::{
            CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject,
        },
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_NOWAIT,
            PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
        },
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, DeleteProcThreadAttributeList,
            EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList,
            LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION, ResumeThread,
            STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
            WaitForSingleObject,
        },
    },
};

const COMMAND_UNITS: usize = 32767;
const REQUESTED_EXIT: u32 = 1;

pub(super) struct Child {
    pub(super) process: OwnedHandle,
    primary_thread: Option<OwnedHandle>,
    job: Option<OwnedHandle>,
}

impl Child {
    pub(super) fn resume(&mut self) -> io::Result<()> {
        let Some(thread) = self.primary_thread.take() else {
            return Err(io::Error::other("worker already started"));
        };
        // SAFETY: CreateProcessW gave this owner the live primary thread handle
        // with THREAD_SUSPEND_RESUME access. `thread` retains it for this call.
        match unsafe { ResumeThread(thread.as_raw_handle()) } {
            1 => Ok(()),
            u32::MAX => Err(io::Error::last_os_error()),
            _ => Err(io::Error::other("unexpected worker suspend count")),
        }
    }

    pub(super) fn signaled(&self, milliseconds: u32) -> io::Result<bool> {
        wait_process(&self.process, milliseconds)
    }

    pub(super) fn exit_code(&self) -> io::Result<u32> {
        let mut code = 0;
        // SAFETY: `self.process` keeps a live queryable process handle. `code`
        // is initialized writable DWORD storage for the call.
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(code)
    }

    pub(super) fn request_termination(&mut self) -> io::Result<()> {
        let result = crate::failure("worker_terminate").and_then(|()| self.terminate());
        // Last close also requests termination if the child is still associated.
        drop(self.job.take());
        result
    }

    fn terminate(&self) -> io::Result<()> {
        // SAFETY: CreateProcessW returned this live handle with termination
        // access. Kernel termination targets only the owned child process.
        if unsafe { TerminateProcess(self.process.as_raw_handle(), REQUESTED_EXIT) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

pub(super) fn wait_process(process: &OwnedHandle, milliseconds: u32) -> io::Result<bool> {
    // SAFETY: the owner retains a live HANDLE for WaitForSingleObject. Its
    // call sites pass only a process from CreateProcessW or its duplicate,
    // with SYNCHRONIZE access and a finite timeout.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), milliseconds) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        _ => Err(io::Error::other(
            "unexpected wait result for worker process",
        )),
    }
}

pub(super) enum Read {
    Data(usize),
    Pending,
    Closed,
}

pub(super) fn read_pipe(pipe: &OwnedHandle, chunk: &mut [u8; CHUNK_BYTES]) -> io::Result<Read> {
    let mut count = 0;
    // SAFETY: `pipe` retains the live server end. `chunk` is an exclusive
    // initialized output slice of CHUNK_BYTES; `count` is separate DWORD
    // storage. A synchronous PIPE_NOWAIT read uses neither pointer after return.
    if unsafe {
        ReadFile(
            pipe.as_raw_handle(),
            chunk.as_mut_ptr(),
            CHUNK_BYTES as u32,
            &mut count,
            null_mut(),
        )
    } != 0
    {
        return match count as usize {
            0 => Ok(Read::Pending),
            n if n <= CHUNK_BYTES => Ok(Read::Data(n)),
            _ => Err(io::Error::other("worker pipe read exceeds buffer")),
        };
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_NO_DATA) => Ok(Read::Pending),
        Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED) => Ok(Read::Closed),
        _ => Err(error),
    }
}

static PIPE_SERIAL: AtomicU64 = AtomicU64::new(0);

pub(super) fn output_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let serial = PIPE_SERIAL.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = wide(OsStr::new(&format!(
        r"\\.\pipe\neonwake-output-{pid}-{serial}"
    )))?;
    // SAFETY: `name` is null terminated and lives through the call. A null
    // SECURITY_ATTRIBUTES selects the default descriptor and no inheritance.
    let server = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            0,
            CHUNK_BYTES as u32,
            0,
            null(),
        )
    };
    if server == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful CreateNamedPipeW transfers one live server handle
    // to the caller. This is its only Rust owner and it closes via CloseHandle.
    let reader = unsafe { OwnedHandle::from_raw_handle(server) };
    let writer = open_inheritable(&name, GENERIC_WRITE)?;
    // SAFETY: `reader` retains this pipe instance. It is synchronous and in
    // nonblocking mode, so ConnectNamedPipe takes a null OVERLAPPED pointer.
    let connected = unsafe { ConnectNamedPipe(reader.as_raw_handle(), null_mut()) };
    let error = io::Error::last_os_error();
    if connected == 0 && error.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
        return Err(error);
    }
    let mut creator = 0;
    // SAFETY: `reader` retains the server handle and `creator` is writable
    // DWORD storage. The connected writer is also still owned by this frame.
    if unsafe { GetNamedPipeClientProcessId(reader.as_raw_handle(), &mut creator) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if creator != pid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "worker output pipe has a foreign writer",
        ));
    }
    Ok((reader, writer))
}

fn open_inheritable(name: &[u16], access: u32) -> io::Result<OwnedHandle> {
    if name.last() != Some(&0) {
        return Err(invalid("unterminated worker device name"));
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    // SAFETY: `name` contains a NUL and is live through the call. `attributes`
    // is a sized, initialized value with a permitted null descriptor. The
    // handle is created inheritable for the explicit attribute list.
    let raw = unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &attributes,
            OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW transferred ownership of a live CloseHandle-managed
    // handle on success. No other Rust object owns this handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

/// Refuse an internal worker invocation whose immediate Job lacks the
/// supervisor's process, kill-on-close and committed-memory limits.
pub fn require_current_worker_limits(max_memory: usize) -> io::Result<()> {
    require_limits(max_memory, 1)
}
pub fn require_current_native_broker_limits(max_memory: usize) -> io::Result<()> {
    require_limits(max_memory, 5)
}
fn require_limits(max_memory: usize, processes: u32) -> io::Result<()> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // SAFETY: Null queries the caller's immediate Job. The sized, initialized
    // output remains writable for the call and no return-length output is needed.
    if unsafe {
        QueryInformationJobObject(
            null_mut(),
            JobObjectExtendedLimitInformation,
            (&raw mut limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let required = JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
    if limits.BasicLimitInformation.LimitFlags & required != required
        || limits.BasicLimitInformation.ActiveProcessLimit != processes
        || limits.ProcessMemoryLimit == 0
        || limits.ProcessMemoryLimit > max_memory
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "worker Job limits are missing",
        ));
    }
    Ok(())
}

fn job(process_memory: Option<usize>, processes: u32) -> io::Result<OwnedHandle> {
    // SAFETY: Null arguments request the default security descriptor, a
    // noninheritable handle, and an unnamed job.
    let raw = unsafe { CreateJobObjectW(null(), null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful CreateJobObjectW returns one owned live handle from
    // the kernel. Nothing else wraps this handle.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.ActiveProcessLimit = processes;
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if let Some(bytes) = process_memory {
        limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        limits.ProcessMemoryLimit = bytes;
    }
    // SAFETY: `job` keeps the live job handle and has JOB_OBJECT_SET_ATTRIBUTES.
    // `limits` has the layout and size for this information class and remains
    // readable for the call.
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

// Match the native heap alignment on x64. The attribute list is opaque and
// its pointers must stay stable until DeleteProcThreadAttributeList returns.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct AlignedStorage([u8; 16]);

struct Attributes<'a> {
    storage: Vec<AlignedStorage>,
    _values: (&'a [HANDLE], &'a [HANDLE]),
}

impl<'a> Attributes<'a> {
    fn new(job: &'a [HANDLE; 1], stdio: &'a [HANDLE; 3]) -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: The documented size query accepts a null list and writes the
        // required SIZE_T to a live, initialized `bytes`.
        let result = unsafe { InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut bytes) };
        let error = io::Error::last_os_error();
        if result != 0
            || bytes == 0
            || error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
        {
            return Err(error);
        }
        let slots = bytes.div_ceil(size_of::<AlignedStorage>());
        let mut storage = Vec::new();
        storage.try_reserve_exact(slots).map_err(io::Error::other)?;
        storage.resize(slots, AlignedStorage([0; 16]));
        // SAFETY: The immediately preceding sizing query for two attributes
        // supplies `bytes`. `storage` is aligned and at least that large.
        // Its allocation stays at the same address for the initialized list.
        if unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 2, 0, &mut bytes)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = Self {
            storage,
            _values: (job, stdio),
        };
        attributes.update(PROC_THREAD_ATTRIBUTE_JOB_LIST, job)?;
        attributes.update(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, stdio)?;
        Ok(attributes)
    }

    fn raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.storage.as_mut_ptr().cast()
    }

    fn update(&mut self, kind: u32, values: &'a [HANDLE]) -> io::Result<()> {
        // SAFETY: `self.raw()` refers to this still-live initialized list.
        // `new()` selects the documented job and stdio handle-list attributes.
        // The sizes cover each complete HANDLE array. `new()` retains both
        // borrowed arrays until list deletion, and the owners outlive the arrays.
        if unsafe {
            UpdateProcThreadAttribute(
                self.raw(),
                0,
                kind as usize,
                values.as_ptr().cast(),
                size_of_val(values),
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        // SAFETY: This object owns one initialized attribute list and holds
        // its storage and all referenced arrays through this call.
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

pub(super) fn spawn(
    executable: &Path,
    arguments: &[&OsStr],
    process_memory: Option<usize>,
) -> Result<(Child, [OwnedHandle; 2]), LaunchError> {
    spawn_mode(executable, arguments, process_memory, false, 1)
}

pub(super) fn spawn_broker(
    executable: &Path,
    arguments: &[&OsStr],
    process_memory: Option<usize>,
) -> Result<(Child, [OwnedHandle; 2]), LaunchError> {
    spawn_mode(executable, arguments, process_memory, false, 5)
}

pub(super) fn spawn_debug(
    executable: &Path,
    arguments: &[&OsStr],
    process_memory: usize,
) -> Result<(Child, [OwnedHandle; 2]), LaunchError> {
    spawn_mode(executable, arguments, Some(process_memory), true, 1)
}

fn spawn_mode(
    executable: &Path,
    arguments: &[&OsStr],
    process_memory: Option<usize>,
    debug: bool,
    processes: u32,
) -> Result<(Child, [OwnedHandle; 2]), LaunchError> {
    let at = |stage| move |error| LaunchError { stage, error };
    if !executable.is_absolute() {
        return Err(at(LaunchStage::Input)(invalid(
            "worker path must be absolute",
        )));
    }
    let parent = executable
        .parent()
        .ok_or_else(|| at(LaunchStage::Input)(invalid("worker directory missing")))?;
    let executable_wide = wide(executable.as_os_str()).map_err(at(LaunchStage::Input))?;
    let directory = wide(parent.as_os_str()).map_err(at(LaunchStage::Input))?;
    let mut command =
        command_line(executable.as_os_str(), arguments).map_err(at(LaunchStage::Input))?;
    let job = job(process_memory, processes).map_err(at(LaunchStage::Job))?;
    let (stdout, stdout_writer) = output_pipe().map_err(at(LaunchStage::Stdio))?;
    let (stderr, stderr_writer) = output_pipe().map_err(at(LaunchStage::Stdio))?;
    let stdin = open_inheritable(&[b'N' as u16, b'U' as u16, b'L' as u16, 0], GENERIC_READ)
        .map_err(at(LaunchStage::Stdio))?;
    let jobs = [job.as_raw_handle()];
    let stdio = [
        stdin.as_raw_handle(),
        stdout_writer.as_raw_handle(),
        stderr_writer.as_raw_handle(),
    ];
    let mut attributes = Attributes::new(&jobs, &stdio).map_err(at(LaunchStage::Attributes))?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        startup.StartupInfo.hStdInput,
        startup.StartupInfo.hStdOutput,
        startup.StartupInfo.hStdError,
    ] = stdio;
    startup.lpAttributeList = attributes.raw();
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: All three UTF-16 inputs are NUL-terminated and `command` is
    // writable. StartupInfo is the first field of the live repr(C) extended
    // struct with the required size. The initialized attribute list, both
    // HANDLE arrays, and the job and stdio owners live through the call.
    // `process` is separate writable PROCESS_INFORMATION storage. Inheritance
    // is limited to the attribute handle list. CREATE_SUSPENDED gates the body.
    if unsafe {
        CreateProcessW(
            executable_wide.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT
                | CREATE_SUSPENDED
                | CREATE_NO_WINDOW
                | if debug {
                    windows_sys::Win32::System::Threading::DEBUG_ONLY_THIS_PROCESS
                } else {
                    0
                },
            null(),
            directory.as_ptr(),
            (&raw const startup).cast(),
            &mut process,
        )
    } == 0
    {
        return Err(at(LaunchStage::Spawn)(io::Error::last_os_error()));
    }
    // SAFETY: Successful CreateProcessW transfers two independent live
    // CloseHandle-managed handles in PROCESS_INFORMATION. These are their sole
    // Rust owners and the child remains suspended.
    let (process, primary_thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(process.hProcess),
            OwnedHandle::from_raw_handle(process.hThread),
        )
    };
    drop(attributes);
    // The local writers close as this function returns. No deadline or cleanup
    // path starts the worker while a parent writer can still hold its output.
    Ok((
        Child {
            process,
            primary_thread: Some(primary_thread),
            job: Some(job),
        },
        [stdout, stderr],
    ))
}

impl Child {
    pub(super) fn verify_job(&self) -> io::Result<()> {
        let job = self
            .job
            .as_ref()
            .ok_or_else(|| io::Error::other("worker job closed"))?;
        let mut inside = 0;
        // SAFETY: the live handles returned by creation have process-query
        // and job-query access. `inside` is writable BOOL storage for this call.
        if unsafe {
            IsProcessInJob(
                self.process.as_raw_handle(),
                job.as_raw_handle(),
                &mut inside,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if inside == 0 {
            return Err(io::Error::other("suspended worker is outside its job"));
        }
        Ok(())
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn wide(input: &OsStr) -> io::Result<Vec<u16>> {
    let mut units = Vec::new();
    for unit in input.encode_wide() {
        if unit == 0 || units.len() == COMMAND_UNITS - 1 {
            return Err(invalid("invalid worker UTF-16 input"));
        }
        units.push(unit);
    }
    units.push(0);
    Ok(units)
}

fn command_line(executable: &OsStr, args: &[&OsStr]) -> io::Result<Vec<u16>> {
    let mut out = Vec::new();
    quote(&mut out, executable)?;
    for argument in args {
        append(&mut out, b' ' as u16, 1)?;
        quote(&mut out, argument)?;
    }
    append(&mut out, 0, 1)?;
    Ok(out)
}

fn quote(out: &mut Vec<u16>, input: &OsStr) -> io::Result<()> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    append(out, QUOTE, 1)?;
    let mut slashes = 0;
    for unit in input.encode_wide() {
        match unit {
            0 => return Err(invalid("worker argument contains NUL")),
            SLASH => {
                slashes += 1;
                if slashes >= COMMAND_UNITS {
                    return Err(invalid("worker command line too long"));
                }
                continue;
            }
            QUOTE => append(out, SLASH, slashes * 2 + 1)?,
            _ => append(out, SLASH, slashes)?,
        }
        append(out, unit, 1)?;
        slashes = 0;
    }
    append(out, SLASH, slashes * 2)?;
    append(out, QUOTE, 1)
}

fn append(out: &mut Vec<u16>, unit: u16, count: usize) -> io::Result<()> {
    let size = out.len() + count;
    if size > COMMAND_UNITS {
        return Err(invalid("worker command line too long"));
    }
    out.resize(size, unit);
    Ok(())
}
