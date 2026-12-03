//! Host audio output through the Windows waveform-audio API (#137).
//!
//! A [`WaveOut`] owns one default-device stream with a ring of `depth`
//! prepared buffers of one granule each. [`WaveOut::played`] counts the
//! buffers the device has returned, in submission order; a host thread
//! advances it on the device's completion event and calls the wake hook.
//! Nothing is counted on a timer. Dropping the stream resets the device,
//! which discards unplayed buffers, and releases every buffer only after
//! the device has returned it.
use std::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Media::Audio::{
    CALLBACK_EVENT, HWAVEOUT, WAVE_FORMAT_PCM, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR,
    WAVERR_BADFORMAT, WHDR_DONE, waveOutClose, waveOutOpen, waveOutPrepareHeader, waveOutReset,
    waveOutUnprepareHeader, waveOutWrite,
};
use windows_sys::Win32::Media::MMSYSERR_NOERROR;
use windows_sys::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForSingleObject,
};

/// Interleaved little-endian sample encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    S16,
    F32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioError {
    /// The format is outside what this output plays without remapping.
    Unsupported,
    /// The device is missing, failed, or the call broke the ring contract.
    Lost,
}

/// Called from the completion thread after `played` increases.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// The most buffers one stream may hold.
pub const MAX_DEPTH: usize = 8;
/// The largest granule in bytes.
pub const MAX_GRANULE: usize = 64 * 1024;

/// Streams whose device refused to close, so their buffers were leaked
/// rather than freed. Tests check a normal teardown leaks nothing.
#[cfg(test)]
static LEAKED: AtomicU64 = AtomicU64::new(0);

/// Align the header so its `dwFlags` field is 4-byte aligned for atomics:
/// it is at byte 24 of the packed 48-byte record on x86-64.
#[repr(C, align(8))]
struct Header(UnsafeCell<WAVEHDR>);

/// The ring shared by the writer, the completion thread and the device.
struct Ring {
    headers: Box<[Header]>,
    data: Box<[UnsafeCell<u8>]>,
    granule: usize,
    queued: AtomicU64,
    played: AtomicU64,
    stop: AtomicBool,
}
// SAFETY: `headers` and `data` are only accessed under the ring protocol:
// the writer (one `&mut WaveOut`) touches slot `k % depth` only after slot
// `k - depth` is counted as played, so neither the device nor the completion
// thread uses it; the completion thread and the device share `dwFlags`
// only through atomic access. Every other field is atomic.
unsafe impl Sync for Ring {}
// SAFETY: as above; the raw pointers in the headers point into `data`,
// which moves with the ring and is never reallocated.
unsafe impl Send for Ring {}

impl Ring {
    /// A pointer to byte `start` of the ring with provenance over all of
    /// `data`, so a whole granule may be accessed through it.
    fn byte(&self, start: usize) -> *mut u8 {
        UnsafeCell::raw_get(self.data.as_ptr().wrapping_add(start))
    }
    fn flags(&self, slot: usize) -> &AtomicU32 {
        let header = self.headers[slot].0.get();
        // SAFETY: `Header` is 8-aligned and `dwFlags` is at offset 24 of
        // the packed record, so the pointer is 4-aligned, valid for the
        // ring's lifetime, and every concurrent access to it (ours and the
        // device's, which writes it as an aligned DWORD) is atomic.
        unsafe { AtomicU32::from_ptr(std::ptr::addr_of_mut!((*header).dwFlags)) }
    }
    /// Counts returned buffers in submission order. Returns whether any were.
    fn count(&self) -> bool {
        let depth = self.headers.len() as u64;
        let mut advanced = false;
        loop {
            let played = self.played.load(Ordering::Relaxed);
            if played >= self.queued.load(Ordering::Acquire)
                || self
                    .flags((played % depth) as usize)
                    .load(Ordering::Acquire)
                    & WHDR_DONE
                    == 0
            {
                return advanced;
            }
            self.played.store(played + 1, Ordering::Release);
            advanced = true;
        }
    }
}

