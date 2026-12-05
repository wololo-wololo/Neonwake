//! Windows x64 process ownership for one trusted diagnostic worker. The caller
//! supplies the absolute worker path and interprets its bounded output.

pub mod native;
#[cfg(test)]
mod tests;
mod windows;

pub use windows::{require_current_native_broker_limits, require_current_worker_limits};

use std::{
    ffi::OsStr,
    io,
    os::windows::io::OwnedHandle,
    path::Path,
    time::{Duration, Instant},
};

const CHUNK_BYTES: usize = 8 * 1024;
const IDLE_POLL: Duration = Duration::from_millis(2);
const TERMINATION_WAIT_MS: u32 = 2000;
const FINAL_DRAIN: Duration = Duration::from_millis(250);

pub const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Time from supervisor entry to the deadline for observing worker exit.
    pub timeout: Duration,
    /// Maximum retained prefix per stream. Excess bytes are still drained.
    pub capture_bytes: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LaunchStage {
    Input,
    Job,
    Stdio,
    Attributes,
    Spawn,
}

#[derive(Debug)]
pub struct LaunchError {
    pub stage: LaunchStage,
    pub error: io::Error,
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            out,
            "worker launch at {:?} failed ({})",
            self.stage, self.error
        )
    }
}

impl std::error::Error for LaunchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

#[derive(Debug)]
pub enum Stop {
    Exited,
    Deadline,
    StdoutPrefix,
    BeforeResume(io::Error),
    CaptureFailed,
    ObserveFailed(io::Error),
}

#[derive(Debug)]
pub enum ExitObservation {
    Exited(u32),
    ExitCodeFailed(io::Error),
    WaitFailed(io::Error),
    Unconfirmed,
}

#[derive(Debug)]
pub enum OutputState {
    Closed,
    Incomplete,
    ReadFailed(io::Error),
}

#[derive(Debug)]
pub struct Output {
    pub bytes: Vec<u8>,
    /// Bytes read but excluded from the retained prefix. This is a lower bound
    /// on omitted output if `state` is not `Closed`.
    pub discarded: u64,
    pub state: OutputState,
}

#[derive(Debug)]
pub struct Report {
    pub stop: Stop,
    pub exit: ExitObservation,
    /// None means no explicit termination request was needed. A request result
    /// is independent of observed exit.
    pub termination_request: Option<io::Result<()>>,
    pub stdout: Output,
    pub stderr: Output,
    pub elapsed: Duration,
}

/// Runs a single trusted worker under a Job and collects bounded output. The
/// executable should reside in a trusted directory. Arguments are passed
/// directly to its Windows command line. The caller decides what its output
/// means. Windows scheduling and native process creation are not real-time.
pub fn run_worker(
    executable: &Path,
    args: &[&OsStr],
    limits: Limits,
) -> Result<Report, LaunchError> {
    run(executable, args, limits, None, None, false)
}

/// As [`run_worker`], with a Job per-process committed-memory limit of
/// `process_memory` bytes (`JOB_OBJECT_LIMIT_PROCESS_MEMORY`). A worker that
/// commits beyond it fails its allocation; the parent observes its exit.
/// Zero is refused as input.
pub fn run_worker_with_memory(
    executable: &Path,
    args: &[&OsStr],
    limits: Limits,
    process_memory: usize,
) -> Result<Report, LaunchError> {
    if process_memory == 0 {
        return Err(LaunchError {
            stage: LaunchStage::Input,
            error: io::Error::new(io::ErrorKind::InvalidInput, "invalid worker memory limit"),
        });
    }
    run(executable, args, limits, None, Some(process_memory), false)
}

/// Explicit broker profile: one trusted Rust worker and up to four owned native
/// guest children. The parent job still kills every descendant on close.
pub fn run_native_broker_with_memory(
    executable: &Path,
    args: &[&OsStr],
    limits: Limits,
    process_memory: usize,
) -> Result<Report, LaunchError> {
    if process_memory == 0 {
        return Err(LaunchError {
            stage: LaunchStage::Input,
            error: crate::invalid(),
        });
    }
    run(executable, args, limits, None, Some(process_memory), true)
}

/// Requests termination once a trusted worker emits an expected stdout prefix.
/// The same deadline applies while waiting for the prefix. This is used to
/// exercise process retirement after an authored worker handshake.
pub fn run_worker_until_stdout(
    executable: &Path,
    args: &[&OsStr],
    limits: Limits,
    prefix: &[u8],
) -> Result<Report, LaunchError> {
    run(executable, args, limits, Some(prefix), None, false)
}

