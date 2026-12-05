//! The GPU service records and error answers, without a device. Format
//! words are authored, not a console's.
use super::*;
use nw_vulkan::provider::Shown;

const RGBA: u64 = 0xA0A0_0000_0000_0001;
const BGRA: u64 = 0xB0B0_0000_0000_0002;

#[test]
fn presentation_failure_is_host_failure_and_built_queue_pressure_stops() {
    use nw_vulkan::display::Error as DisplayError;
    let failed = || provider::Error::Presentation(DisplayError::InvalidRetirement);
    assert_eq!(guest_error(failed()), Err(Error::Host));
    assert_eq!(
        execution(Execution::Flip {
            command: 0,
            error: Box::new(failed())
        }),
        Error::Host
    );
    let full = || provider::Error::Presentation(DisplayError::QueueFull);
    assert_eq!(guest_error(full()), Ok(Err(Errno::EBUSY)));
    assert_eq!(
        execution(Execution::Flip {
            command: 0,
            error: Box::new(full())
        }),
        Error::UnsupportedProfile
    );
}

fn formats() -> Formats {
    Formats::new(&[(RGBA, PixelFormat::Rgba8), (BGRA, PixelFormat::Bgra8)]).unwrap()
}

#[test]
fn pixel_format_words_are_bounded_distinct_and_non_zero() {
    let rgba = (RGBA, PixelFormat::Rgba8);
    assert!(Formats::new(&[]).is_ok());
    assert!(Formats::new(&[rgba; 1]).is_ok());
    assert!(matches!(
        Formats::new(&[rgba, (BGRA, PixelFormat::Bgra8), rgba]),
        Err(DispatchError::Duplicate(2))
    ));
    // Zero is an unfilled record's word, so it never names a format.
    assert!(matches!(
        Formats::new(&[(0, PixelFormat::Rgba8)]),
        Err(DispatchError::Limits)
    ));
    let many: Vec<_> = (1..=MAX_FORMATS as u64 + 1)
        .map(|w| (w, PixelFormat::Rgba8))
        .collect();
    assert!(Formats::new(&many[..MAX_FORMATS]).is_ok());
    assert!(matches!(Formats::new(&many), Err(DispatchError::Limits)));
    let f = formats();
    assert_eq!(
        (f.get(RGBA), f.get(BGRA), f.get(0), f.get(RGBA ^ 1)),
        (
            Some(PixelFormat::Rgba8),
            Some(PixelFormat::Bgra8),
            None,
            None
        )
    );
}

#[test]
fn the_attribute_record_carries_the_call_and_reads_back_as_provider_attributes() {
    let f = formats();
    let record = attribute_record(&f, [BGRA as i64, 0, 1920, 1080, 0x20, 0, 0]).unwrap();
    assert_eq!(record.len(), ATTRIBUTE_LEN as usize);
    assert_eq!(record[..8], BGRA.to_le_bytes());
    assert_eq!(record[8..12], [0; 4], "tiling");
    assert_eq!(record[12..16], 1920u32.to_le_bytes());
    assert_eq!(record[16..20], 1080u32.to_le_bytes());
    assert_eq!(record[20..], 0x20u32.to_le_bytes(), "option");
    // The pitch is the width: the call names none.
    let expected = Attributes {
        width: 1920,
        height: 1080,
        pitch: 1920,
        format: PixelFormat::Bgra8,
    };
    assert_eq!(attributes(&f, &record), Ok(Some(expected)));
    let plain = attribute_record(&f, [RGBA as i64, 0, 16, 8, 0, 0, 0]).unwrap();
    assert_eq!(
        attributes(&f, &plain).unwrap().map(|a| a.format),
        Some(PixelFormat::Rgba8)
    );
    // Every provider format binds the same way; the record names only the
    // word, so the format's size is the provider's.
    let words: Vec<_> = (0x51..).zip(PixelFormat::ALL).collect();
    let every = Formats::new(&words).unwrap();
    for (word, format) in words {
        let record = attribute_record(&every, [word as i64, 0, 16, 8, 0, 0, 0]).unwrap();
        assert_eq!(
            attributes(&every, &record).unwrap().map(|a| a.format),
            Some(format)
        );
    }
    let max = i64::from(MAX_EXTENT);
    for refused in [
        [0x1234, 0, 16, 8, 0, 0, 0],      // unbound word
        [0, 0, 16, 8, 0, 0, 0],           // no format
        [RGBA as i64, 1, 16, 8, 0, 0, 0], // tiling
        [RGBA as i64, 0, 16, 8, 1, 0, 0], // option
        [RGBA as i64, 0, 16, 8, 0x40, 0, 0],
        [RGBA as i64, 0, 16, 8, 0, 1, 0], // trailing arguments
        [RGBA as i64, 0, 16, 8, 0, 0, 1],
        [RGBA as i64, 0, 0, 8, 0, 0, 0], // extents
        [RGBA as i64, 0, 16, 0, 0, 0, 0],
        [RGBA as i64, 0, max + 1, 8, 0, 0, 0],
        [RGBA as i64, 0, 16, max + 1, 0, 0, 0],
    ] {
        assert_eq!(attribute_record(&f, refused), None, "{refused:x?}");
    }
    // A record the attribute service did not fill registers nothing.
    assert_eq!(attributes(&f, &[0; ATTRIBUTE_LEN as usize]), Ok(None));
    let mut tiled = plain;
    tiled[8] = 1;
    assert_eq!(attributes(&f, &tiled), Ok(None));
    // Marshalling hands over exactly the declared length; anything else is
    // a host bug, never a guest EINVAL.
    assert_eq!(attributes(&f, &plain[..20]), Err(Error::Host));
}

