//! GPU submission and display services over the installed
//! [`Provider`] (#141). See docs/GPU_PROVIDERS.md.
//!
//! A call decodes its arguments and records through checked service
//! access, then runs the provider while the epoch is sealed: no guest
//! thread runs, and the provider reads and publishes the session's own
//! canonical memory (checked on every call). An accepted submission has
//! published all its work when it returns, and every failed one stops the
//! session, so the guest never resumes beside GPU writes. Resource errors
//! are guest errors (negated codes); a command the decoder or executor
//! refuses stops the session, since the guest has no error code for GPU
//! work, and nothing is fabricated in its place.
use super::decode;
use super::dispatch::{FLIP_STATUS_LEN, Service, deliver, int};
use super::errno::Errno;
use crate::Error;
use crate::coordinator::{Coordinator, MemoryPort, Request, Sealed};
use nw_gpu::decode::Queue;
use nw_memory::{Error as MemoryError, GuestVa};
use nw_vulkan::provider::{self, Attributes, Flip, PixelFormat, Provider};
use nw_vulkan::schedule::Error as ScheduleError;
use nw_vulkan::submission::Error as Execution;

/// Serves one GPU or display call. `Ok(Err(errno))` is a guest error; `Err`
/// is a host failure or a refusal that stops the session. O(1) dispatch,
/// then the provider's cost.
pub(super) fn serve<P: MemoryPort>(
    provider: &mut Provider,
    coordinator: &Coordinator<P>,
    sealed: &mut Sealed,
    service: Service,
    request: &Request,
) -> Result<Result<u64, Errno>, Error> {
    // The provider binds and publishes its own Memory handle: it must be
    // the session's canonical memory, not another address space.
    coordinator.check_memory(provider.scheduler().memory())?;
    let signature = service.signature();
    let args = match coordinator.service(sealed, |access| decode(access, &signature, request))? {
        Ok(args) => args,
        Err(fault) => return Ok(Err(Errno::of_fault(fault, false))),
    };
    let u32_arg = |i| int(&args, i).map(|v| v as u32);
    let answer = match service {
        Service::DisplayOpen => provider.open_display().map(u64::from),
        Service::DisplayClose => provider.close_display(u32_arg(0)?).map(|()| 0),
        Service::DisplayRegisterBuffer => {
            let Some(attributes) = attributes(args.input(3).ok_or(Error::Host)?) else {
                return Ok(Err(Errno::EINVAL));
            };
            let address = GuestVa(int(&args, 2)? as u64);
            provider
                .register_buffer(u32_arg(0)?, u32_arg(1)?, address, attributes)
                .map(|()| 0)
        }
        Service::DisplayUnregisterBuffer => provider
            .unregister_buffer(u32_arg(0)?, u32_arg(1)?)
            .map(|()| 0),
        Service::DisplayFlip => provider
            .flip(u32_arg(0)?, u32_arg(1)?, int(&args, 2)? as u64)
            .map(|_| 0),
        Service::DisplayFlipStatus => match provider.flip_status(u32_arg(0)?) {
            Ok((flips, last)) => {
                let record = flip_status(flips, last);
                return coordinator.service(sealed, |access| deliver(access, &args, &record));
            }
            Err(error) => Err(error),
        },
        Service::GpuSubmit => {
            let queue = match u32_arg(0)? {
                0 => Queue::Graphics,
                1 => Queue::Compute,
                _ => return Ok(Err(Errno::EINVAL)),
            };
            provider
                .submit(queue, GuestVa(int(&args, 1)? as u64), u32_arg(2)?)
                .map(|(id, _)| id)
        }
        Service::GpuCompleted => Ok(u64::from(provider.completed(int(&args, 0)? as u64))),
        _ => return Err(Error::Host),
    };
    answer.map_or_else(guest_error, |value| Ok(Ok(value)))
}

/// The attribute record ([`super::ATTRIBUTES_LEN`] bytes), or `None` for an
/// unknown format. Limits are the provider's to check.
fn attributes(record: &[u8]) -> Option<Attributes> {
    let [width, height, pitch, format] = *record.as_chunks::<4>().0 else {
        return None;
    };
    let format = match u32::from_le_bytes(format) {
        0 => PixelFormat::Rgba8,
        1 => PixelFormat::Bgra8,
        _ => return None,
    };
    Some(Attributes {
        width: u32::from_le_bytes(width),
        height: u32::from_le_bytes(height),
        pitch: u32::from_le_bytes(pitch),
        format,
    })
}

/// The flip status record ([`FLIP_STATUS_LEN`] bytes).
fn flip_status(flips: u64, last: Option<Flip>) -> [u8; FLIP_STATUS_LEN as usize] {
    let (argument, index) = last.map_or((0, u32::MAX), |f| (f.argument, f.index));
    let mut record = [0; FLIP_STATUS_LEN as usize];
    record[..8].copy_from_slice(&flips.to_le_bytes());
    record[8..16].copy_from_slice(&argument.to_le_bytes());
    record[16..20].copy_from_slice(&index.to_le_bytes());
    record
}

/// A provider error as the guest's answer, or the session's stop:
/// - a bad handle, index, attribute set or range is a guest error, and so
///   is a busy buffer (transient) and a stale one (unmapped or remapped);
/// - a command the decoder or executor does not run is a refusal
///   (`UnsupportedProfile`), as is GPU-detected guest misbehaviour;
/// - a scheduler, timeout or memory failure is a host failure.
fn guest_error(error: provider::Error) -> Result<Result<u64, Errno>, Error> {
    use provider::Error as E;
    Ok(Err(match error {
        E::InvalidDisplay => Errno::EBADF,
        E::InvalidBuffer | E::InvalidAttributes => Errno::EINVAL,
        E::BufferInUse | E::InvalidRange(MemoryError::Busy) => Errno::EBUSY,
        E::StaleBuffer => Errno::ESTALE,
        E::Capacity => Errno::EAGAIN,
        E::InvalidRange(
            MemoryError::EmptyRange
            | MemoryError::Overflow
            | MemoryError::OutOfBounds
            | MemoryError::Permission,
        ) => Errno::EFAULT,
        E::InvalidRange(error) => return Err(Error::Memory(error)),
        E::Decode(_) => return Err(Error::UnsupportedProfile),
        E::Execute(error) => return Err(execution(error)),
    }))
}

/// Why a submission stopped the session.
fn execution(error: Execution) -> Error {
    match error {
        Execution::Launch { .. }
        | Execution::Wave { .. }
        | Execution::Module { .. }
        | Execution::Resources { .. }
        | Execution::Unsupported { .. }
        | Execution::WaitUnsatisfied { .. }
        | Execution::Schedule {
            error: ScheduleError::GuestStatus(_) | ScheduleError::GuestGroups,
            ..
        } => Error::UnsupportedProfile,
        Execution::Memory { error, .. } => Error::Memory(error),
        Execution::Schedule { .. } | Execution::Timeout { .. } => Error::Host,
    }
}

#[cfg(test)]
#[path = "gpu_tests.rs"]
mod tests;
