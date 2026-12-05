use super::*;
use nw_memory::{Backend, Protection};

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn capture_is_bounded_transactional_and_preserves_canonical_identity() {
    let memory = Memory::with_backend(1 << 20, Backend::Model);
    let backing = memory.allocate(1 << 20).unwrap();
    let range = ByteRange::new(GuestVa(0x10000), 1 << 20).unwrap();
    let mapping = memory
        .map(range, backing, 0, Protection::ReadWrite)
        .unwrap();
    let mut provider = Provider::new(Scheduler::new(memory.clone(), 0, 8, 64 << 20).unwrap());
    let capture = provider.enable_capture().unwrap();
    let d = provider.open_display().unwrap();
    assert!(provider.enable_capture().is_err());
    let attrs = Attributes {
        width: 4,
        height: 1,
        pitch: 4,
        format: PixelFormat::Rgba8,
    };
    for (i, width) in [4, 64, 1024].into_iter().enumerate() {
        let attrs = Attributes {
            width,
            pitch: width,
            ..attrs
        };
        let bytes = vec![i as u8 + 1; width as usize * 4];
        memory
            .try_lease(mapping)
            .unwrap()
            .write(range.start(), &bytes)
            .unwrap();
        provider
            .register_buffer(d, i as u32, range.start(), attrs)
            .unwrap();
        let flip = provider.flip(d, i as u32, 0).unwrap();
        capture.inspect(|f| {
            let f = f.unwrap();
            assert_eq!(f.pixels, bytes);
            assert_eq!(f.version, Some((backing, flip.shown.unwrap().version)));
        });
    }
    let accepted = capture.status();
    let flips = provider.flip_status(d).unwrap();
    let lease = memory.try_lease(mapping).unwrap();
    assert!(provider.flip(d, 0, 0).is_err());
    assert_eq!(capture.status(), accepted);
    assert_eq!(provider.flip_status(d).unwrap(), flips);
    drop(lease);
    assert!(
        provider
            .register_buffer(
                d,
                3,
                range.start(),
                Attributes {
                    format: PixelFormat::Rgba16f,
                    ..attrs
                }
            )
            .is_err()
    );
    assert!(
        provider
            .register_buffer(
                d,
                3,
                range.start(),
                Attributes {
                    width: 8192,
                    height: 8192,
                    pitch: 8192,
                    ..attrs
                }
            )
            .is_err()
    );
    assert!(provider.attributes(d, 3).is_err());
    assert!(provider.scheduler().validation_messages().is_empty());
    provider.finish().unwrap();
    assert_eq!(capture.status().cleanup, Some(true));
    assert_eq!(provider.flip(d, 0, 0), Err(Error::Shutdown));
}

#[test]
#[ignore = "requires Vulkan and synchronization validation; quarantine until exit"]
fn capture_reports_failed_finish_and_drop_does_not_erase_it() {
    use crate::gpu::{FAULT, Fault};
    let memory = Memory::with_backend(4096, Backend::Model);
    let mut provider = Provider::new(Scheduler::new(memory, 0, 8, 64 << 20).unwrap());
    let capture = provider.enable_capture().unwrap();
    FAULT.set(Some(Fault::Counter(1)));
    assert!(provider.finish().is_err());
    FAULT.set(None);
    assert_eq!(capture.status().cleanup, Some(false));
    drop(provider);
    assert_eq!(capture.status().cleanup, Some(false));
}
