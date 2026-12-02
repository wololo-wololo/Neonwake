//! Opt-in deterministic test instrumentation. No environment-controlled faults.
//! Cleanup faults deliberately suppress one OS call, leaving an actual resource
//! unreleased until test-process exit. Logical owner counts are NOT an OS oracle.
use std::{cell::RefCell, io};

#[derive(Clone, Copy, Debug, Default)]
pub struct Report {
    pub matched_calls: usize,
    pub live_backings: isize,
    pub live_views: isize,
    pub suppressed_closes: usize,
    pub suppressed_unmaps: usize,
}
struct State {
    point: &'static str,
    nth: usize,
    report: Report,
}
thread_local! { static STATE: RefCell<Option<State>> = const { RefCell::new(None) }; }

/// Single-thread harness. Nested use is a harness error; RAII resets on panic.
pub fn with_fault<R>(point: &'static str, nth: usize, action: impl FnOnce() -> R) -> (R, Report) {
    assert!(nth != 0);
    STATE.with_borrow_mut(|s| {
        assert!(s.is_none());
        *s = Some(State {
            point,
            nth,
            report: Report::default(),
        });
    });
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            STATE.with_borrow_mut(|s| *s = None);
        }
    }
    let _reset = Reset;
    let result = action();
    let report = STATE.with_borrow(|s| s.as_ref().expect("active harness").report);
    (result, report)
}
pub(super) fn count(backings: isize, views: isize) {
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            s.report.live_backings += backings;
            s.report.live_views += views;
        }
    });
}
pub(super) fn check(point: &str) -> io::Result<()> {
    STATE.with_borrow_mut(|s| {
        let Some(s) = s.as_mut().filter(|s| s.point == point) else {
            return Ok(());
        };
        s.report.matched_calls += 1;
        if s.report.matched_calls != s.nth {
            return Ok(());
        }
        if point == "close" {
            s.report.suppressed_closes += 1;
        }
        if point == "unmap" {
            s.report.suppressed_unmaps += 1;
        }
        Err(io::Error::other("injected host failure"))
    })
}
