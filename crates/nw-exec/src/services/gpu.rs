//! GPU submission and display services over the installed
//! [`Provider`] (#141). See docs/GPU_PROVIDERS.md.
//!
//! A call decodes its arguments and records through checked service
//! access, then runs the provider while the epoch is sealed: no guest
//! thread runs, and the provider reads and publishes the session's own
//! canonical memory (checked on every call). An accepted submission has
//! published all its work when it returns. The guest ignores a
//! submission's answer, so every refused or failed submission stops the
//! session: GPU work is never dropped behind an error code. Display errors
//! are guest errors (negated codes, so every error is negative and every
//! success non-negative), and nothing is fabricated: the output status
//! is refused rather than invented.
use super::dispatch::{
    ATTRIBUTE_LEN, BUFFER_ENTRY_LEN, DispatchError, FLIP_STATUS_LEN, SUBMISSION_LEN, Service,
    deliver, int,
};
use super::errno::Errno;
use super::marshal::checked;
use super::{Args, Fault, decode};
use crate::Error;
use crate::coordinator::{Coordinator, MemoryPort, Request, Sealed};
use nw_gpu::decode::{Queue, Reason};
use nw_memory::{Error as MemoryError, GuestVa};
use nw_shader::memory::Error as ShaderMemory;
use nw_shader::module_cache::Error as ModuleError;
use nw_vulkan::provider::{self, Attributes, Flip, MAX_BUFFERS, MAX_EXTENT, PixelFormat, Provider};
use nw_vulkan::schedule::Error as ScheduleError;
use nw_vulkan::submission::Error as Execution;

/// Most pixel-format words one binding maps.
pub const MAX_FORMATS: usize = 4;
/// The only user a display opens for: the system user.
const SYSTEM_USER: i64 = 0xff;
/// The main output's bus type, the only one that opens.
const MAIN_OUTPUT: i64 = 0;
/// The auxiliary output's bus type, answered `ENODEV`.
const AUXILIARY_OUTPUT: i64 = 1;
/// The buffer options the attribute service accepts. They are carried in
/// the record, not interpreted as color conversion by the optional capture path.
const OPTIONS: [i64; 2] = [0, 0x20];
/// The first compute queue word; queue `n` (0..=0xff) is `0x20 + 8n`.
const COMPUTE_QUEUES: u32 = 0x20;
/// The highest compute queue index.
const LAST_COMPUTE_QUEUE: u32 = 0xff;

/// The installed provider and the binding's pixel-format words.
pub(super) struct Gpu {
    pub(super) provider: Provider,
    formats: Formats,
}

impl Gpu {
    pub(super) fn new(
        provider: Provider,
        formats: &[(u64, PixelFormat)],
    ) -> Result<Self, DispatchError> {
        Ok(Self {
            provider,
            formats: Formats::new(formats)?,
        })
    }

    /// Accepted flips per open display. Submissions cannot open or close
    /// displays, so the difference around one submission counts its flips.
    /// The fixed provider limit keeps this O(MAX_DISPLAYS), with no allocation.
    pub(super) fn flip_counts(&mut self) -> Result<[u64; provider::MAX_DISPLAYS], Error> {
        let mut counts = [0; provider::MAX_DISPLAYS];
        for (i, count) in counts.iter_mut().enumerate() {
            let display = i as u32 + 1;
            if self.provider.is_open(display) {
                *count = self
                    .provider
                    .flip_status(display)
                    .map_err(|_| Error::Host)?
                    .0;
            }
        }
        Ok(counts)
    }
}

/// At most [`MAX_FORMATS`] distinct non-zero guest pixel-format words, each
/// naming the provider format a buffer with it has.
struct Formats(Box<[(u64, PixelFormat)]>);

impl Formats {
    /// `Limits` for too many words or a zero one, `Duplicate(i)` for the
    /// first repeated word. O(F^2) for F <= MAX_FORMATS.
    fn new(formats: &[(u64, PixelFormat)]) -> Result<Self, DispatchError> {
        if formats.len() > MAX_FORMATS || formats.iter().any(|&(word, _)| word == 0) {
            return Err(DispatchError::Limits);
        }
        if let Some(i) =
            (1..formats.len()).find(|&i| formats[..i].iter().any(|f| f.0 == formats[i].0))
        {
            return Err(DispatchError::Duplicate(i));
        }
        Ok(Self(formats.into()))
    }

    /// The provider format of a guest format word. O(MAX_FORMATS).
    fn get(&self, word: u64) -> Option<PixelFormat> {
        self.0
            .iter()
            .find(|&&(w, _)| w == word)
            .map(|&(_, format)| format)
    }
}