/// One open default-device stream.
pub struct WaveOut {
    device: HWAVEOUT,
    event: HANDLE,
    ring: Arc<Ring>,
    thread: Option<JoinHandle<()>>,
    failed: bool,
}
// SAFETY: the waveform handle and event may be used from any thread; the
// ring is Send + Sync and the join handle is Send.
unsafe impl Send for WaveOut {}

/// The waveform format record for `channels` of `encoding` at `rate`.
/// Only mono and stereo are admitted: their speaker positions are fixed by
/// the format itself, so no channel order is assumed.
fn format(channels: u16, encoding: Encoding, rate: u32) -> Result<WAVEFORMATEX, AudioError> {
    if !matches!(channels, 1 | 2) || rate == 0 {
        return Err(AudioError::Unsupported);
    }
    let (tag, bits) = match encoding {
        Encoding::S16 => (WAVE_FORMAT_PCM, 16),
        Encoding::F32 => (WAVE_FORMAT_IEEE_FLOAT, 32),
    };
    let align = channels * bits / 8;
    Ok(WAVEFORMATEX {
        wFormatTag: tag as u16,
        nChannels: channels,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate
            .checked_mul(u32::from(align))
            .ok_or(AudioError::Unsupported)?,
        nBlockAlign: align,
        wBitsPerSample: bits,
        cbSize: 0,
    })
}

impl WaveOut {
    /// Opens the default output device. `granule` bytes must be a nonzero
    /// whole number of frames up to MAX_GRANULE, and `depth` 1 to MAX_DEPTH.
    pub fn open(
        channels: u16,
        encoding: Encoding,
        rate: u32,
        granule: usize,
        depth: usize,
        wake: Wake,
    ) -> Result<Self, AudioError> {
        let wfx = format(channels, encoding, rate)?;
        if granule == 0
            || granule > MAX_GRANULE
            || !granule.is_multiple_of(usize::from(wfx.nBlockAlign))
            || !(1..=MAX_DEPTH).contains(&depth)
        {
            return Err(AudioError::Unsupported);
        }
        let ring = Arc::new(Ring {
            headers: (0..depth)
                .map(|_| Header(UnsafeCell::new(WAVEHDR::default())))
                .collect(),
            data: (0..granule * depth).map(|_| UnsafeCell::new(0)).collect(),
            granule,
            queued: AtomicU64::new(0),
            played: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        });
        // SAFETY: plain auto-reset, unsignalled, unnamed event.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(AudioError::Lost);
        }
        let mut device: HWAVEOUT = std::ptr::null_mut();
        // SAFETY: `device` and `wfx` are valid for the call; the event
        // handle outlives the device, which is closed in `Drop` (or below)
        // before the event.
        let opened = unsafe {
            waveOutOpen(
                &mut device,
                WAVE_MAPPER,
                &wfx,
                event as usize,
                0,
                CALLBACK_EVENT,
            )
        };
        if opened != MMSYSERR_NOERROR {
            // SAFETY: the event is ours and nothing else holds it.
            unsafe { CloseHandle(event) };
            return Err(match opened {
                WAVERR_BADFORMAT => AudioError::Unsupported,
                _ => AudioError::Lost,
            });
        }
        let mut out = Self {
            device,
            event,
            ring,
            thread: None,
            failed: false,
        };
        for slot in 0..depth {
            let header = out.ring.headers[slot].0.get();
            // SAFETY: no other thread exists yet and the device holds no
            // buffer, so this is the only access; the data pointer stays
            // valid until the header is unprepared in `Drop`.
            let prepared = unsafe {
                (*header).lpData = out.ring.byte(slot * granule);
                (*header).dwBufferLength = granule as u32;
                waveOutPrepareHeader(device, header, size_of::<WAVEHDR>() as u32)
            };
            if prepared != MMSYSERR_NOERROR {
                return Err(AudioError::Lost);
            }
        }
        let ring = Arc::clone(&out.ring);
        let event_bits = event as usize;
        let thread = std::thread::Builder::new()
            .name("nw-audio-out".into())
            .spawn(move || {
                loop {
                    // SAFETY: the event outlives this thread: `Drop` joins
                    // it before closing the handle.
                    unsafe { WaitForSingleObject(event_bits as HANDLE, INFINITE) };
                    if ring.stop.load(Ordering::Acquire) {
                        return;
                    }
                    if ring.count() {
                        wake();
                    }
                }
            })
            .map_err(|_| AudioError::Lost)?;
        out.thread = Some(thread);
        Ok(out)
    }

    /// Queues one granule. `Lost` if the length is wrong, the ring is full
    /// (the caller must wait for `played`), or the device refuses it.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), AudioError> {
        let ring = &*self.ring;
        let depth = ring.headers.len() as u64;
        let queued = ring.queued.load(Ordering::Relaxed);
        if self.failed
            || bytes.len() != ring.granule
            || queued - ring.played.load(Ordering::Acquire) >= depth
        {
            return Err(AudioError::Lost);
        }
        let slot = (queued % depth) as usize;
        let start = slot * ring.granule;
        let flags = ring.flags(slot);
        flags.fetch_and(!WHDR_DONE, Ordering::AcqRel);
        let header = ring.headers[slot].0.get();
        // SAFETY: the slot's previous buffer was counted as played (checked
        // above), so the device and the completion thread no longer use its
        // bytes; `&mut self` makes this the only writer, and the range lies
        // inside `data`. The header stays prepared and pinned in the ring.
        let written = unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ring.byte(start), bytes.len());
            waveOutWrite(self.device, header, size_of::<WAVEHDR>() as u32)
        };
        if written != MMSYSERR_NOERROR {
            self.failed = true;
            return Err(AudioError::Lost);
        }
        ring.queued.store(queued + 1, Ordering::Release);
        // A completion that raced the store above is counted on the next
        // event, and `SetEvent` makes sure there is one.
        // SAFETY: the event is open for the stream's lifetime.
        unsafe { SetEvent(self.event) };
        Ok(())
    }

    /// Granules the device has returned since open. Monotonic.
    pub fn played(&self) -> u64 {
        self.ring.played.load(Ordering::Acquire)
    }
}

