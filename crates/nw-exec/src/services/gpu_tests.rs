//! The GPU service records and error answers, without a device.
use super::*;
use nw_gpu::decode::Reason;

#[test]
fn the_attribute_record_is_four_little_endian_words_with_two_formats() {
    let record = |format: u32| -> Vec<u8> {
        [1920u32, 1080, 2048, format]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect()
    };
    let expected = |format| Attributes {
        width: 1920,
        height: 1080,
        pitch: 2048,
        format,
    };
    assert_eq!(
        attributes(&record(0)),
        Ok(Some(expected(PixelFormat::Rgba8)))
    );
    assert_eq!(
        attributes(&record(1)),
        Ok(Some(expected(PixelFormat::Bgra8)))
    );
    for unknown in [2, 0x100, u32::MAX] {
        assert_eq!(attributes(&record(unknown)), Ok(None));
    }
    // Marshalling hands over exactly the declared length; anything else is
    // a host bug, never a guest EINVAL.
    assert_eq!(attributes(&record(0)[..12]), Err(Error::Host));
    assert_eq!(attributes(&[0; 20]), Err(Error::Host));
    assert_eq!(
        super::super::ATTRIBUTES_LEN as usize,
        record(0).len(),
        "the declared record length"
    );
}

#[test]
fn the_flip_status_record_holds_the_count_and_the_last_flip() {
    let none = flip_status(0, None);
    assert_eq!(none[..16], [0; 16]);
    assert_eq!(none[16..20], u32::MAX.to_le_bytes(), "no flip yet");
    assert_eq!(none[20..], [0; 4]);
    let flip = Flip {
        index: 5,
        argument: 0x1122_3344_5566_7788,
        version: 9,
        after: 3,
    };
    let some = flip_status(7, Some(flip));
    assert_eq!(some[..8], 7u64.to_le_bytes());
    assert_eq!(some[8..16], flip.argument.to_le_bytes());
    assert_eq!(some[16..20], 5u32.to_le_bytes());
    assert_eq!(some[20..], [0; 4], "host versions never reach the guest");
}

#[test]
fn resource_errors_are_guest_codes_and_refused_commands_stop_the_session() {
    use provider::Error as E;
    let guest = |error| guest_error(error).unwrap().unwrap_err();
    assert_eq!(guest(E::InvalidDisplay), Errno::EBADF);
    assert_eq!(guest(E::InvalidBuffer), Errno::EINVAL);
    assert_eq!(guest(E::InvalidAttributes), Errno::EINVAL);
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
    // The submitted buffer's own range is the guest's pointer: nothing ran.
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
}