#[test]
fn the_flip_status_record_holds_the_count_argument_pending_and_buffer() {
    let field = |r: &[u8], at: usize, len: usize| r[at..at + len].to_vec();
    let none = flip_status(0, None);
    assert_eq!(none.len(), FLIP_STATUS_LEN as usize);
    assert_eq!(field(&none, 0x18, 8), (-1i64).to_le_bytes(), "no flip yet");
    assert_eq!(field(&none, 0x38, 4), (-1i32).to_le_bytes(), "no buffer");
    let zero_except = |r: &[u8; 0x40], fields: &[(usize, usize)]| {
        r.iter()
            .enumerate()
            .all(|(i, &b)| b == 0 || fields.iter().any(|&(at, len)| (at..at + len).contains(&i)))
    };
    assert!(zero_except(&none, &[(0x18, 8), (0x38, 4)]));
    let shown = Flip {
        shown: Some(Shown {
            index: 5,
            version: 9,
        }),
        argument: 0x1122_3344_5566_7788,
        after: 3,
    };
    let some = flip_status(7, Some(shown));
    assert_eq!(field(&some, 0, 8), 7u64.to_le_bytes());
    assert_eq!(field(&some, 0x18, 8), shown.argument.to_le_bytes());
    assert_eq!(field(&some, 0x34, 4), 0i32.to_le_bytes(), "nothing pending");
    assert_eq!(field(&some, 0x38, 4), 5i32.to_le_bytes());
    // Host versions and counts never reach the guest; no time is invented.
    assert!(zero_except(&some, &[(0, 8), (0x18, 8), (0x38, 4)]));
    let blank = flip_status(
        8,
        Some(Flip {
            shown: None,
            argument: 0,
            after: 3,
        }),
    );
    assert_eq!(field(&blank, 0x18, 8), [0; 8]);
    assert_eq!(field(&blank, 0x38, 4), (-1i32).to_le_bytes(), "blank");
}

#[test]
fn submission_records_and_compute_queues_are_checked() {
    let record = |flags: u8, pad: u8| {
        let mut r = [pad; SUBMISSION_LEN as usize];
        r[..8].copy_from_slice(&0x20_0001_0000u64.to_le_bytes());
        r[8..12].copy_from_slice(&0xfffffu32.to_le_bytes());
        r[12] = flags;
        r
    };
    let expected = Some((GuestVa(0x20_0001_0000), 0xfffff));
    assert_eq!(submission(&record(0, 0)), Ok(expected));
    assert_eq!(submission(&record(0, 0xEE)), Ok(expected), "padding");
    assert_eq!(submission(&record(1, 0)), Ok(None), "flags");
    assert_eq!(submission(&record(0, 0)[..12]), Err(Error::Host));
    for n in [0u32, 1, 7, 0xff] {
        assert_eq!(compute_queue(0x20 + 8 * n), Some(Queue::Compute), "{n}");
    }
    for word in [0, 0x1f, 0x21, 0x24, 0x20 + 8 * 0x100, u32::MAX] {
        assert_eq!(compute_queue(word), None, "{word:#x}");
    }
}

