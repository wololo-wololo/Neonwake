#![cfg(all(windows, target_arch = "x86_64"))]
use std::{
    io::BufRead,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn run(mode: &str, rounds: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_nw-exec-probe"))
        .args([mode, rounds])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!("worker deadline exceeded: {:?}", output.status.code());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn windows_execution_abi_callbacks_tls_and_cancellation_repeat_100_times() {
    let output = run("suite", "100");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("suite passed rounds=100 return=42 args=21 callback=42 redzone=42 alignment=8 tls_threads=8 cleanup=0"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("authored import panic probe"));
}

#[test]
fn actual_native_faults_have_stable_categories_and_do_not_escape_worker() {
    for _ in 0..100 {
        for (mode, category) in [("access", 1), ("illegal", 2), ("divide", 3), ("stack", 4)] {
            let output = run(mode, "1");
            assert_eq!(
                output.status.code().unwrap() as u32,
                nw_host::fault::FATAL_EXIT_BASE | category,
                "{mode}"
            );
            assert!(output.stdout.is_empty());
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
        let ready = rx.recv_timeout(Duration::from_secs(10));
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
fn polled_loops_stop_at_safepoints_without_imports_repeat_100_times() {
    let output = run("loops", "100");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("loops passed rounds=100 counts=12 preserved=9 cancelled=2 coordinator=3 sticky=2 exits=3 callback=1 tls-error=2")
    );
}

#[test]
fn participant_imports_are_coordinator_requests_repeat_100_times() {
    let output = run("imports", "100");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains(
        "imports passed rounds=100 exact=2 loop=20x2 blocked=1 abort=1 cancel-close=3 callbacks=rejected stack=6 reuse=20 spaces=2 one-way=1 fixture-rdx=0"
    ));
}

/// Prints the poll benchmark (see docs/EXECUTION_COORDINATOR.md). Timing
/// only, so it never fails on a slow machine: run with `--ignored
/// --nocapture`, preferably in release.
#[test]
#[ignore = "benchmark; timing, not a correctness check"]
fn poll_benchmark() {
    let output = run("bench", "1");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    print!("{}", String::from_utf8_lossy(&output.stdout));
}