/// A service's answer: `Ok(Err(errno))` is a guest error; `Err` is a host
/// failure or a refusal that stops the session.
type Answer = Result<Result<u64, Errno>, Error>;

/// Serves one GPU or display call. O(1) dispatch, then the provider's cost.
pub(super) fn serve<P: MemoryPort>(
    gpu: &mut Gpu,
    coordinator: &Coordinator<P>,
    sealed: &mut Sealed,
    service: Service,
    request: &Request,
) -> Answer {
    // The provider binds and publishes its own Memory handle: it must be
    // the session's canonical memory, not another address space.
    coordinator.check_memory(gpu.provider.scheduler().memory())?;
    let signature = service.signature();
    let decoded = coordinator.service(sealed, |access| decode(access, &signature, request))?;
    if matches!(service, Service::GpuSubmitDraw | Service::GpuSubmitCompute) {
        return submit(gpu, service, decoded);
    }
    let args = match decoded {
        Ok(args) => args,
        Err(fault) => return Ok(Err(Errno::of_fault(fault, false))),
    };
    // The only service whose first argument is not a display handle.
    if service == Service::DisplaySetBufferAttribute {
        let mut raw = [0; 7];
        for (i, value) in raw.iter_mut().enumerate() {
            *value = int(&args, i + 1)?;
        }
        let Some(record) = attribute_record(&gpu.formats, raw) else {
            return Ok(Err(Errno::EINVAL));
        };
        return coordinator.service(sealed, |access| deliver(access, &args, &record));
    }
    if service == Service::DisplayOpen {
        return open(&mut gpu.provider, &args);
    }
    // Every other display service names a display first; a negative handle
    // is no open display's.
    let display = int(&args, 0)? as u32;
    let p = &mut gpu.provider;
    let answer = match service {
        Service::DisplayClose => p.close_display(display).map(|()| 0),
        // The output status record's layout is not decoded, so no field is
        // written; the guest's answer for a refusal is its fallback mode.
        Service::DisplayOutputStatus if p.is_open(display) => return Ok(Err(Errno::EOPNOTSUPP)),
        Service::DisplayOutputStatus => return Ok(Err(Errno::EBADF)),
        Service::DisplayRegisterBuffers => return register(gpu, coordinator, sealed, &args),
        Service::DisplayUnregisterBuffers => return unregister(p, display, int(&args, 1)?),
        // The flip mode is a timing request; flips are accepted at once. The
        // index is the declared i32, so the cast is exact.
        Service::DisplaySubmitFlip => p
            .show(display, int(&args, 1)? as i32, int(&args, 3)? as u64)
            .map(|_| 0),
        Service::DisplayFlipStatus => match p.flip_status(display) {
            Ok((flips, last)) => {
                let record = flip_status(flips, last);
                return coordinator.service(sealed, |access| deliver(access, &args, &record));
            }
            Err(error) => Err(error),
        },
        _ => return Err(Error::Host),
    };
    answer.map_or_else(guest_error, |value| Ok(Ok(value)))
}

/// `(user, bus type, index, parameter)`: only the system user's main output
/// at index 0 with a null parameter opens; the auxiliary output is
/// `ENODEV`, and every other request `EINVAL`.
fn open(provider: &mut Provider, args: &Args) -> Answer {
    let (user, bus, index, parameter) =
        (int(args, 0)?, int(args, 1)?, int(args, 2)?, int(args, 3)?);
    if user != SYSTEM_USER || index != 0 || parameter != 0 {
        return Ok(Err(Errno::EINVAL));
    }
    match bus {
        MAIN_OUTPUT => provider
            .open_display()
            .map_or_else(guest_error, |handle| Ok(Ok(u64::from(handle)))),
        AUXILIARY_OUTPUT => Ok(Err(Errno::ENODEV)),
        _ => Ok(Err(Errno::EINVAL)),
    }
}

