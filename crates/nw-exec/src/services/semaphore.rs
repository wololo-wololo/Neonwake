//! Qualified FIFO, unit-wait kernel semaphore adapters. See
//! docs/KERNEL_SEMAPHORES.md for ABI sources, limits and refused profiles.
use super::dispatch::{deliver, int};
use super::errno::Errno;
use super::sync::{Guest, Objects, Step};
use super::waits::{Handle, Kind, Outcome, Wait, WaitError};
use super::{ArgError, Service, decode};
use crate::Error;
use crate::coordinator::{Coordinator, MemoryPort, ParticipantId, Request, Sealed};
use std::time::Duration;

// Keep table ownership and delayed completion in the canonical wait coordinator.
// This helper stages guest data only inside a sealed service access.
enum Plan {
    Answer(Result<u64, Errno>),
    Wait(Handle),
}

fn table<T>(value: Result<T, WaitError>) -> Guest<T> {
    match value {
        Ok(value) => Ok(Ok(value)),
        Err(WaitError::Count) => Ok(Err(Errno::EINVAL)),
        Err(WaitError::InvalidHandle | WaitError::WrongKind) => Ok(Err(Errno::ESRCH)),
        // Resource exhaustion and host invariants are not guest semaphore ABI.
        Err(WaitError::Limit) => Err(Error::UnsupportedProfile),
        Err(WaitError::Block(error)) => Err(error),
        Err(_) => Err(Error::Host),
    }
}

pub(super) fn serve<P: MemoryPort + 'static>(
    objects: &mut Objects,
    service: Service,
    coordinator: &Coordinator<P>,
    sealed: &mut Sealed,
    participant: ParticipantId,
    request: &Request,
) -> Result<Step, Error> {
    let plan = coordinator.service(sealed, |access| {
        // Options are not read and unsupported ordering never becomes FIFO.
        if service == Service::KernelSemaphoreCreate {
            if request.args[2] as u32 != 1 || request.args[5] != 0 {
                return Err(Error::UnsupportedProfile);
            }
            if request.args[1] == 0 {
                return Ok(Plan::Answer(Err(Errno::EINVAL)));
            }
        }
        if service == Service::KernelSemaphoreWait && request.args[2] != 0 {
            return Err(Error::UnsupportedProfile);
        }
        let args = match decode(access, &service.signature(), request)? {
            Ok(args) => args,
            Err(fault) if matches!(fault.error, ArgError::TooLarge | ArgError::Unterminated) => {
                return Err(Error::UnsupportedProfile);
            }
            Err(fault) => return Ok(Plan::Answer(Err(Errno::of_fault(fault, false)))),
        };
        if service == Service::KernelSemaphoreCreate {
            let (initial, maximum) = (int(&args, 3)?, int(&args, 4)?);
            if initial < 0 || maximum <= 0 || initial > maximum {
                return Ok(Plan::Answer(Err(Errno::EINVAL)));
            }
            let handle = match table(objects.waits.semaphore(initial as u32, maximum as u32))? {
                Ok(handle) => handle,
                Err(errno) => return Ok(Plan::Answer(Err(errno))),
            };
            let result = deliver(access, &args, &handle.raw().to_le_bytes());
            if !matches!(result, Ok(Ok(_))) {
                objects.undo(handle)?;
            }
            return result.map(Plan::Answer);
        }
        let Some(handle) = Handle::from_raw(int(&args, 0)? as u64)
            .filter(|&h| objects.waits.kind(h) == Some(Kind::Semaphore))
        else {
            return Ok(Plan::Answer(Err(Errno::ESRCH)));
        };
        match service {
            Service::KernelSemaphoreSignal => {
                let units = int(&args, 1)?;
                if units <= 0 {
                    return Ok(Plan::Answer(Err(Errno::EINVAL)));
                }
                Ok(Plan::Answer(
                    table(objects.waits.semaphore_signal(handle, units as u32))?.map(|_| 0),
                ))
            }
            Service::KernelSemaphoreDelete => {
                Ok(Plan::Answer(table(objects.waits.close(handle))?.map(|_| 0)))
            }
            Service::KernelSemaphoreWait | Service::KernelSemaphorePoll => {
                // No guess about passing an unsatisfied multi-unit FIFO waiter.
                let units = int(&args, 1)?;
                if units <= 0 {
                    return Ok(Plan::Answer(Err(Errno::EINVAL)));
                }
                if units != 1 {
                    return Err(Error::UnsupportedProfile);
                }
                Ok(Plan::Wait(handle))
            }
            _ => Err(Error::Host),
        }
    })?;
    let handle = match plan {
        Plan::Answer(answer) => return Ok(Step::Answer(answer)),
        Plan::Wait(handle) => handle,
    };
    let caller = objects.threads.caller(participant)?;
    // Infinite waits have no deadline; a poll expires immediately if empty.
    let deadline = (service == Service::KernelSemaphorePoll).then_some(Duration::ZERO);
    let result = objects.waits.wait(
        caller,
        Wait::Semaphore(handle),
        deadline,
        Duration::ZERO,
        service as u64,
        || coordinator.block(sealed, participant),
    );
    Ok(Step::Answer(match table(result)? {
        Ok(None) => return Ok(Step::Blocked),
        Ok(Some(Outcome::Acquired)) => Ok(0),
        Ok(Some(Outcome::Timeout)) => Err(Errno::EBUSY),
        Ok(Some(_)) => return Err(Error::Host),
        Err(errno) => Err(errno),
    }))
}
