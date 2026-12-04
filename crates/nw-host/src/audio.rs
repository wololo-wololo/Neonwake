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

/// A device header, over-aligned so its `dwFlags` field can be viewed as an
/// `AtomicU32` (`WAVEHDR` itself is `packed(1)`).
#[repr(C, align(8))]
struct Header(UnsafeCell<WAVEHDR>);
// TYPE FACT (std `UnsafeCell` docs: same in-memory representation as its
// inner type; Reference: a `repr(C)` struct's first field is at offset 0):
// `dwFlags` sits at `Header` address + `offset_of!(WAVEHDR, dwFlags)`. Both
// terms are multiples of `AtomicU32`'s alignment, checked at compile time
// for every built target, so `Ring::flags` never forms a misaligned atomic.
const _: () = assert!(
    align_of::<Header>().is_multiple_of(align_of::<AtomicU32>())
        && std::mem::offset_of!(WAVEHDR, dwFlags).is_multiple_of(align_of::<AtomicU32>())
);

/// The ring shared by the writer, the completion thread and the device.
///
/// Ring protocol (the module invariant the unsafe code below relies on).
/// Buffer `k` (the k-th write since open) lives in slot `k % depth`.
/// 1. Only `WaveOut::write`, through `&mut WaveOut`, writes a slot's bytes,
///    clears its `WHDR_DONE` and hands its header to the device, and only
///    while `queued - played < depth` (so buffer `k - depth`, the slot's
///    previous occupant, has been counted played).
/// 2. Only the completion thread advances `played`, and only past buffer
///    `played` after observing `WHDR_DONE` in its slot while
///    `played < queued`.
/// 3. Rust code reads or writes `dwFlags` only through [`Ring::flags`].
///    FFI dependency lemma (Win32 waveform-audio docs, WAVEHDR): the driver
///    sets `WHDR_DONE` when it is finished with the buffer and does not
///    touch the buffer or its header afterwards until the next
///    `waveOutWrite`; on the x86-64 Windows targets this module is built
///    for, that is one aligned 32-bit store, which our atomic loads may
///    observe. Rust's memory model does not govern the driver's own threads.
struct Ring {
    // Safety invariant: `depth = headers.len()` is 1..=MAX_DEPTH; while the
    // device is open every header is prepared with `lpData` pointing at
    // byte `slot * granule` of `data` (provenance over all of `data`) and
    // `dwBufferLength == granule`. Neither box is reallocated or moved out.
    headers: Box<[Header]>,
    // Safety invariant: `data.len() == granule * depth`.
    data: Box<[UnsafeCell<u8>]>,
    granule: usize,
    // Safety invariant: `played <= queued <= played + depth`.
    queued: AtomicU64,
    played: AtomicU64,
    stop: AtomicBool,
}
// SAFETY: `Sync` lets `&Ring` reach the writer and the completion thread.
// Every field but `headers` and `data` is atomic or immutable (TYPE FACT).
// The two `UnsafeCell` regions are accessed only under the ring protocol
// (INVARIANT, above): a slot's bytes and non-flag header fields are written
// only by the single `&mut WaveOut` writer while neither the device (clause
// 1 and the FFI lemma) nor the completion thread (which reads only flags)
// uses them, and `dwFlags` is accessed from Rust only atomically, except
// for the API calls that hand the header to the device, which happen on
// the writer's thread while the completion thread provably reads another
// slot (see `WaveOut::write`). Hence no data race between Rust threads.
unsafe impl Sync for Ring {}
// SAFETY: `Ring` is `!Send` only because `WAVEHDR` holds raw pointers.
// They point into the ring's own `data` (field invariant), whose heap
// allocation does not move when the `Ring` value moves, so they stay valid
// on whichever thread owns the ring.
unsafe impl Send for Ring {}