/// The attribute record ([`ATTRIBUTE_LEN`] bytes) for the arguments after
/// the record, `[format, tiling, width, height, option, 0, 0]`: the format
/// word (`u64`), then tiling, width, height and option (`u32` each). `None`
/// (`EINVAL`) for an unbound format word, a non-zero tiling or trailing
/// argument, an unknown option, or an extent outside the provider's limits.
fn attribute_record(formats: &Formats, raw: [i64; 7]) -> Option<[u8; ATTRIBUTE_LEN as usize]> {
    let [word, tiling, width, height, option, zero, zero2] = raw;
    let (width, height) = (width as u32, height as u32);
    let extent = 1..=MAX_EXTENT;
    if accepted(formats, word as u64, tiling, option).is_none()
        || (zero, zero2) != (0, 0)
        || !extent.contains(&width)
        || !extent.contains(&height)
    {
        return None;
    }
    let mut record = [0; ATTRIBUTE_LEN as usize];
    record[..8].copy_from_slice(&word.to_le_bytes());
    // Tiling stays zero.
    record[12..16].copy_from_slice(&width.to_le_bytes());
    record[16..20].copy_from_slice(&height.to_le_bytes());
    record[20..].copy_from_slice(&(option as u32).to_le_bytes());
    Some(record)
}

/// The provider format of a bound format word with a zero tiling and a
/// known option: the checks the attribute record and registration share.
fn accepted(formats: &Formats, word: u64, tiling: i64, option: i64) -> Option<PixelFormat> {
    (tiling == 0 && OPTIONS.contains(&option))
        .then(|| formats.get(word))
        .flatten()
}

/// The provider attributes of an attribute record, or `None` unless the
/// record is one [`attribute_record`] accepts. The row pitch is the width:
/// the call names no pitch. Any other length is a marshalling bug.
fn attributes(formats: &Formats, record: &[u8]) -> Result<Option<Attributes>, Error> {
    let record: &[u8; ATTRIBUTE_LEN as usize] = record.try_into().map_err(|_| Error::Host)?;
    let (word, words) = record.split_at(8);
    let word = u64::from_le_bytes(word.try_into().map_err(|_| Error::Host)?);
    let words: &[[u8; 4]; 4] = words.as_chunks().0.try_into().map_err(|_| Error::Host)?;
    let [tiling, width, height, option] = words.map(u32::from_le_bytes);
    let Some(format) = accepted(formats, word, tiling.into(), option.into()) else {
        return Ok(None);
    };
    Ok(Some(Attributes {
        width,
        height,
        pitch: width,
        format,
    }))
}

/// `(display, set, start, entries, count, attribute record, 0, 0)`:
/// registers `count` buffers at indices `start..start + count` of set 0,
/// each at the address leading its [`BUFFER_ENTRY_LEN`]-byte entry, all or
/// none. The entries are read once the count is checked, so at most
/// `MAX_BUFFERS` entries are copied. O(count) registrations.
fn register<P: MemoryPort>(
    gpu: &mut Gpu,
    coordinator: &Coordinator<P>,
    sealed: &mut Sealed,
    args: &Args,
) -> Answer {
    let display = int(args, 0)? as u32;
    let (set, start, entries, count) = (int(args, 1)?, int(args, 2)?, int(args, 3)?, int(args, 4)?);
    let (zero, zero2) = (int(args, 6)?, int(args, 7)?);
    if !gpu.provider.is_open(display) {
        return Ok(Err(Errno::EBADF));
    }
    let Some(attributes) = attributes(&gpu.formats, args.input(5).ok_or(Error::Host)?)? else {
        return Ok(Err(Errno::EINVAL));
    };
    let fits = start >= 0 && count >= 1 && start + count <= MAX_BUFFERS as i64;
    if set != 0 || (zero, zero2) != (0, 0) || !fits {
        return Ok(Err(Errno::EINVAL));
    }
    let mut bytes = [0; MAX_BUFFERS * BUFFER_ENTRY_LEN as usize];
    let bytes = &mut bytes[..count as usize * BUFFER_ENTRY_LEN as usize];
    let at = GuestVa(entries as u64);
    let read = coordinator.service(sealed, |access| {
        if let Err(error) = checked(access.check(at, bytes.len(), false))? {
            return Ok(Err(Fault { arg: 3, error }));
        }
        access.read(at, bytes).map(Ok)
    })?;
    if let Err(fault) = read {
        return Ok(Err(Errno::of_fault(fault, false)));
    }
    let entries = bytes.as_chunks::<{ BUFFER_ENTRY_LEN as usize }>().0;
    let p = &mut gpu.provider;
    for (i, entry) in (start as u32..).zip(entries) {
        let address = u64::from_le_bytes(entry[..8].try_into().map_err(|_| Error::Host)?);
        if let Err(error) = p.register_buffer(display, i, GuestVa(address), attributes) {
            // All or none: the buffers this call registered are dropped.
            for done in start as u32..i {
                p.unregister_buffer(display, done)
                    .map_err(|_| Error::Host)?;
            }
            return guest_error(error);
        }
    }
    Ok(Ok(0))
}

