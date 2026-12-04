//! Hardware tests: guest work runs on the scheduler's device, its published
//! canonical bytes are presented in a real window on a second device, and
//! every presented swapchain image is read back.

use std::time::{Duration, Instant};

use ash::vk;
use nw_memory::{ByteRange, GuestVa, Memory, Protection};

use super::swapchain::fit;
use super::*;
use crate::display::{
    Attributes, Display, Error as DisplayError, FlipRequest, FlipSource, FlipStatus, PixelFormat,
    Tiling,
};
use crate::gpu::{FAULT, Fault, LEAKED};
use crate::schedule::{Binding, Operation, Scheduler, Status, Token};

const BASE: u64 = 0x100_0000;
const SIZE: (i32, i32) = (320, 240);

struct Rig {
    memory: Memory,
    scheduler: Scheduler,
    display: Display<WindowScreen>,
    mapping: nw_memory::Mapping,
    attributes: Attributes,
}

/// Two adjacent buffers of the window's current size in one backing.
fn rig(format: PixelFormat) -> Rig {
    pitched_rig(format, 0)
}

/// As [`rig`], with `padding` extra pixels at the end of every row.
fn pitched_rig(format: PixelFormat, padding: u32) -> Rig {
    rig_with(format, padding, true)
}

fn rig_with(format: PixelFormat, padding: u32, readback: bool) -> Rig {
    let memory = Memory::new(64 << 20);
    let mut screen = WindowScreen::new(0, SIZE, readback).unwrap();
    let (width, height) = screen.surface_extent().unwrap();
    assert!(width > 0 && height > 0, "the window must be visible");
    let attributes = Attributes {
        format,
        tiling: Tiling::Linear,
        width,
        height,
        pitch: width + padding,
    };
    let bytes = attributes.bytes().unwrap() as u64;
    let id = memory.allocate(2 * bytes as usize).unwrap();
    let mapping = memory
        .map(
            ByteRange::new(GuestVa(BASE), 2 * bytes).unwrap(),
            id,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let mut scheduler = Scheduler::new(memory.clone(), 0, 4, 64 << 20).unwrap();
    let mut display = Display::new(memory.clone(), screen);
    scheduler.set_observer(Some(display.observer()));
    scheduler.set_cancellation_observer(Some(display.cancellation_observer()));
    display
        .register_buffers(0, &[GuestVa(BASE), GuestVa(BASE + bytes)], attributes)
        .unwrap();
    Rig {
        memory,
        scheduler,
        display,
        mapping,
        attributes,
    }
}

impl Rig {
    fn bytes(&self) -> u64 {
        self.attributes.bytes().unwrap() as u64
    }
    fn fill(&mut self, index: u64, value: u32) -> Token {
        let bytes = self.bytes();
        let binding = Binding {
            mapping: self.mapping,
            range: ByteRange::new(GuestVa(BASE + index * bytes), bytes).unwrap(),
            write: true,
        };
        self.scheduler
            .submit(&[binding], &[Operation::Fill { target: 0, value }])
            .unwrap()
    }
    fn flip(&mut self, index: usize, source: FlipSource, argument: i64) {
        let request = FlipRequest {
            index: Some(index),
            source,
            argument,
        };
        self.display.submit_flip(request, &self.scheduler).unwrap();
    }
    fn step(&mut self) -> Result<FlipStatus, DisplayError> {
        self.scheduler.poll().map_err(DisplayError::Producer)?;
        let status = self.display.pump(&self.scheduler);
        std::thread::sleep(Duration::from_millis(1));
        status
    }
    /// Drives both until `done` holds.
    fn until(&mut self, mut done: impl FnMut(&Self, FlipStatus) -> bool) -> FlipStatus {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let status = self.step().unwrap();
            if done(self, status) {
                return status;
            }
            assert!(Instant::now() < deadline, "timed out: {status:?}");
        }
    }
    fn finish(mut self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match self.display.finish(&self.scheduler) {
                Ok(()) => break,
                Err(DisplayError::Timeout) => {
                    self.step().unwrap();
                }
                Err(e) => panic!("{e:?}"),
            }
            assert!(Instant::now() < deadline);
        }
        self.scheduler.finish().unwrap();
        assert!(self.scheduler.validation_messages().is_empty());
        let messages = self.display.screen().messages();
        assert!(messages.is_empty(), "{messages:#?}");
    }
}

