//! Bounded offscreen output. Capturing never claims visible presentation.
use super::{Attributes, Error, PixelFormat};
use crate::display::{self, Frame};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureStatus {
    pub frames: u64,
    pub blanks: u64,
    pub submissions: u64,
    /// None until explicit finish or the provider's drop guard has run.
    pub cleanup: Option<bool>,
    pub bytes: usize,
    pub version: Option<u64>,
    /// Non-cryptographic fingerprint, for private fixture/evidence comparison.
    pub checksum: u64,
}

#[derive(Default)]
struct State {
    status: CaptureStatus,
    frame: Option<Frame>,
}

/// One latest frame, shared with the launch owner. At most two 64 MiB pixel
/// vectors coexist while a replacement is captured transactionally. No leases
/// or Vulkan resources survive in this handle. Reading status copies no pixels.
#[derive(Clone, Default)]
pub struct Capture(Arc<Mutex<State>>);
impl Capture {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub fn status(&self) -> CaptureStatus {
        self.lock().status
    }
    /// Inspect the captured pixels without cloning them or exposing mutation.
    pub fn inspect<R>(&self, inspect: impl FnOnce(Option<&Frame>) -> R) -> R {
        inspect(self.lock().frame.as_ref())
    }
    pub(super) fn accept(&self, frame: Frame) {
        let mut state = self.lock();
        state.status.frames = state.status.frames.saturating_add(1);
        state.status.bytes = frame.pixels.len();
        state.status.version = frame.version.map(|(_, version)| version);
        state.status.checksum = frame
            .pixels
            .iter()
            .fold(0xcbf29ce484222325u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
            });
        state.frame = Some(frame);
    }
    pub(super) fn blank(&self) {
        let mut state = self.lock();
        state.status.blanks = state.status.blanks.saturating_add(1);
        state.status.bytes = 0;
        state.status.version = None;
        state.status.checksum = 0;
        state.frame = None;
    }
    pub(super) fn submitted(&self, count: u64) {
        self.lock().status.submissions = count;
    }
    pub(super) fn finished(&self, ok: bool) {
        self.lock().status.cleanup = Some(ok);
    }
}

pub(super) fn attributes(value: Attributes) -> Result<display::Attributes, Error> {
    let format = match value.format {
        PixelFormat::Rgba8 => display::PixelFormat::Rgba8Srgb,
        PixelFormat::Bgra8 => display::PixelFormat::Bgra8Srgb,
        other => return Err(Error::UnsupportedFormat(other)),
    };
    Ok(display::Attributes {
        format,
        tiling: display::Tiling::Linear,
        width: value.width,
        height: value.height,
        pitch: value.pitch,
    })
}
