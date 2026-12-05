use super::*;
use crate::screen::WindowScreen;
use nw_memory::{Backend, Protection};
use std::time::{Duration, Instant};

const BASE: u64 = 0x10000;

fn rig() -> (Provider, Memory, Mapping, PresentationObserver, Attributes) {
    let mut screen = WindowScreen::new(0, (320, 240), true).unwrap();
    let (width, height) = screen.surface_extent().unwrap();
    let attrs = Attributes {
        width,
        height,
        pitch: width,
        format: PixelFormat::Rgba8,
    };
    let memory = Memory::with_backend(8 << 20, Backend::Model);
    let backing = memory.allocate(8 << 20).unwrap();
    let mapping = memory
        .map(
            ByteRange::new(GuestVa(BASE), 8 << 20).unwrap(),
            backing,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    let mut provider = Provider::new(Scheduler::new(memory.clone(), 0, 8, 64 << 20).unwrap());
    let observer = provider.enable_presentation(screen).unwrap();
    assert!(provider.enable_capture().is_err());
    let display = provider.open_display().unwrap();
    assert_eq!(display, 1);
    assert_eq!(provider.open_display(), Err(Error::Capacity));
    provider
        .register_buffer(display, 0, GuestVa(BASE), attrs)
        .unwrap();
    (provider, memory, mapping, observer, attrs)
}

fn drain(provider: &mut Provider, observer: &PresentationObserver, expected: u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while observer.status().presented + observer.status().hidden < expected {
        provider.poll_presentation().unwrap();
        assert!(Instant::now() < deadline, "presentation did not retire");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
#[ignore = "requires visible Windows desktop, Vulkan and synchronization validation"]
fn presentation_orders_direct_and_built_flips_preserves_pixels_and_bounds_queue() {
    let (mut p, memory, mapping, observer, attrs) = rig();
    let bytes = attrs.bytes().unwrap() as usize;
    let colors = [0xff332211u32, 0xff665544, 0xff998877, 0xffccbbaa];
    for (i, color) in colors.into_iter().enumerate() {
        if i % 2 == 0 {
            memory
                .try_lease(mapping)
                .unwrap()
                .write(GuestVa(BASE), &color.to_le_bytes().repeat(bytes / 4))
                .unwrap();
            p.flip(1, 0, i as u64).unwrap();
        } else {
            let mut commands = nw_gpu::authoring::fill(BASE, color, bytes as u32);
            commands.extend(
                nw_gpu::builder::Flip {
                    display: 1,
                    index: 0,
                    mode: 0,
                    argument: i as u64,
                }
                .encode(),
            );
            let at = GuestVa(BASE + (4 << 20));
            let raw: Vec<u8> = commands.iter().flat_map(|w| w.to_le_bytes()).collect();
            memory.try_lease(mapping).unwrap().write(at, &raw).unwrap();
            p.submit(Queue::Graphics, at, commands.len() as u32)
                .unwrap();
        }
    }
    assert_eq!(observer.status().queued, 4);
    assert_eq!(observer.status().presented, 0);
    let accepted = p.flip_status(1).unwrap();
    assert_eq!(
        p.blank(1, 99),
        Err(Error::Presentation(crate::display::Error::QueueFull))
    );
    assert_eq!(p.flip_status(1).unwrap(), accepted);
    memory
        .try_lease(mapping)
        .unwrap()
        .write(GuestVa(BASE), &vec![0; bytes])
        .unwrap();
    drain(&mut p, &observer, 4);
    let screen = p.presentation.as_mut().unwrap().display.screen_mut();
    let captures = screen.take_captures();
    assert_eq!(captures.len(), 4);
    for (i, capture) in captures.iter().enumerate() {
        assert_eq!(capture.id.0, i as u64 + 1);
        let [r, g, b, a] = colors[i].to_le_bytes();
        let expected = match capture.format {
            crate::display::PixelFormat::Rgba8Srgb => [r, g, b, a],
            crate::display::PixelFormat::Bgra8Srgb => [b, g, r, a],
        };
        assert!(
            capture
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == expected)
        );
    }
    screen.minimize_window().unwrap();
    p.blank(1, 100).unwrap();
    drain(&mut p, &observer, 5);
    assert_eq!(observer.status().hidden, 1);
    p.presentation
        .as_mut()
        .unwrap()
        .display
        .screen_mut()
        .restore_window()
        .unwrap();
    p.blank(1, 101).unwrap();
    p.finish().unwrap();
    assert_eq!(observer.status().presented, 5);
    assert_eq!(observer.status().cleanup, Some(true));
    assert!(p.scheduler().validation_messages().is_empty());
    assert!(
        p.presentation
            .as_ref()
            .unwrap()
            .display
            .screen()
            .messages()
            .is_empty()
    );
}

#[test]
#[ignore = "requires visible Windows desktop, Vulkan and synchronization validation"]
fn presentation_close_keeps_pending_frames_alive_until_orderly_finish() {
    for _ in 0..3 {
        let (mut p, _, _, observer, _) = rig();
        assert_eq!(p.poll_presentation(), Ok(Some(false)));
        p.blank(1, 0).unwrap();
        p.presentation
            .as_ref()
            .unwrap()
            .display
            .screen()
            .request_close();
        assert_eq!(p.poll_presentation(), Ok(Some(true)));
        assert!(
            p.presentation
                .as_ref()
                .unwrap()
                .display
                .screen()
                .close_requested()
                .unwrap()
        );
        p.finish().unwrap();
        assert_eq!(observer.status().presented, 1);
        assert_eq!(observer.status().cleanup, Some(true));
        assert_eq!(p.poll_presentation(), Ok(None));
    }
}

#[test]
#[ignore = "requires visible desktop and Vulkan; unknown completion quarantines until exit"]
fn presentation_unknown_finish_is_sticky_and_never_reported_as_retired() {
    use crate::gpu::{Call, FAULT, Fault};
    let (mut p, _, _, observer, _) = rig();
    p.blank(1, 0).unwrap();
    p.poll_presentation().unwrap();
    assert_eq!(observer.status().presented, 0);
    FAULT.set(Some(Fault::Call(
        Call::PresentWait,
        ash::vk::Result::TIMEOUT,
    )));
    let result = p.finish();
    FAULT.set(None);
    assert!(result.is_err());
    assert_eq!(observer.status().cleanup, Some(false));
    assert_eq!(observer.status().presented, 0);
    assert_eq!(p.finish(), result);
    drop(p);
    assert_eq!(observer.status().cleanup, Some(false));
}