fn run(
    executable: &Path,
    args: &[&OsStr],
    limits: Limits,
    prefix: Option<&[u8]>,
    process_memory: Option<usize>,
    native_broker: bool,
) -> Result<Report, LaunchError> {
    let start = Instant::now();
    let input_error = |error| LaunchError {
        stage: LaunchStage::Input,
        error,
    };
    let deadline = start
        .checked_add(limits.timeout)
        .filter(|_| !limits.timeout.is_zero())
        .ok_or_else(|| input_error(io::Error::other("invalid worker timeout")))?;
    if limits.capture_bytes > MAX_CAPTURE_BYTES
        || prefix.is_some_and(|p| p.is_empty() || p.len() > limits.capture_bytes)
    {
        return Err(input_error(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid worker capture bounds",
        )));
    }
    let mut capture = Capture::new(limits.capture_bytes).map_err(input_error)?;
    let (child, pipes) = if native_broker {
        windows::spawn_broker(executable, args, process_memory)?
    } else {
        windows::spawn(executable, args, process_memory)?
    };
    let mut worker = Worker {
        child,
        armed: true,
        pipes,
    };
    let stop = match worker.child.verify_job() {
        Err(error) => Stop::BeforeResume(error),
        Ok(()) if Instant::now() >= deadline => Stop::Deadline,
        Ok(()) => match crate::failure("worker_resume").and_then(|()| worker.child.resume()) {
            Ok(()) => worker.drive(deadline, prefix, &mut capture),
            Err(error) => Stop::BeforeResume(error),
        },
    };
    let (termination_request, exit) = if matches!(stop, Stop::Exited) {
        (None, worker.read_exit())
    } else {
        worker.stop()
    };
    worker.armed = false;
    capture.drain(&worker.pipes, Instant::now() + FINAL_DRAIN);
    let [stdout, stderr] = capture.streams;
    Ok(Report {
        stop,
        exit,
        termination_request,
        stdout,
        stderr,
        elapsed: start.elapsed(),
    })
}

struct Worker {
    child: windows::Child,
    armed: bool,
    pipes: [OwnedHandle; 2],
}

impl Worker {
    fn drive(&self, deadline: Instant, mut prefix: Option<&[u8]>, capture: &mut Capture) -> Stop {
        loop {
            if Instant::now() >= deadline {
                return Stop::Deadline;
            }
            match self.child.signaled(0) {
                Ok(true) => return Stop::Exited,
                Ok(false) => {}
                Err(error) => return Stop::ObserveFailed(error),
            }
            let progress = capture.read_round(&self.pipes);
            if capture.failed() {
                return Stop::CaptureFailed;
            }
            if let Some(expected) = prefix.filter(|p| capture.streams[0].bytes.len() >= p.len()) {
                if capture.streams[0].bytes.starts_with(expected) {
                    return Stop::StdoutPrefix;
                }
                // A fixed prefix cannot start matching after it has differed.
                prefix = None;
            }
            pause(deadline, progress);
        }
    }

    fn read_exit(&self) -> ExitObservation {
        match self.child.exit_code() {
            Ok(code) => ExitObservation::Exited(code),
            Err(error) => ExitObservation::ExitCodeFailed(error),
        }
    }

    fn stop(&mut self) -> (Option<io::Result<()>>, ExitObservation) {
        if self.child.signaled(0).is_ok_and(|ready| ready) {
            return (None, self.read_exit());
        }
        let termination = Some(self.child.request_termination());
        let exit = match crate::failure("worker_termination_wait")
            .and_then(|()| self.child.signaled(TERMINATION_WAIT_MS))
        {
            Ok(true) => self.read_exit(),
            Ok(false) => ExitObservation::Unconfirmed,
            Err(error) => ExitObservation::WaitFailed(error),
        };
        (termination, exit)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.stop();
        }
    }
}

fn pause(deadline: Instant, progress: bool) {
    if !progress {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            std::thread::sleep(remaining.min(IDLE_POLL));
        }
    }
}

struct Capture {
    streams: [Output; 2],
    bound: usize,
    chunk: [u8; CHUNK_BYTES],
}

impl Capture {
    fn new(bound: usize) -> io::Result<Self> {
        let make_output = || {
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(bound).map_err(io::Error::other)?;
            Ok::<_, io::Error>(Output {
                bytes,
                discarded: 0,
                state: OutputState::Incomplete,
            })
        };
        Ok(Self {
            streams: [make_output()?, make_output()?],
            bound,
            chunk: [0; CHUNK_BYTES],
        })
    }

    fn read_round(&mut self, pipes: &[OwnedHandle; 2]) -> bool {
        let mut progress = false;
        for (stream, pipe) in self.streams.iter_mut().zip(pipes) {
            if !matches!(stream.state, OutputState::Incomplete) {
                continue;
            }
            match windows::read_pipe(pipe, &mut self.chunk) {
                Ok(windows::Read::Data(n)) => {
                    let keep = n.min(self.bound - stream.bytes.len());
                    stream.bytes.extend_from_slice(&self.chunk[..keep]);
                    stream.discarded = stream.discarded.saturating_add((n - keep) as u64);
                    progress = true;
                }
                Ok(windows::Read::Pending) => {}
                Ok(windows::Read::Closed) => stream.state = OutputState::Closed,
                Err(error) => stream.state = OutputState::ReadFailed(error),
            }
        }
        progress
    }

    fn failed(&self) -> bool {
        self.streams
            .iter()
            .any(|out| matches!(out.state, OutputState::ReadFailed(_)))
    }

    fn drain(&mut self, pipes: &[OwnedHandle; 2], deadline: Instant) {
        while Instant::now() < deadline
            && self
                .streams
                .iter()
                .any(|s| matches!(s.state, OutputState::Incomplete))
        {
            let progress = self.read_round(pipes);
            pause(deadline, progress);
        }
    }
}