/// `(display, set)`: unregisters every buffer of set 0, the only set.
/// `EINVAL` for another set or one with no buffer. O(MAX_BUFFERS).
fn unregister(provider: &mut Provider, display: u32, set: i64) -> Answer {
    if !provider.is_open(display) {
        return Ok(Err(Errno::EBADF));
    }
    if set != 0 {
        return Ok(Err(Errno::EINVAL));
    }
    // Only an empty index fails, so the count is of the registered ones.
    let removed = (0..MAX_BUFFERS as u32)
        .filter(|&i| provider.unregister_buffer(display, i).is_ok())
        .count();
    Ok(if removed == 0 {
        Err(Errno::EINVAL)
    } else {
        Ok(0)
    })
}

/// The flip status record ([`FLIP_STATUS_LEN`] bytes): flips accepted
/// (`u64` at 0), the last flip's argument (`i64` at 0x18, -1 before the
/// first) and buffer (`i32` at 0x38, -1 before the first and for a blank
/// flip). Pending flips (`i32` at 0x34) are 0: a flip is accepted at once.
/// The timestamps and the queue number stay 0: no time is modelled.
fn flip_status(flips: u64, last: Option<Flip>) -> [u8; FLIP_STATUS_LEN as usize] {
    let argument = last.map_or(-1, |f| f.argument as i64);
    let buffer = last.and_then(|f| f.shown).map_or(-1, |s| s.index as i32);
    let mut record = [0; FLIP_STATUS_LEN as usize];
    record[..8].copy_from_slice(&flips.to_le_bytes());
    record[0x18..0x20].copy_from_slice(&argument.to_le_bytes());
    record[0x38..0x3c].copy_from_slice(&buffer.to_le_bytes());
    record
}

/// A draw (`(record)`, graphics queue) or compute (`(queue, record)`)
/// submission. The guest ignores the answer, so a refusal never answers an
/// error: a bad record, queue or flags, and every provider error, stops
/// the session, and only success answers (0).
fn submit(gpu: &mut Gpu, service: Service, decoded: Result<Args, Fault>) -> Answer {
    let args = decoded.map_err(|_| Error::UnsupportedProfile)?;
    let (queue, record) = match service {
        Service::GpuSubmitDraw => (Some(Queue::Graphics), args.input(0)),
        _ => (compute_queue(int(&args, 0)? as u32), args.input(1)),
    };
    let queue = queue.ok_or(Error::UnsupportedProfile)?;
    let (commands, dwords) =
        submission(record.ok_or(Error::Host)?)?.ok_or(Error::UnsupportedProfile)?;
    match gpu.provider.submit(queue, commands, dwords) {
        Ok(_) => Ok(Ok(0)),
        Err(error) => {
            quarantine(&mut gpu.provider);
            // A host failure stays one; a guest error code is a refusal.
            guest_error(error).and(Err(Error::UnsupportedProfile))
        }
    }
}

/// Compute queue `0x20 + 8n` for `n` in `0..=0xff`. Every one runs on the
/// provider's compute queue, in submission order: a stricter order than
/// independent queues, never a looser one.
fn compute_queue(word: u32) -> Option<Queue> {
    let offset = word.checked_sub(COMPUTE_QUEUES)?;
    (offset % 8 == 0 && offset / 8 <= LAST_COMPUTE_QUEUE).then_some(Queue::Compute)
}

/// The submission record ([`SUBMISSION_LEN`] bytes): the commands' address
/// (`u64`), their length in dwords (`u32`) and a flags byte, which must be
/// 0; the rest is padding. `None` for non-zero flags.
fn submission(record: &[u8]) -> Result<Option<(GuestVa, u32)>, Error> {
    let record: &[u8; SUBMISSION_LEN as usize] = record.try_into().map_err(|_| Error::Host)?;
    let (address, rest) = record.split_at(8);
    let address = u64::from_le_bytes(address.try_into().map_err(|_| Error::Host)?);
    let dwords = u32::from_le_bytes(rest[..4].try_into().map_err(|_| Error::Host)?);
    Ok((rest[4] == 0).then_some((GuestVa(address), dwords)))
}

/// A failed submission stops the session. If the scheduler cannot prove
/// that none of its work is still pending (a timed-out or failed batch),
/// canonical memory admission is closed, as a dropped GPU phase does, so
/// no later publication reaches it.
fn quarantine(provider: &mut Provider) {
    let scheduler = provider.scheduler();
    let memory = scheduler.memory().clone();
    if scheduler.cpu_readmission(&memory, &[]) != Ok(true) {
        // Admission closes even while leases remain (`Busy`); the session
        // ends either way, so the result adds nothing.
        let _ = memory.shutdown();
    }
}

