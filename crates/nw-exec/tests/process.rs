#![cfg(all(windows, target_arch = "x86_64"))]
use nw_host::worker::{
    ExitObservation, Limits, OutputState, Report, Stop, run_worker, run_worker_until_stdout,
};
use std::{
    ffi::{OsStr, OsString},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::Path,
    time::Duration,
};

/// Hang detector for one probe process. Unloaded, each 100-round mode takes
/// about 1 s (debug or release), so this is over 100 times that: a slow,
/// loaded machine passes, and a real hang (which never ends) is still killed
/// and reported. It exceeds the probe's own waits (`WAIT`, 30 s), so a probe
/// that times out internally reports its own error before this kills it.
const PROCESS_DEADLINE: Duration = Duration::from_secs(120);
/// How long a hanging probe may take to print `ready`: process start only.
const READY_DEADLINE: Duration = Duration::from_secs(30);
const CAPTURE_BYTES: usize = 64 * 1024;

/// A finished probe process: its status, everything it printed and how long
/// it ran, all of which every failure message carries.
struct Probe {
    mode: String,
    status: u32,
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
        self.status == 0
    }
}

fn executable() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_nw-exec-probe"))
}

fn run(mode: &str, rounds: &str) -> Probe {
    let report = run_worker(
        executable(),
        &[OsStr::new(mode), OsStr::new(rounds)],
        Limits {
            timeout: PROCESS_DEADLINE,
            capture_bytes: CAPTURE_BYTES,
        },
    )
    .unwrap();
    let status = observed_exit(&report);
    Probe {
        mode: format!("{mode} {rounds}"),
        status,
        stdout: String::from_utf8_lossy(&report.stdout.bytes).into_owned(),
        stderr: String::from_utf8_lossy(&report.stderr.bytes).into_owned(),
        elapsed: report.elapsed,
    }
}

fn observed_exit(report: &Report) -> u32 {
    assert!(matches!(report.stop, Stop::Exited), "{report:?}");
    assert!(report.termination_request.is_none(), "{report:?}");
    assert!(matches!(report.stdout.state, OutputState::Closed));
    assert!(matches!(report.stderr.state, OutputState::Closed));
    match report.exit {
        ExitObservation::Exited(code) => code,
        _ => panic!("missing observed exit: {report:?}"),
    }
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
            assert!(
                probe.status == (nw_host::fault::FATAL_EXIT_BASE | category)
                    && probe.stdout.is_empty(),
                "expected fault category {category} and no stdout; {}",
                probe.report()
            );
        }
    }
}

#[test]
fn stuck_worker_is_killed_and_reaped_after_readiness_100_times() {
    for _ in 0..100 {
        let report = run_worker_until_stdout(
            executable(),
            &[OsStr::new("hang")],
            Limits {
                timeout: READY_DEADLINE,
                capture_bytes: CAPTURE_BYTES,
            },
            b"ready",
        )
        .unwrap();
        assert!(matches!(report.stop, Stop::StdoutPrefix), "{report:?}");
        assert!(matches!(report.termination_request, Some(Ok(()))));
        assert!(matches!(report.exit, ExitObservation::Exited(code) if code != 0));
        assert_eq!(
            String::from_utf8_lossy(&report.stdout.bytes).trim(),
            "ready"
        );
        assert!(matches!(report.stdout.state, OutputState::Closed));
        assert!(matches!(report.stderr.state, OutputState::Closed));
    }
}

#[test]
fn overflowing_both_output_streams_preserves_prefix_and_drains_to_exit() {
    let bound = 1024;
    for bytes in [19, bound, 128 * 1024] {
        let count = bytes.to_string();
        let report = run_worker(
            executable(),
            &[OsStr::new("worker-emit"), OsStr::new(&count)],
            Limits {
                timeout: READY_DEADLINE,
                capture_bytes: bound,
            },
        )
        .unwrap();
        assert_eq!(observed_exit(&report), 0);
        for (capture, pattern) in [(&report.stdout, b'o'), (&report.stderr, b'e')] {
            assert_eq!(capture.bytes, vec![pattern; bytes.min(bound)]);
            assert_eq!(capture.discarded, bytes.saturating_sub(bound) as u64);
        }
    }
}

#[test]
fn worker_deadline_terminates_and_observes_exit() {
    let timeout = Duration::from_millis(500);
    let report = run_worker(
        executable(),
        &[OsStr::new("hang")],
        Limits {
            timeout,
            capture_bytes: CAPTURE_BYTES,
        },
    )
    .unwrap();
    assert!(matches!(report.stop, Stop::Deadline), "{report:?}");
    assert!(matches!(report.termination_request, Some(Ok(()))));
    assert!(matches!(report.exit, ExitObservation::Exited(code) if code != 0));
    assert!(report.elapsed >= timeout && report.elapsed < Duration::from_secs(5));
}

#[test]
fn continuous_output_cannot_starve_the_worker_deadline() {
    let report = run_worker(
        executable(),
        &[OsStr::new("worker-flood")],
        Limits {
            timeout: Duration::from_secs(2),
            capture_bytes: 4096,
        },
    )
    .unwrap();
    assert!(matches!(report.stop, Stop::Deadline), "{report:?}");
    assert!(matches!(report.termination_request, Some(Ok(()))));
    assert!(matches!(report.exit, ExitObservation::Exited(code) if code != 0));
    for (capture, pattern) in [(&report.stdout, b'o'), (&report.stderr, b'e')] {
        assert_eq!(capture.bytes, vec![pattern; 4096]);
        assert!(capture.discarded > 0);
    }
    assert!(report.elapsed < Duration::from_secs(8));
}

#[test]
fn worker_cannot_create_an_additional_active_process() {
    passes("worker-no-child", "1", "child refused");
}

#[test]
fn signaled_worker_can_report_the_numeric_still_active_value() {
    assert_eq!(run("worker-exit-259", "1").status, 259);
}

#[test]
fn worker_arguments_are_passed_verbatim_as_a_bounded_utf16_vector() {
    let args = [
        OsString::from(""),
        OsString::from("contains space\tand tab"),
        OsString::from("quoted\"inside"),
        OsString::from(r#"slashes\\"and trailing\\"#),
        OsString::from("& | > ^ %"),
        OsString::from_wide(&[0x03bb, 0xD800, 0x0009]),
    ];
    let mut command = vec![OsStr::new("worker-args")];
    command.extend(args.iter().map(OsString::as_os_str));
    let limits = Limits {
        timeout: READY_DEADLINE,
        capture_bytes: CAPTURE_BYTES,
    };
    let report = run_worker(executable(), &command, limits).unwrap();
    assert_eq!(observed_exit(&report), 0);
    let observed = String::from_utf8(report.stdout.bytes).unwrap();
    let mut observed = observed.lines();
    for arg in &args {
        let expected = arg
            .encode_wide()
            .map(|unit| format!("{unit:04x}"))
            .collect::<String>();
        assert_eq!(observed.next(), Some(expected.as_str()));
    }
    assert!(observed.next().is_none());
    for invalid in [OsString::from_wide(&[0]), OsString::from("a".repeat(32767))] {
        let error = run_worker(executable(), &[&invalid], limits).unwrap_err();
        assert_eq!(error.stage, nw_host::worker::LaunchStage::Input);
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
