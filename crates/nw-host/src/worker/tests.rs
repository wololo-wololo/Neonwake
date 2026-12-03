use super::*;
use std::{fs::File, io::Write, path::PathBuf};

fn script() -> (PathBuf, [&'static OsStr; 4]) {
    (
        std::env::current_exe().unwrap(),
        [
            OsStr::new("--exact"),
            OsStr::new("worker::tests::fixture_park"),
            OsStr::new("--ignored"),
            OsStr::new("--nocapture"),
        ],
    )
}

#[test]
#[ignore = "started by the worker supervisor tests"]
fn fixture_park() {
    if std::env::args().nth(2).as_deref() != Some("worker::tests::fixture_park") {
        return;
    }
    println!("worker-body-ready");
    std::io::stdout().flush().unwrap();
    loop {
        std::thread::park();
    }
}

fn suspend_fixture() -> Worker {
    let (binary, args) = script();
    let (child, pipes) = windows::spawn(&binary, &args).unwrap();
    child.verify_job().unwrap();
    Worker {
        child,
        armed: true,
        pipes,
    }
}

fn inject<T>(point: &'static str, action: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            crate::tests::FAIL.set("");
        }
    }
    crate::tests::FAIL.set(point);
    let _reset = Reset;
    action()
}

#[test]
fn failed_pre_resume_gate_retires_child_without_executing_the_body() {
    let (binary, args) = script();
    let report = inject("worker_resume", || {
        run_worker(
            &binary,
            &args,
            Limits {
                timeout: Duration::from_secs(10),
                capture_bytes: 4096,
            },
        )
        .unwrap()
    });
    assert!(matches!(report.stop, Stop::BeforeResume(_)), "{report:?}");
    assert!(
        matches!(report.exit, ExitObservation::Exited(1)),
        "{report:?}"
    );
    assert!(report.stdout.bytes.is_empty(), "{report:?}");
    assert!(report.stderr.bytes.is_empty(), "{report:?}");
}

#[test]
fn termination_request_failure_is_separate_from_observed_exit() {
    let mut worker = suspend_fixture();
    let (request, exit) = inject("worker_terminate", || worker.stop());
    worker.armed = false;
    assert!(matches!(request, Some(Err(_))));
    assert!(matches!(exit, ExitObservation::Exited(_)), "{exit:?}");
}

#[test]
fn wait_failure_does_not_count_as_observed_exit() {
    let mut worker = suspend_fixture();
    let (request, exit) = inject("worker_termination_wait", || worker.stop());
    worker.armed = false;
    assert!(matches!(request, Some(Ok(()))));
    assert!(matches!(exit, ExitObservation::WaitFailed(_)));
    assert!(worker.child.signaled(TERMINATION_WAIT_MS).unwrap());
}

#[test]
fn unwind_stops_the_started_child_and_job() {
    let mut worker = suspend_fixture();
    let observer = worker.child.process.try_clone().unwrap();
    worker.child.resume().unwrap();
    let unwind = std::panic::catch_unwind(move || {
        let _owned_worker = worker;
        panic!("authored worker supervisor unwind");
    });
    assert!(unwind.is_err());
    // The guard itself must have waited for exit before finishing the unwind.
    assert!(windows::wait_process(&observer, 0).unwrap());
}

#[test]
fn drain_stops_at_deadline_with_a_writer_still_open() {
    let (stdout, stdout_writer) = windows::output_pipe().unwrap();
    let (stderr, stderr_writer) = windows::output_pipe().unwrap();
    let mut retained_writer = File::from(stdout_writer);
    retained_writer.write_all(b"abcdefgh").unwrap();
    drop(stderr_writer);
    let mut capture = Capture::new(4).unwrap();
    let start = Instant::now();
    capture.drain(&[stdout, stderr], start + Duration::from_millis(25));
    assert!(start.elapsed() < Duration::from_secs(5));
    let [stdout, stderr] = capture.streams;
    assert_eq!(stdout.bytes, b"abcd");
    assert_eq!(stdout.discarded, 4);
    assert!(matches!(stdout.state, OutputState::Incomplete));
    assert!(matches!(stderr.state, OutputState::Closed));
    drop(retained_writer);
}