#[test]
fn resource_errors_are_guest_codes_and_refused_commands_stop_the_session() {
    use provider::Error as E;
    let guest = |error| guest_error(error).unwrap().unwrap_err();
    assert_eq!(guest(E::InvalidDisplay), Errno::EBADF);
    assert_eq!(guest(E::InvalidBuffer), Errno::EINVAL);
    assert_eq!(guest(E::InvalidAttributes), Errno::EINVAL);
    for format in PixelFormat::ALL {
        assert_eq!(guest(E::UnsupportedFormat(format)), Errno::EINVAL);
    }
    assert_eq!(guest(E::BufferInUse), Errno::EBUSY);
    assert_eq!(guest(E::InvalidRange(MemoryError::Busy)), Errno::EBUSY);
    assert_eq!(guest(E::StaleBuffer), Errno::ESTALE);
    assert_eq!(guest(E::Capacity), Errno::EAGAIN);
    for range in [
        MemoryError::EmptyRange,
        MemoryError::Overflow,
        MemoryError::OutOfBounds,
        MemoryError::Permission,
    ] {
        assert_eq!(guest(E::InvalidRange(range)), Errno::EFAULT);
    }
    let stop = |error| guest_error(error).unwrap_err();
    assert_eq!(
        stop(E::InvalidRange(MemoryError::Poisoned)),
        Error::Memory(MemoryError::Poisoned)
    );
    let decode = |at, reason| E::Decode(nw_gpu::decode::Error { at, reason });
    assert_eq!(
        stop(decode(None, Reason::UnsupportedOpcode(0x2D))),
        Error::UnsupportedProfile
    );
    // The submitted buffer's own range is a bad pointer (which `submit`
    // turns into a stop, since the guest ignores the answer).
    let memory = |error| Reason::Memory { address: 0, error };
    assert_eq!(
        guest(decode(None, memory(MemoryError::OutOfBounds))),
        Errno::EFAULT
    );
    // A fault inside the command stream is a refused command; a host
    // memory failure anywhere is a host failure.
    let inner = Some(nw_gpu::decode::Location {
        buffer: 0,
        offset: 0,
    });
    assert_eq!(
        stop(decode(inner, memory(MemoryError::OutOfBounds))),
        Error::UnsupportedProfile
    );
    assert_eq!(
        stop(decode(None, memory(MemoryError::Poisoned))),
        Error::Memory(MemoryError::Poisoned)
    );
    let module = |error| {
        E::Execute(Execution::Module {
            command: 0,
            error: ModuleError::Memory(ShaderMemory::Memory(error)),
        })
    };
    assert_eq!(
        stop(module(MemoryError::Shutdown)),
        Error::Memory(MemoryError::Shutdown)
    );
    assert_eq!(
        stop(module(MemoryError::OutOfBounds)),
        Error::UnsupportedProfile
    );
    let refusals = [
        Execution::Unsupported {
            command: 1,
            what: "draw",
        },
        Execution::WaitUnsatisfied { command: 0 },
        Execution::Wave { command: 0 },
        Execution::Schedule {
            command: 0,
            error: ScheduleError::GuestStatus(1),
        },
        Execution::Schedule {
            command: 0,
            error: ScheduleError::GuestGroups,
        },
    ];
    for refusal in refusals {
        assert_eq!(stop(E::Execute(refusal)), Error::UnsupportedProfile);
    }
    assert_eq!(
        stop(E::Execute(Execution::Timeout { command: 2 })),
        Error::Host
    );
    assert_eq!(
        stop(E::Execute(Execution::Memory {
            command: 0,
            error: MemoryError::Shutdown
        })),
        Error::Memory(MemoryError::Shutdown)
    );
    // A flip in the commands has no answer: every display refusal stops
    // the session, including those a direct flip answers as guest errors,
    // and a host memory failure stays one.
    let flip = |error| {
        stop(E::Execute(Execution::Flip {
            command: 3,
            error: Box::new(error),
        }))
    };
    for refusal in [
        E::InvalidDisplay,
        E::InvalidBuffer,
        E::StaleBuffer,
        E::InvalidRange(MemoryError::Busy),
        E::InvalidRange(MemoryError::OutOfBounds),
    ] {
        assert_eq!(flip(refusal), Error::UnsupportedProfile);
    }
    assert_eq!(
        flip(E::InvalidRange(MemoryError::Poisoned)),
        Error::Memory(MemoryError::Poisoned)
    );
}
