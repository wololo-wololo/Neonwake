//! Checked copy-out for the admitted FreeBSD amd64 POSIX clock profile.
use super::{errno::Errno, marshal::checked};
use crate::{
    Error,
    coordinator::{MemoryPort, ServiceAccess},
};
use nw_kernel::{Error as ClockError, GuestClock, clock::Domain};
use nw_memory::GuestVa;
use std::time::Duration;

const TIMESPEC_BYTES: usize = 16;

pub(super) fn gettime<P: MemoryPort>(
    clock: &GuestClock,
    access: &mut ServiceAccess<'_, P>,
    id: i32,
    output: GuestVa,
) -> Result<Result<(), Errno>, Error> {
    let domain = match id {
        0 => Domain::Wall,
        4 => Domain::Monotonic,
        3 | 6 => return Ok(Err(Errno::EINVAL)),
        _ => return Err(Error::UnsupportedProfile),
    };
    let ns = clock.read(domain).map_err(|error| match error {
        ClockError::NotStarted => Error::UnsupportedProfile,
        _ => Error::Host,
    })?;
    if output.0 == 0 || checked(access.check(output, TIMESPEC_BYTES, true))?.is_err() {
        return Ok(Err(Errno::EFAULT));
    }
    let time = Duration::from_nanos(ns);
    // Both nonnegative fields fit the signed 64-bit guest ABI.
    let mut record = [0; TIMESPEC_BYTES];
    record[..8].copy_from_slice(&time.as_secs().to_le_bytes());
    record[8..].copy_from_slice(&u64::from(time.subsec_nanos()).to_le_bytes());
    access.write(output, &record)?;
    Ok(Ok(()))
}