impl Ring {
    /// A pointer to byte `start` of the ring with provenance over all of
    /// `data`, so a whole granule may be accessed through it.
    fn byte(&self, start: usize) -> *mut u8 {
        UnsafeCell::raw_get(self.data.as_ptr().wrapping_add(start))
    }
    /// Slot `slot`'s `dwFlags` as an atomic. Panics if `slot >= depth`.
    fn flags(&self, slot: usize) -> &AtomicU32 {
        let header = self.headers[slot].0.get();
        // SAFETY:
        // Operation: `AtomicU32::from_ptr` on `&raw mut (*header).dwFlags`
        // (a place projection through a raw pointer; no reference to the
        // packed field is created).
        // Contract: the pointer is aligned for `AtomicU32`, valid for reads
        // and writes for the returned lifetime, and not accessed
        // non-atomically or with another size concurrently without
        // synchronization during it.
        // - Alignment: the compile-time assertion on `Header` (TYPE FACT).
        // - Validity: `headers[slot]` was bounds-checked by indexing, and the
        //   returned lifetime is that of `&self`, which keeps the boxed
        //   header alive; `UnsafeCell` makes it writable through `&self`.
        // - Access: ring protocol clause 3 and the FFI lemma (INVARIANT).
        unsafe { AtomicU32::from_ptr(&raw mut (*header).dwFlags) }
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
///
/// Soundness does not depend on `Drop` running: a forgotten `WaveOut` leaks
/// its `Arc<Ring>`, so every buffer the device may hold stays allocated.
pub struct WaveOut {
    device: HWAVEOUT,
    event: HANDLE,
    ring: Arc<Ring>,
    thread: Option<JoinHandle<()>>,
    failed: bool,
}
// SAFETY: `WaveOut` is `!Send` only because `HWAVEOUT` and `HANDLE` are
// raw pointers. DEPENDENCY LEMMA (Win32 docs): waveform-out handles and
// event handles are process-wide and may be used from any thread (only
// function callbacks restrict calls, and this module uses CALLBACK_EVENT).
// The other fields are `Send`: `Arc<Ring>` (Ring is Send + Sync, above),
// `JoinHandle` and `bool`. Moving the value moves no buffer the device
// holds; those live in the ring's heap allocation.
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
            // SAFETY:
            // Operations: two field writes through `header`, then
            // `waveOutPrepareHeader(device, header, size)`.
            // - The writes: `header` comes from `UnsafeCell::get` on a live
            //   boxed header (aligned, valid for writes). No other thread
            //   exists yet and the device holds no buffer of this stream,
            //   so the access is exclusive (LOCAL FACT).
            // - `lpData`: `byte(slot * granule)` has provenance over all of
            //   `data`, and `slot * granule + granule <= data.len()` because
            //   `slot < depth` and `data.len() == granule * depth`. It stays
            //   valid while the device may use it: the ring is freed only
            //   after a successful `waveOutClose`, and is leaked otherwise.
            // - `granule as u32` is lossless: `granule <= MAX_GRANULE`.
            // - Prepare: `device` is open, `header` points to a WAVEHDR of
            //   `size_of::<WAVEHDR>()` bytes (Win32 contract).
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
                    // SAFETY: `WaitForSingleObject` needs an open handle.
                    // `Drop` joins this thread before it closes the event,
                    // and leaks the event when the device fails to close.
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
        // Facts for both blocks below (LOCAL FACT + INVARIANT): the check
        // above read `played` (Acquire, synchronizing with the completion
        // thread's Release store), so buffer `queued - depth`, this slot's
        // previous occupant, was counted played: the driver set its
        // `WHDR_DONE` and no longer uses its bytes or header (FFI lemma).
        // The completion thread reads only slot `p % depth` for some
        // `played_now <= p < queued` (it never sees `queued + 1` before the
        // store below), and `queued - p < depth`, so it never reads this
        // slot during this call. `&mut self` makes this the only writer.
        //
        // SAFETY: `copy_nonoverlapping(src, dst, n)` needs `src` valid for
        // reads of `n` bytes, `dst` valid for writes of `n` bytes, both
        // aligned for `u8` (always), and the regions not to overlap.
        // - `src`: `bytes` is a live `&[u8]` of length `n` (TYPE FACT).
        // - `dst`: `byte(start)` has provenance over all of `data`
        //   (UnsafeCell, so writable through `&Ring`), and
        //   `start + n = slot * granule + granule <= data.len()` because
        //   `n == granule` (checked above) and `slot < depth`.
        // - No overlap: `data` is private to the ring, so `bytes` (borrowed
        //   from the caller) cannot point into it.
        // - No race: nobody else uses this slot's bytes (facts above).
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ring.byte(start), bytes.len()) };
        // SAFETY: `waveOutWrite` needs an open device and a header of the
        // given size that is prepared and not queued. The device is open
        // (closed only in `Drop`); the header was prepared in `open` and is
        // never unprepared before `Drop` (field invariant); its previous
        // buffer was returned (facts above), so it is not queued. The API
        // writes `dwFlags` on this thread while no other Rust thread
        // accesses this slot's flags (facts above).
        let written = unsafe { waveOutWrite(self.device, header, size_of::<WAVEHDR>() as u32) };
        if written != MMSYSERR_NOERROR {
            self.failed = true;
            return Err(AudioError::Lost);
        }
        ring.queued.store(queued + 1, Ordering::Release);
        // A completion that raced the store above is counted on the next
        // event, and `SetEvent` makes sure there is one.
        // SAFETY: `SetEvent` needs an open event handle; it is closed only
        // at the end of `Drop`.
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
