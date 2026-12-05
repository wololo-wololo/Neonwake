//! Owning-thread presentation of snapshots captured at the ordered flip point.
use crate::display::{self, Display, Frame, Producers, Screen};
use crate::schedule::{self, Status, Token};
use crate::screen::WindowScreen;
use nw_memory::Memory;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PresentationStatus {
    pub queued: u64,
    /// Only presentations whose submission and present fence have retired.
    pub presented: u64,
    pub hidden: u64,
    pub submissions: u64,
    pub cleanup: Option<bool>,
}

/// Counters only: no window, Vulkan resources, frames or canonical leases.
#[derive(Clone, Default)]
pub struct PresentationObserver(Arc<Mutex<PresentationStatus>>);
impl PresentationObserver {
    pub fn status(&self) -> PresentationStatus {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn update(&self, f: impl FnOnce(&mut PresentationStatus)) {
        f(&mut self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner));
    }
    pub(super) fn submitted(&self, count: u64) {
        self.update(|s| s.submissions = count);
    }
    pub(super) fn finished(&self, ok: bool) {
        self.update(|s| s.cleanup = Some(ok));
    }
}

struct CapturedOnly;
impl Producers for CapturedOnly {
    fn status(&self, _: Token) -> Result<Status, schedule::Error> {
        // Every entry is already Ready. A producer query is an invariant failure.
        Err(schedule::Error::Invalid)
    }
}

pub(super) struct Presentation {
    pub(super) display: Display<WindowScreen>,
    pub(super) observer: PresentationObserver,
}
impl Presentation {
    pub(super) fn new(memory: Memory, screen: WindowScreen) -> Self {
        Self {
            display: Display::new(memory, screen),
            observer: PresentationObserver::default(),
        }
    }
    fn record(&self) {
        let status = self.display.status();
        self.observer.update(|s| {
            s.queued = status.submitted;
            s.presented = status.presented;
            s.hidden = status.hidden;
        });
    }
    pub(super) fn admit(&self) -> Result<(), display::Error> {
        self.display.can_submit_captured()
    }
    pub(super) fn accept(&mut self, frame: Frame, argument: u64) -> Result<(), display::Error> {
        self.display.submit_captured(frame, argument as i64)?;
        self.record();
        Ok(())
    }
    pub(super) fn pump(&mut self) -> Result<bool, display::Error> {
        let closed = self
            .display
            .screen()
            .close_requested()
            .map_err(display::Error::Screen)?;
        let result = self.display.pump(&CapturedOnly);
        self.record();
        result.map(|_| closed)
    }
    pub(super) fn finish(&mut self) -> Result<(), schedule::Error> {
        // Each existing Screen operation has its own device wait bound. This
        // deadline bounds retries; the launcher job bounds the whole teardown.
        let deadline = Instant::now() + Duration::from_secs(5);
        let result = loop {
            let result = self.display.finish(&CapturedOnly);
            self.record();
            match result {
                Err(display::Error::Timeout) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                result => break result,
            }
        };
        if result.is_err() {
            // Finish even after display failure or retry expiry. WindowScreen
            // retains its quarantine when completion cannot be proved.
            let _ = self.display.screen_mut().finish();
        }
        result.map_err(|e| match e {
            display::Error::Screen(e) => e.into(),
            display::Error::Timeout => schedule::Error::Timeout,
            _ => schedule::Error::Invalid,
        })
    }
}