impl Drop for WaveOut {
    fn drop(&mut self) {
        self.ring.stop.store(true, Ordering::Release);
        // SAFETY: the device handle is open and ours. Reset asks the device
        // to return every buffer; whether it did is checked by the close.
        unsafe { waveOutReset(self.device) };
        // SAFETY: the event is open; it wakes the completion thread.
        unsafe { SetEvent(self.event) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        for header in &self.ring.headers {
            // SAFETY: the completion thread has ended, so no thread of ours
            // uses the header, and it is still pinned in the ring. The API
            // refuses (WAVERR_STILLPLAYING) a header the device still holds
            // and leaves it untouched; an unprepared header is a no-op.
            unsafe {
                waveOutUnprepareHeader(self.device, header.0.get(), size_of::<WAVEHDR>() as u32)
            };
        }
        // SAFETY: the device handle is open and ours. The close fails, and
        // leaves the device open, while any written buffer is unreturned.
        if unsafe { waveOutClose(self.device) } != MMSYSERR_NOERROR {
            // The reset did not return every buffer (for example a failed
            // device), so the device may still write the ring or signal the
            // event. Leak both rather than free memory it may use.
            #[cfg(test)]
            LEAKED.fetch_add(1, Ordering::Relaxed);
            std::mem::forget(Arc::clone(&self.ring));
            return;
        }
        // SAFETY: the device is closed, so nothing signals the event any
        // more, and the completion thread that waited on it has ended.
        unsafe { CloseHandle(self.event) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_records_are_exact() {
        let f = format(2, Encoding::S16, 48_000).unwrap();
        let (tag, block, avg, bits) = (
            f.wFormatTag,
            f.nBlockAlign,
            f.nAvgBytesPerSec,
            f.wBitsPerSample,
        );
        assert_eq!((tag, block, avg, bits), (1, 4, 192_000, 16));
        let f = format(1, Encoding::F32, 48_000).unwrap();
        let (tag, block, avg, bits) = (
            f.wFormatTag,
            f.nBlockAlign,
            f.nAvgBytesPerSec,
            f.wBitsPerSample,
        );
        assert_eq!((tag, block, avg, bits), (3, 4, 192_000, 32));
        for channels in [0, 3, 6, 8] {
            assert_eq!(
                format(channels, Encoding::S16, 48_000).err(),
                Some(AudioError::Unsupported)
            );
        }
        assert_eq!(
            format(2, Encoding::S16, 0).err(),
            Some(AudioError::Unsupported)
        );
    }

    #[test]
    fn header_flags_are_aligned() {
        assert_eq!(std::mem::offset_of!(WAVEHDR, dwFlags), 24);
        assert_eq!(align_of::<Header>(), 8);
    }

    #[test]
    fn bad_geometry_is_refused_before_the_device() {
        let wake: Wake = Arc::new(|| {});
        for (granule, depth) in [
            (0, 2),
            (2, 2),
            (MAX_GRANULE + 4, 2),
            (1024, 0),
            (1024, MAX_DEPTH + 1),
        ] {
            let got = WaveOut::open(2, Encoding::S16, 48_000, granule, depth, Arc::clone(&wake));
            assert_eq!(
                got.err(),
                Some(AudioError::Unsupported),
                "{granule} {depth}"
            );
        }
    }

    /// Plays silence on the default device and checks that every granule
    /// is counted only after the device returns it. Needs an audio device.
    #[test]
    #[ignore = "needs a host audio output device"]
    fn default_device_counts_returned_granules() {
        use std::sync::{Condvar, Mutex};
        let signal = Arc::new((Mutex::new(()), Condvar::new()));
        let s = Arc::clone(&signal);
        let wake: Wake = Arc::new(move || s.1.notify_all());
        let granule = 256 * 4;
        let mut out = WaveOut::open(2, Encoding::S16, 48_000, granule, 2, wake).unwrap();
        let silence = vec![0u8; granule];
        assert_eq!(out.write(&silence[1..]), Err(AudioError::Lost));
        // Nothing is counted before anything is written, however long it waits.
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(out.played(), 0);
        out.write(&silence).unwrap();
        out.write(&silence).unwrap();
        // A third write into a full ring is refused unless the device has
        // returned a buffer by then.
        if out.write(&silence).is_ok() {
            assert!(out.played() >= 1);
            while out.played() < 3 {
                std::thread::yield_now();
            }
        } else {
            while out.played() < 2 {
                std::thread::yield_now();
            }
            out.write(&silence).unwrap();
            while out.played() < 3 {
                std::thread::yield_now();
            }
        }
        for i in 3..35u64 {
            let mut guard = signal.0.lock().unwrap();
            while i - out.played() >= 2 {
                guard = signal
                    .1
                    .wait_timeout(guard, std::time::Duration::from_secs(1))
                    .unwrap()
                    .0;
            }
            drop(guard);
            out.write(&silence).unwrap();
            assert!(out.played() <= i + 1);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while out.played() < 35 {
            assert!(
                std::time::Instant::now() < deadline,
                "device stopped returning buffers"
            );
            std::thread::yield_now();
        }
        assert_eq!(out.played(), 35);
        drop(out);
        assert_eq!(LEAKED.load(Ordering::Relaxed), 0);
    }

    /// Dropping a stream while the device holds unplayed buffers returns
    /// them through the reset, so the device closes and nothing leaks.
    #[test]
    #[ignore = "needs a host audio output device"]
    fn dropping_with_queued_buffers_closes_the_device() {
        let granule = 2048 * 4;
        let silence = vec![0u8; granule];
        for _ in 0..4 {
            let mut out =
                WaveOut::open(2, Encoding::S16, 48_000, granule, 2, Arc::new(|| {})).unwrap();
            out.write(&silence).unwrap();
            out.write(&silence).unwrap();
            drop(out);
        }
        assert_eq!(LEAKED.load(Ordering::Relaxed), 0);
    }
}