/// The bytes every pixel of a fill with `value` has in a swapchain of `format`.
fn pixel(value: u32, frame: PixelFormat, swapchain: PixelFormat) -> [u8; 4] {
    let [a, b, c, d] = value.to_le_bytes();
    if frame == swapchain {
        [a, b, c, d]
    } else {
        // Red and blue swap places between the two byte orders.
        [c, b, a, d]
    }
}

fn color(frame: u32) -> u32 {
    // Distinct in every byte and from black; alpha stays opaque.
    let red = (0x10 + 0x13 * frame) & 0xff;
    let green = 0xe0u32.wrapping_sub(0x11 * frame) & 0xff;
    let blue = (0x40 + 0x07 * frame) & 0xff;
    0xff00_0000 | red << 16 | green << 8 | blue
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop"]
fn changing_buffers_present_exact_published_versions() {
    let mut rig = rig(PixelFormat::Bgra8Srgb);
    let frames = 8u32;
    let mut expected = Vec::new();
    let mut retained = Vec::new();
    for frame in 0..frames {
        let index = (frame % 2) as usize;
        rig.until(|rig, _| !rig.display.in_use(index));
        let value = color(frame);
        let token = rig.fill(index as u64, value);
        rig.flip(index, FlipSource::After(token), i64::from(frame));
        // Wait until the frame was captured, then overwrite the buffer: the
        // queued frame must still show the published version.
        rig.until(|rig, _| rig.scheduler.status(token) == Ok(Status::CpuVisible));
        let junk = vec![0x5a; rig.bytes() as usize];
        let bytes = rig.bytes();
        rig.memory
            .write_exact(GuestVa(BASE + index as u64 * bytes), &junk)
            .unwrap();
        expected.push(value);
        // Per-frame objects are freed when their slot retires: once both
        // slots have staging, idle screens hold the same objects.
        rig.until(|_, status| status.pending == 0);
        retained.push(rig.display.screen().retained_objects());
    }
    assert!(
        retained[1..].iter().all(|&n| n == retained[1]),
        "objects grow per frame: {retained:?}"
    );
    let status = rig.until(|_, status| status.pending == 0);
    assert_eq!(
        (status.completed, status.presented, status.argument),
        (u64::from(frames), u64::from(frames), i64::from(frames - 1))
    );
    let events = rig.display.take_events();
    let arguments: Vec<_> = events.iter().map(|e| e.argument).collect();
    assert_eq!(arguments, (0..i64::from(frames)).collect::<Vec<_>>());
    let versions: Vec<_> = events.iter().map(|e| e.version.unwrap().1).collect();
    assert!(versions.windows(2).all(|w| w[0] < w[1]), "{versions:?}");
    let captures = rig.display.screen_mut().take_captures();
    assert_eq!(captures.len(), frames as usize);
    let (width, height) = (rig.attributes.width, rig.attributes.height);
    for ((capture, event), value) in captures.iter().zip(&events).zip(&expected) {
        assert_eq!(capture.id, event.id);
        assert_eq!(capture.extent, (width, height));
        let want = pixel(*value, PixelFormat::Bgra8Srgb, capture.format);
        assert!(
            capture.pixels.as_chunks::<4>().0.iter().all(|p| *p == want),
            "flip {:?} did not show {value:#x}",
            capture.id
        );
    }
    let stats = rig.display.screen().stats();
    assert_eq!(stats.direct + stats.scaled, u64::from(frames));
    rig.finish();
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop"]
fn queued_flips_complete_in_order_and_keep_buffers_in_use() {
    let mut rig = rig(PixelFormat::Bgra8Srgb);
    let first = rig.fill(0, color(1));
    rig.flip(0, FlipSource::After(first), 10);
    // While the fill owns the backing, a flip of current bytes is refused,
    // not guessed, and changes nothing.
    let refused = rig.display.submit_flip(
        FlipRequest {
            index: Some(1),
            source: FlipSource::Current,
            argument: 99,
        },
        &rig.scheduler,
    );
    assert_eq!(refused, Err(DisplayError::Memory(nw_memory::Error::Busy)));
    assert_eq!(rig.display.status().submitted, 1);
    // The scheduler admits one writer of a backing at a time.
    rig.until(|rig, _| rig.scheduler.status(first) == Ok(Status::CpuVisible));
    let second = rig.fill(1, color(2));
    rig.flip(1, FlipSource::After(second), 11);
    rig.until(|rig, _| rig.scheduler.status(second) == Ok(Status::CpuVisible));
    // Later flips of the current bytes show the versions already published.
    rig.flip(0, FlipSource::Current, 12);
    rig.flip(1, FlipSource::Current, 13);
    assert!(rig.display.in_use(0) && rig.display.in_use(1));
    let status = rig.until(|_, status| {
        assert!(status.completed <= status.submitted);
        status.pending == 0
    });
    let seen = rig.display.take_events();
    assert_eq!(status.completed, 4);
    let arguments: Vec<_> = seen.iter().map(|e| e.argument).collect();
    assert_eq!(arguments, [10, 11, 12, 13]);
    // Slot 1 is on screen; slot 0 was released by the later flip.
    assert!(!rig.display.in_use(0) && rig.display.in_use(1));
    let captures = rig.display.screen_mut().take_captures();
    let values = [color(1), color(2), color(1), color(2)];
    assert_eq!(captures.len(), values.len());
    for (capture, value) in captures.iter().zip(values) {
        let want = pixel(value, PixelFormat::Bgra8Srgb, capture.format);
        assert!(capture.pixels.as_chunks::<4>().0.iter().all(|p| *p == want));
    }
    rig.finish();
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop"]
fn pitched_rows_never_show_their_padding() {
    let padding = 24;
    let mut rig = pitched_rig(PixelFormat::Bgra8Srgb, padding);
    let token = rig.fill(0, color(1));
    rig.until(|rig, _| rig.scheduler.status(token) == Ok(Status::CpuVisible));
    let Attributes {
        width,
        height,
        pitch,
        ..
    } = rig.attributes;
    let junk = vec![0x77; padding as usize * 4];
    for row in 0..u64::from(height) {
        let address = BASE + (row * u64::from(pitch) + u64::from(width)) * 4;
        rig.memory.write_exact(GuestVa(address), &junk).unwrap();
    }
    rig.flip(0, FlipSource::Current, 1);
    rig.until(|_, status| status.pending == 0);
    let captures = rig.display.screen_mut().take_captures();
    assert_eq!(captures[0].extent, (width, height));
    let want = pixel(color(1), PixelFormat::Bgra8Srgb, captures[0].format);
    assert!(
        captures[0]
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == want)
    );
    assert_eq!(rig.display.screen().stats().direct, 1);
    rig.finish();
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop"]
fn presentation_without_readback_is_valid() {
    // The production path: validation is the only check of its layouts and
    // synchronization, as nothing is read back.
    let mut rig = rig_with(PixelFormat::Bgra8Srgb, 0, false);
    let mut last = None;
    for frame in 0..4u32 {
        let index = (frame % 2) as usize;
        // One writer of the backing at a time, into a free buffer.
        rig.until(|rig, _| {
            !rig.display.in_use(index)
                && last.is_none_or(|t| rig.scheduler.status(t) == Ok(Status::CpuVisible))
        });
        let token = rig.fill(index as u64, color(frame));
        last = Some(token);
        rig.flip(index, FlipSource::After(token), i64::from(frame));
        if frame == 1 {
            rig.display.screen_mut().resize_window((400, 280)).unwrap();
        }
    }
    rig.display
        .submit_flip(
            FlipRequest {
                index: None,
                source: FlipSource::Current,
                argument: 9,
            },
            &rig.scheduler,
        )
        .unwrap();
    let status = rig.until(|_, status| status.pending == 0);
    assert_eq!(status.completed, 5);
    let stats = rig.display.screen().stats();
    assert!(
        stats.direct >= 1 && stats.scaled >= 1 && stats.blank == 1,
        "{stats:?}"
    );
    assert!(rig.display.screen_mut().take_captures().is_empty());
    rig.finish();
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop"]
fn resizing_with_a_presentation_pending_keeps_the_old_swapchain() {
    let mut rig = rig(PixelFormat::Bgra8Srgb);
    let token = rig.fill(0, color(1));
    rig.flip(0, FlipSource::After(token), 1);
    // Shown, but its presentation has not been seen to retire yet.
    rig.until(|rig, _| rig.display.screen().stats().presented == 1);
    rig.display.screen_mut().resize_window((480, 300)).unwrap();
    rig.flip(0, FlipSource::Current, 2);
    rig.flip(0, FlipSource::Current, 3);
    let status = rig.until(|_, status| status.pending == 0);
    assert_eq!(status.completed, 3);
    assert!(rig.display.screen().stats().recreated >= 1);
    let captures = rig.display.screen_mut().take_captures();
    let want = pixel(color(1), PixelFormat::Bgra8Srgb, captures[2].format);
    let (w, h) = captures[2].extent;
    assert_eq!(at(&captures[2], w / 2, h / 2), want);
    rig.finish();
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop"]
fn replacing_the_swapchain_waits_for_busy_slots() {
    // Drives the screen directly, so the first slot is certainly still busy
    // when the resize replaces the swapchain.
    let mut screen = WindowScreen::new(0, SIZE, true).unwrap();
    let (width, height) = screen.surface_extent().unwrap();
    let attributes = Attributes {
        format: PixelFormat::Bgra8Srgb,
        tiling: Tiling::Linear,
        width,
        height,
        pitch: width,
    };
    let frame = |value: u32| crate::display::Frame {
        attributes: Some(attributes),
        pixels: value.to_le_bytes().repeat((width * height) as usize),
        version: None,
    };
    let first = crate::display::FlipId(1);
    assert_eq!(show(&mut screen, first, &frame(color(1))), Shown::Presented);
    screen.resize_window((480, 300)).unwrap();
    let second = crate::display::FlipId(2);
    assert_eq!(
        show(&mut screen, second, &frame(color(2))),
        Shown::Presented
    );
    assert_eq!(screen.stats().recreated, 1);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut done = Vec::new();
    while done.len() < 2 {
        screen.retire(&mut done).unwrap();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(done, [first, second]);
    let captures = screen.take_captures();
    let want = pixel(color(2), PixelFormat::Bgra8Srgb, captures[1].format);
    let (w, h) = captures[1].extent;
    assert_eq!(at(&captures[1], w / 2, h / 2), want);
    screen.finish().unwrap();
    // Safe post-close calls refuse with InvalidState instead of touching the
    // destroyed surface or dropped window.
    assert_eq!(screen.surface_extent(), Err(Error::InvalidState));
    assert_eq!(screen.resize_window((400, 300)), Err(Error::InvalidState));
    assert_eq!(screen.minimize_window(), Err(Error::InvalidState));
    assert_eq!(screen.restore_window(), Err(Error::InvalidState));
    assert_eq!(screen.ready(), Err(Error::InvalidState));
    assert_eq!(screen.show(first, &frame(0)), Err(Error::InvalidState));
    assert_eq!(screen.retire(&mut done), Err(Error::InvalidState));
    assert_eq!(screen.finish(), Ok(()));
    assert!(screen.messages().is_empty(), "{:#?}", screen.messages());
}

/// The title of the screen's window.
fn title(screen: &WindowScreen) -> String {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowTextW;
    let mut text = [0u16; 64];
    // SAFETY: a live window of this thread and a buffer of the given length.
    let len = unsafe { GetWindowTextW(screen.window.hwnd, text.as_mut_ptr(), text.len() as i32) };
    String::from_utf16(&text[..len.max(0) as usize]).unwrap()
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop"]
fn validation_is_an_explicit_reported_choice() {
    let mut screen = WindowScreen::with_validation(0, SIZE, true, Validation::Disabled).unwrap();
    assert_eq!(screen.validation(), Validation::Disabled);
    assert_eq!(title(&screen), "Neonwake");
    let (width, height) = screen.surface_extent().unwrap();
    let attributes = Attributes {
        format: PixelFormat::Bgra8Srgb,
        tiling: Tiling::Linear,
        width,
        height,
        pitch: width,
    };
    let frame = crate::display::Frame {
        attributes: Some(attributes),
        pixels: color(3).to_le_bytes().repeat((width * height) as usize),
        version: None,
    };
    let id = crate::display::FlipId(1);
    assert_eq!(show(&mut screen, id, &frame), Shown::Presented);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut done = Vec::new();
    while done.is_empty() {
        screen.retire(&mut done).unwrap();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let captures = screen.take_captures();
    let want = pixel(color(3), PixelFormat::Bgra8Srgb, captures[0].format);
    let (w, h) = captures[0].extent;
    assert_eq!(at(&captures[0], w / 2, h / 2), want);
    screen.finish().unwrap();
    assert_eq!(screen.validation(), Validation::Disabled);
    assert!(screen.messages().is_empty());
    let mut screen = WindowScreen::new(0, SIZE, false).unwrap();
    assert_eq!(screen.validation(), Validation::Enabled);
    screen.finish().unwrap();
    assert_eq!(screen.validation(), Validation::Enabled);
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop"]
fn a_failed_finish_is_reported_again() {
    let mut screen = WindowScreen::new(0, SIZE, false).unwrap();
    let error = Error::from(vk::Result::ERROR_OUT_OF_HOST_MEMORY);
    FAULT.set(Some(Fault::Call(
        crate::gpu::Call::Finish,
        vk::Result::ERROR_OUT_OF_HOST_MEMORY,
    )));
    assert_eq!(screen.finish(), Err(error));
    assert_eq!(FAULT.get(), None);
    assert_eq!(screen.finish(), Err(error));
    assert!(screen.messages().is_empty(), "{:#?}", screen.messages());
}

/// Offers `frame` until the screen takes it.
fn show(
    screen: &mut WindowScreen,
    id: crate::display::FlipId,
    frame: &crate::display::Frame,
) -> Shown {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(shown) = screen.show(id, frame).unwrap() {
            return shown;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Bytes of the pixel at `(x, y)` of a capture.
fn at(capture: &Capture, x: u32, y: u32) -> [u8; 4] {
    let offset = ((y * capture.extent.0 + x) * 4) as usize;
    capture.pixels[offset..offset + 4].try_into().unwrap()
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop"]
fn resize_minimize_and_format_changes_never_show_stale_frames() {
    let mut rig = rig(PixelFormat::Bgra8Srgb);
    let mut argument = 0;
    let mut present = |rig: &mut Rig, index: usize, value: u32| {
        let token = rig.fill(index as u64, value);
        argument += 1;
        rig.flip(index, FlipSource::After(token), argument);
        rig.until(|_, status| status.pending == 0);
    };
    present(&mut rig, 0, color(1));
    rig.display.screen_mut().resize_window((480, 300)).unwrap();
    present(&mut rig, 1, color(2));
    let stats = rig.display.screen().stats();
    assert!(stats.recreated >= 1 && stats.scaled >= 1, "{stats:?}");
    let captures = rig.display.screen_mut().take_captures();
    assert_eq!(captures.len(), 2);
    let scaled = &captures[1];
    assert_ne!(scaled.extent, captures[0].extent);
    let (w, h) = scaled.extent;
    let want = pixel(color(2), PixelFormat::Bgra8Srgb, scaled.format);
    assert_eq!(at(scaled, w / 2, h / 2), want, "center shows the new frame");
    // Every pixel is the new frame or the black border: never the old one.
    let black = [0, 0, 0, 255];
    let old = pixel(color(1), PixelFormat::Bgra8Srgb, scaled.format);
    assert!(scaled.pixels.as_chunks::<4>().0.iter().all(|p| *p != old));
    assert!(
        scaled
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == want || *p == black),
        "scaling a solid frame keeps its color"
    );

    // Minimized: flips complete without presenting anything.
    rig.display.screen_mut().minimize_window().unwrap();
    let before = rig.display.status();
    let token = rig.fill(0, color(3));
    rig.flip(0, FlipSource::After(token), 100);
    let status = rig.until(|_, status| status.pending == 0);
    assert_eq!(status.hidden, before.hidden + 1);
    assert_eq!(status.presented, before.presented);
    assert!(rig.display.screen_mut().take_captures().is_empty());

    // Restored: the next flip shows its own version, not the hidden one.
    rig.display.screen_mut().restore_window().unwrap();
    present(&mut rig, 1, color(4));
    let captures = rig.display.screen_mut().take_captures();
    assert_eq!(captures.len(), 1);
    let (w, h) = captures[0].extent;
    let want = pixel(color(4), PixelFormat::Bgra8Srgb, captures[0].format);
    assert_eq!(at(&captures[0], w / 2, h / 2), want);

    // Changing the byte order converts through the blit; the swapchain only
    // follows a longer run of frames. Either way the colors stay right.
    let mut attributes = rig.attributes;
    attributes.format = PixelFormat::Rgba8Srgb;
    rig.display.change_attributes(0, attributes).unwrap();
    present(&mut rig, 0, color(5));
    let captures = rig.display.screen_mut().take_captures();
    let (w, h) = captures[0].extent;
    let want = pixel(color(5), PixelFormat::Rgba8Srgb, captures[0].format);
    assert_eq!(at(&captures[0], w / 2, h / 2), want);
    // A blank flip shows black and leaves no buffer on screen.
    rig.display
        .submit_flip(
            FlipRequest {
                index: None,
                source: FlipSource::Current,
                argument: 200,
            },
            &rig.scheduler,
        )
        .unwrap();
    let status = rig.until(|_, status| status.pending == 0);
    assert_eq!((status.current, status.argument), (None, 200));
    let blank = rig.display.screen_mut().take_captures();
    assert!(
        blank[0]
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [0, 0, 0, 255])
    );
    eprintln!(
        "screen stats: {:?}; last swapchain order {:?}",
        rig.display.screen().stats(),
        captures[0].format
    );
    rig.finish();
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop; process exit releases quarantined window"]
fn present_retirement_failure_quarantines_without_completion() {
    LEAKED.set(false);
    let mut rig = rig(PixelFormat::Bgra8Srgb);
    let token = rig.fill(0, color(1));
    rig.flip(0, FlipSource::After(token), 1);
    rig.until(|rig, _| rig.display.screen().stats().presented == 1);
    FAULT.set(Some(Fault::Call(Call::PresentWait, vk::Result::TIMEOUT)));
    let deadline = Instant::now() + Duration::from_secs(20);
    let error = loop {
        match rig.step() {
            Err(e) => break e,
            Ok(status) => assert_eq!(status.completed, 0, "retired despite the fault"),
        }
        assert!(Instant::now() < deadline);
    };
    assert_eq!(
        error,
        DisplayError::Screen(Error::Vulkan(vk::Result::TIMEOUT))
    );
    assert_eq!(FAULT.get(), None);
    assert_eq!(rig.display.status().completed, 0);
    assert!(rig.display.screen().messages().is_empty());
    assert_eq!(
        rig.display.finish(&rig.scheduler),
        Err(DisplayError::Screen(Error::Vulkan(vk::Result::TIMEOUT)))
    );
    rig.scheduler.finish().unwrap();
    drop(rig);
    assert!(
        LEAKED.get(),
        "unknown presentation completion retains resources"
    );
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop; process exit releases quarantined window"]
fn unknown_submission_outcome_quarantines_without_completion() {
    LEAKED.set(false);
    let mut rig = rig(PixelFormat::Bgra8Srgb);
    let token = rig.fill(0, color(1));
    rig.flip(0, FlipSource::After(token), 1);
    rig.until(|_, status| status.pending == 0);
    // The scheduler shares this thread's fault, so inject it only when the
    // screen's submission is the next one: a flip of the current bytes.
    FAULT.set(Some(Fault::Call(
        Call::Submitted,
        vk::Result::ERROR_DEVICE_LOST,
    )));
    rig.flip(0, FlipSource::Current, 2);
    let deadline = Instant::now() + Duration::from_secs(20);
    let error = loop {
        match rig.step() {
            Err(e) => break e,
            Ok(status) => assert_eq!(status.completed, 1),
        }
        assert!(Instant::now() < deadline);
    };
    assert!(matches!(error, DisplayError::Screen(_)), "{error:?}");
    assert_eq!(rig.display.status().completed, 1);
    assert!(rig.display.screen().messages().is_empty());
    rig.scheduler.finish().unwrap();
    drop(rig);
    assert!(LEAKED.get());
}

#[test]
fn fit_keeps_the_aspect_ratio_inside_the_extent() {
    let e = |width, height| vk::Extent2D { width, height };
    let corners = |r: [vk::Offset3D; 2]| (r[0].x, r[0].y, r[1].x, r[1].y);
    assert_eq!(corners(fit(e(100, 50), e(200, 100))), (0, 0, 200, 100));
    assert_eq!(corners(fit(e(100, 50), e(200, 200))), (0, 50, 200, 150));
    assert_eq!(corners(fit(e(50, 100), e(200, 100))), (75, 0, 125, 100));
    assert_eq!(corners(fit(e(8192, 1), e(10, 10))), (0, 4, 10, 5));
    assert_eq!(corners(fit(e(1, 8192), e(10, 10))), (4, 0, 5, 10));
    for r in [fit(e(3, 7), e(11, 5)), fit(e(640, 360), e(301, 199))] {
        assert!(r[0].x >= 0 && r[0].y >= 0 && r[1].x > r[0].x && r[1].y > r[0].y);
        assert_eq!(r[1].z, 1);
    }
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop"]
fn alternating_formats_and_sizes_keep_the_swapchain_and_resources_bounded() {
    let mut rig = rig(PixelFormat::Bgra8Srgb);
    // A second group: the other byte order at a quarter of the area.
    let small = Attributes {
        format: PixelFormat::Rgba8Srgb,
        width: rig.attributes.width / 2,
        height: rig.attributes.height / 2,
        pitch: rig.attributes.width / 2,
        ..rig.attributes
    };
    let other = 0x400_0000;
    let bytes = small.bytes().unwrap();
    let id = rig.memory.allocate(2 * bytes).unwrap();
    rig.memory
        .map(
            ByteRange::new(GuestVa(other), 2 * bytes as u64).unwrap(),
            id,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    rig.display
        .register_buffers(2, &[GuestVa(other), GuestVa(other + bytes as u64)], small)
        .unwrap();
    let full = rig.bytes() as usize;
    let mut retained = Vec::new();
    let mut expected = Vec::new();
    // Small frames alternate between slots 2 and 3, as the slot on screen
    // stays in use until a later flip replaces it.
    let mut small_count = 0usize;
    // Captures are bounded, so they are checked after each run of frames.
    let check = |rig: &mut Rig, expected: &mut Vec<(u32, PixelFormat)>| {
        let captures = rig.display.screen_mut().take_captures();
        assert_eq!(captures.len(), expected.len());
        for (capture, (value, format)) in captures.iter().zip(expected.drain(..)) {
            let (w, h) = capture.extent;
            let want = pixel(value, format, capture.format);
            assert_eq!(at(capture, w / 2, h / 2), want, "flip {:?}", capture.id);
        }
        captures.last().map(|c| c.format)
    };
    let mut flip = |rig: &mut Rig, frame: u32, small_frame: bool, expected: &mut Vec<_>| {
        let value = color(frame);
        let (index, address, len, format) = if small_frame {
            small_count += 1;
            let n = small_count % 2;
            let address = other + (n * bytes) as u64;
            (2 + n, address, bytes, PixelFormat::Rgba8Srgb)
        } else {
            (0, BASE, full, PixelFormat::Bgra8Srgb)
        };
        rig.until(|rig, _| !rig.display.in_use(index));
        rig.memory
            .write_exact(GuestVa(address), &value.to_le_bytes().repeat(len / 4))
            .unwrap();
        rig.flip(index, FlipSource::Current, i64::from(frame));
        rig.until(|_, status| status.pending == 0);
        expected.push((value, format));
        rig.display.screen().retained_objects()
    };
    for frame in 0..12 {
        retained.push(flip(&mut rig, frame, frame % 2 == 1, &mut expected));
    }
    check(&mut rig, &mut expected);
    let stats = rig.display.screen().stats();
    assert_eq!(
        stats.recreated, 0,
        "alternating formats replaced the swapchain: {stats:?}"
    );
    // A direct frame needs only a staging buffer, a scaled one also an image:
    // the count follows the frame kind and never grows.
    assert!(
        retained[2..].iter().all(|n| retained[..2].contains(n)),
        "objects grow with alternating frames: {retained:?}"
    );
    // A run of frames in the other byte order moves the swapchain to it,
    // when the surface supports it.
    for frame in 12..12 + FORMAT_SWITCH + 2 {
        flip(&mut rig, frame, true, &mut expected);
    }
    let stats = rig.display.screen().stats();
    assert!(stats.recreated <= 1, "{stats:?}");
    if check(&mut rig, &mut expected) == Some(PixelFormat::Rgba8Srgb) {
        assert_eq!(stats.recreated, 1);
    }
    eprintln!("alternating stats: {stats:?}");
    rig.finish();
}

/// A frame of the window's size and byte order, for direct screen tests.
fn window_frame(screen: &mut WindowScreen, value: u32) -> crate::display::Frame {
    let (width, height) = screen.surface_extent().unwrap();
    crate::display::Frame {
        attributes: Some(Attributes {
            format: PixelFormat::Bgra8Srgb,
            tiling: Tiling::Linear,
            width,
            height,
            pitch: width,
        }),
        pixels: color(value).to_le_bytes().repeat((width * height) as usize),
        version: None,
    }
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop"]
fn dropping_after_finished_presentations_releases_the_device() {
    for readback in [false, true] {
        dropping_after_finished_presentation(readback);
    }
}

fn dropping_after_finished_presentation(readback: bool) {
    LEAKED.set(false);
    let mut screen = WindowScreen::new(0, SIZE, readback).unwrap();
    let frame = window_frame(&mut screen, 4);
    let id = crate::display::FlipId(1);
    assert_eq!(show(&mut screen, id, &frame), Shown::Presented);
    // Wait for the work from outside the screen, without retiring it.
    let device = screen.gpu.device().clone();
    for slot in &screen.slots {
        if slot.busy.as_ref().is_some_and(|busy| busy.presenting) {
            // SAFETY: a live fence of this device, attached to the slot's
            // presentation; waiting does not change its state.
            unsafe { device.wait_for_fences(&[slot.fence], true, TIMEOUT_NS) }.unwrap();
        }
    }
    // SAFETY: the screen is not used during the wait.
    unsafe { device.device_wait_idle() }.unwrap();
    let messages = screen.messages.clone();
    drop(screen);
    assert!(messages.snapshot().is_empty(), "{:#?}", messages.snapshot());
    assert!(!LEAKED.get(), "finished work was quarantined");
}

#[test]
#[ignore = "needs a Vulkan 1.3 GPU, validation and a desktop"]
fn a_failed_image_query_replaces_the_swapchain_at_the_next_frame() {
    LEAKED.set(false);
    let mut screen = WindowScreen::new(0, SIZE, true).unwrap();
    let first = window_frame(&mut screen, 5);
    let id = crate::display::FlipId(1);
    assert_eq!(show(&mut screen, id, &first), Shown::Presented);
    // As a replacement made only for the byte order: the swapchain is not
    // stale, and its image query fails.
    let caps = screen.capabilities().unwrap();
    let format = screen.chain.as_ref().unwrap().format;
    assert!(!screen.stale);
    let error = vk::Result::ERROR_OUT_OF_HOST_MEMORY;
    FAULT.set(Some(Fault::Call(Call::SwapchainImages, error)));
    assert_eq!(screen.recreate(&caps, format), Err(Error::from(error)));
    assert_eq!(FAULT.get(), None);
    let recreated = screen.stats().recreated;
    let second = window_frame(&mut screen, 6);
    let id = crate::display::FlipId(2);
    assert_eq!(show(&mut screen, id, &second), Shown::Presented);
    assert_eq!(screen.stats().recreated, recreated + 1);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut done = Vec::new();
    while done.len() < 2 {
        screen.retire(&mut done).unwrap();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let captures = screen.take_captures();
    let last = captures.last().unwrap();
    assert_eq!(last.id, id);
    assert_eq!(
        at(last, 0, 0),
        pixel(color(6), PixelFormat::Bgra8Srgb, last.format)
    );
    screen.finish().unwrap();
    assert!(screen.messages().is_empty(), "{:#?}", screen.messages());
    drop(screen);
    assert!(!LEAKED.get());
}