/// The guest's answer to a memory error about a range it named: busy is
/// transient (`EBUSY`), an unmapped, forbidden, empty or overflowing range
/// is a bad pointer (`EFAULT`). `None` for a host failure.
fn guest_range(error: MemoryError) -> Option<Errno> {
    match error {
        MemoryError::Busy => Some(Errno::EBUSY),
        MemoryError::EmptyRange
        | MemoryError::Overflow
        | MemoryError::OutOfBounds
        | MemoryError::Permission => Some(Errno::EFAULT),
        _ => None,
    }
}

/// A provider error as the guest's answer, or the session's stop:
/// - a bad handle, index, attribute set or range is a guest error, and so
///   is a format the device cannot display (`EINVAL`, as for any refused
///   attribute), a busy buffer (transient) and a stale one (unmapped or
///   remapped);
/// - an unreadable submitted command buffer is a bad pointer: decoding
///   refuses it before anything runs (`submit` turns it into a stop);
/// - any other command the decoder or executor does not run is a refusal
///   (`UnsupportedProfile`), as is GPU-detected guest misbehaviour;
/// - a scheduler, timeout or memory failure is a host failure.
fn guest_error(error: provider::Error) -> Answer {
    use provider::Error as E;
    Ok(Err(match error {
        E::InvalidDisplay => Errno::EBADF,
        E::InvalidBuffer | E::InvalidAttributes | E::UnsupportedFormat(_) => Errno::EINVAL,
        E::BufferInUse => Errno::EBUSY,
        E::StaleBuffer => Errno::ESTALE,
        E::Capacity => Errno::EAGAIN,
        E::InvalidRange(error) => guest_range(error).ok_or(Error::Memory(error))?,
        E::Presentation(nw_vulkan::display::Error::QueueFull) => Errno::EBUSY,
        E::Presentation(_) | E::Capture(_) | E::Shutdown => return Err(Error::Host),
        E::Decode(error) => return decode_refusal(error),
        E::Execute(error) => return Err(execution(error)),
    }))
}

/// A decode refusal: `EFAULT`/`EBUSY` for the submitted buffer's own
/// range, a host failure for a host memory error anywhere, else a refusal.
fn decode_refusal(error: nw_gpu::decode::Error) -> Answer {
    match error.reason {
        Reason::Memory { error: memory, .. } => match (error.at, guest_range(memory)) {
            (None, Some(errno)) => Ok(Err(errno)),
            (Some(_), Some(_)) => Err(Error::UnsupportedProfile),
            (_, None) => Err(Error::Memory(memory)),
        },
        _ => Err(Error::UnsupportedProfile),
    }
}

/// Why a submission stopped the session.
fn execution(error: Execution) -> Error {
    match error {
        Execution::Module {
            error: ModuleError::Memory(ShaderMemory::Memory(error)),
            ..
        } if guest_range(error).is_none() => Error::Memory(error),
        Execution::Launch { .. }
        | Execution::Wave { .. }
        | Execution::Module { .. }
        | Execution::Resources { .. }
        | Execution::Unsupported { .. }
        | Execution::WaitUnsatisfied { .. }
        // A device without what a guest mesh draw needs (#88).
        | Execution::Mesh { .. }
        | Execution::Schedule {
            error:
                ScheduleError::GuestStatus(_) | ScheduleError::GuestGroups | ScheduleError::Mesh(_),
            ..
        } => Error::UnsupportedProfile,
        Execution::Memory { error, .. } => Error::Memory(error),
        Execution::Schedule { .. } | Execution::Timeout { .. } => Error::Host,
        // A flip the commands carry has no answer of its own: a host memory
        // failure stays one, and any other refusal stops the session.
        Execution::Flip { error, .. } => match *error {
            // A built flip cannot return EBUSY to its own caller. Refuse the
            // remaining submission; never discard an already accepted prefix.
            provider::Error::Presentation(nw_vulkan::display::Error::QueueFull) => Error::UnsupportedProfile,
            provider::Error::Presentation(_) | provider::Error::Capture(_) | provider::Error::Shutdown => Error::Host,
            provider::Error::InvalidRange(error) if guest_range(error).is_none() => {
                Error::Memory(error)
            }
            _ => Error::UnsupportedProfile,
        },
    }
}

#[cfg(test)]
#[path = "gpu_tests.rs"]
mod tests;
