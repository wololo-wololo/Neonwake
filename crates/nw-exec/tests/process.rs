#![cfg(all(windows, target_arch = "x86_64"))]
use std::{
    io::{BufRead, Read},
    process::{Command, ExitStatus, Stdio},
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// Hang detector for one probe process. Unloaded, each 100-round mode takes
/// about 1 s (debug or release), so this is over 100 times that: a slow,
/// loaded machine passes, and a real hang (which never ends) is still killed
/// and reported. It exceeds the probe's own waits (`WAIT`, 30 s), so a probe
/// that times out internally reports its own error before this kills it.
const PROCESS_DEADLINE: Duration = Duration::from_secs(120);
/// How long a hanging probe may take to print `ready`: process start only.
const READY_DEADLINE: Duration = Duration::from_secs(30);

/// A finished probe process: its status, everything it printed and how long
/// it ran, all of which every failure message carries.
struct Probe {
    mode: String,
    status: ExitStatus,
    stdout: String,
    stderr: String,
    elapsed: Duration,
}
impl Probe {
    fn report(&self) -> String {
        format!(
            "probe `{}`: {} after {:.2?} (deadline {:?})\n--- stdout ---\n{}\n--- stderr ---\n{}",
            self.mode, self.status, self.elapsed, PROCESS_DEADLINE, self.stdout, self.stderr
        )
    }
    fn success(&self) -> bool {
        self.status.success()
    }
}

/// Reads a pipe to its end on its own thread.
fn drain(mut pipe: impl Read + Send + 'static) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// Runs the probe in `mode`. Both pipes are drained while it runs, so its
/// output can never block it. Past `PROCESS_DEADLINE` it is killed and the
/// test fails with everything it printed.
fn run(mode: &str, rounds: &str) -> Probe {
    let start = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_nw-exec-probe"))
        .args([mode, rounds])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let killed = loop {
        if child.try_wait().unwrap().is_some() {
            break false;
        }
        if start.elapsed() >= PROCESS_DEADLINE {
            let _ = child.kill();
            break true;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let status = child.wait().unwrap();
    let probe = Probe {
        mode: format!("{mode} {rounds}"),
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
        elapsed: start.elapsed(),
    };
    assert!(!killed, "deadline exceeded, killed; {}", probe.report());
    probe
}

/// Runs the probe and requires success with `line` in its stdout.
fn passes(mode: &str, rounds: &str, line: &str) -> Probe {
    let probe = run(mode, rounds);
    assert!(
        probe.success() && probe.stdout.contains(line),
        "expected success and `{line}`; {}",
        probe.report()
    );
    probe
}

#[test]
fn windows_execution_abi_callbacks_tls_and_cancellation_repeat_100_times() {
    let probe = passes(
        "suite",
        "100",
        "suite passed rounds=100 return=42 args=21 callback=42 redzone=42 alignment=8 tls_threads=8 cleanup=0",
    );
    assert!(
        probe.stderr.contains("authored import panic probe"),
        "{}",
        probe.report()
    );
}

#[test]
fn actual_native_faults_have_stable_categories_and_do_not_escape_worker() {
    for _ in 0..100 {
        for (mode, category) in [("access", 1), ("illegal", 2), ("divide", 3), ("stack", 4)] {
            let probe = run(mode, "1");
            let code = probe.status.code().map(|c| c as u32);
            assert!(
                code == Some(nw_host::fault::FATAL_EXIT_BASE | category) && probe.stdout.is_empty(),
                "expected fault category {category} and no stdout; {}",
                probe.report()
            );
        }
    }
}

#[test]
fn stuck_worker_is_killed_and_reaped_after_readiness_100_times() {
    for _ in 0..100 {
        let mut child = Command::new(env!("CARGO_BIN_EXE_nw-exec-probe"))
            .arg("hang")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut line = String::new();
            let result = std::io::BufReader::new(stdout).read_line(&mut line);
            let _ = tx.send((result, line));
        });
        let ready = rx.recv_timeout(READY_DEADLINE);
        if ready.is_ok() {
            let deadline = Instant::now() + Duration::from_millis(10);
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        // Always terminate/reap, including a failed readiness assertion.
        let killed = child.kill();
        let status = child.wait();
        reader.join().unwrap();
        let (result, line) = ready.expect("worker readiness deadline");
        result.unwrap();
        assert_eq!(line.trim(), "ready");
        killed.unwrap();
        assert!(!status.unwrap().success());
        assert!(child.try_wait().unwrap().is_some());
    }
}

#[test]
fn polled_loops_of_every_admitted_form_stop_at_safepoints_repeat_100_times() {
    passes(
        "loops",
        "100",
        "loops passed rounds=100 counts=26 preserved=18 cancelled=8 coordinator=12 sticky=2 exits=3 callback=1 tls-error=2 max-quiesce-us=",
    );
}

#[test]
fn participant_imports_are_coordinator_requests_repeat_100_times() {
    passes(
        "imports",
        "100",
        "imports passed rounds=100 exact=2 loop=20x2 blocked=1 abort=1 cancel-close=3 callbacks=rejected stack=6 reuse=20 spaces=2 one-way=1 fixture-rdx=0",
    );
}

#[test]
fn guest_threads_are_participants_with_their_own_slots_repeat_100_times() {
    passes(
        "threads",
        "100",
        "threads passed rounds=100 concurrent=1+8+64 distinct-tls=1 stacks=isolated cancel=64 fault=1-of-8 tls-cache=echo6+poll reuse=1000+20x return-slot=1 thread-exit=1 reserved=2 dropped=1 exhausted=1 late-reject=1 process=rejected exits=10280",
    );
}

#[test]
fn key_destructors_run_as_callbacks_on_exiting_threads_repeat_100_times() {
    passes(
        "callbacks",
        "100",
        "callbacks passed rounds=100 one-key=1 three-keys=return+exit iterations=4 imports=errno+key loop=polled cancel=1 concurrent=8 depth=8+refused exit-in-callback=1 missing=1",
    );
}

/// Prints the poll benchmark (see docs/EXECUTION_COORDINATOR.md). Timing
/// only, so it never fails on a slow machine: run with `--ignored
/// --nocapture`, preferably in release.
#[test]
#[ignore = "benchmark; timing, not a correctness check"]
fn poll_benchmark() {
    let probe = run("bench", "1");
    assert!(probe.success(), "{}", probe.report());
    print!("{}", probe.stdout);
}

/// Prints the guest-thread benchmark (see docs/TLS_LIFECYCLE.md, guest
/// threads): start-to-exit cost and TLS loads on 1, 16 and 64 threads.
/// Timing only: run with `--ignored --nocapture`, in release.
#[test]
#[ignore = "benchmark; timing, not a correctness check"]
fn guest_thread_benchmark() {
    let probe = run("threads-bench", "1");
    assert!(probe.success(), "{}", probe.report());
    print!("{}", probe.stdout);
}
