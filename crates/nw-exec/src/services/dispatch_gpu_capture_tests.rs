//! Guest dispatch into the configured capture path, including ordered DCB flips.
use super::*;

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn capture_receives_direct_and_built_flips_before_later_overwrites() {
    each_device(|m, mut provider| {
        let capture = provider.enable_capture().unwrap();
        let observed = capture.clone();
        let mut s = Session::with(&m, provider);
        let worker = s.spawn(move |g| {
            let d = g.open()?;
            assert_eq!(g.attribute(RGBA, 0)?, 0);
            assert_eq!(g.register(d, 0, &[FRAME])?, 0);
            assert_eq!(g.draw(&frame(FRAME, 0x11223344, 1))?, 0);
            assert_eq!(g.flip(d, 0, 7)?, 0);
            let first = observed.status();
            observed.inspect(|f| assert_eq!(f.unwrap().pixels, words(&expected_frame(0x11223344))));
            // Fill, built flip, then overwrite in one submission. Capture must
            // retain the middle publication, not copy the final buffer later.
            g.write(CB, &object(COMMANDS, COMMANDS, COMMANDS + 4096, 0));
            g.append(&fill(FRAME, 0xaabbccdd, FRAME_BYTES as u32));
            assert!(g.set_flip(d, 0, 0, 9)? > 0);
            g.append(&fill(FRAME, 0x55667788, FRAME_BYTES as u32));
            assert_eq!(g.submit_built()?, 0);
            let second = observed.status();
            assert_eq!(second.frames, 2);
            assert!(second.version > first.version);
            observed.inspect(|f| assert_eq!(f.unwrap().pixels, words(&vec![0xaabbccdd; PIXELS])));
            assert_eq!(g.pixels(FRAME), vec![0x55667788; PIXELS]);
            // A refused index preserves the accepted frame and counters.
            assert!(g.flip(d, 15, 11)? < 0);
            assert_eq!(observed.status(), second);
            assert_eq!(g.flip(d, -1, 0)?, 0);
            assert_eq!(observed.status().blanks, 1);
            assert_eq!(observed.status().frames, 2);
            observed.inspect(|f| assert!(f.is_none()));
            Ok::<_, Error>(())
        });
        s.run(|| worker.is_finished()).unwrap();
        worker.join().unwrap().unwrap();
        assert_eq!(capture.status().cleanup, None);
        s.finish();
        assert_eq!(capture.status().cleanup, Some(true));
    });
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn capture_cleanup_runs_on_guest_failure_and_before_session_start() {
    each_device(|m, mut provider| {
        let capture = provider.enable_capture().unwrap();
        let mut s = Session::with(&m, provider);
        let worker = s.spawn(|g| g.draw(&[0]));
        assert!(s.run(|| worker.is_finished()).is_err());
        assert!(worker.join().unwrap().is_err());
        s.dispatcher.shutdown().unwrap();
        assert_eq!(capture.status().cleanup, Some(true));
        assert_eq!(capture.status().frames, 0);
    });
    each_device(|_m, mut provider| {
        let capture = provider.enable_capture().unwrap();
        drop(provider);
        assert_eq!(capture.status().cleanup, Some(true));
    });
}
