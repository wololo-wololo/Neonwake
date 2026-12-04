//! Explicit host-clock/entropy profile for the contained diagnostic launcher.
use nw_exec::services::support::Entropy;
use nw_kernel::{GuestClock, Services};
use std::{
    num::NonZeroU64,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) struct HostEntropy;
impl Entropy for HostEntropy {
    fn fill(&mut self, out: &mut [u8]) -> bool {
        nw_host::entropy::fill(out).is_ok()
    }
}

pub(super) fn clock(services: Services) -> Result<GuestClock, &'static str> {
    clock_at(services, SystemTime::now())
}

fn clock_at(services: Services, wall: SystemTime) -> Result<GuestClock, &'static str> {
    let ns = wall
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_nanos()).ok())
        .ok_or("clock-unavailable")?;
    let mut clock = GuestClock::new(services, NonZeroU64::new(1_000_000_000).expect("nonzero"));
    clock.set_wall(ns).map_err(|_| "clock-unavailable")?;
    Ok(clock)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_kernel::{Kernel, clock::Domain};
    use std::time::Duration;

    #[test]
    fn wall_anchor_preserves_monotonic_and_refuses_unrepresentable_time() {
        let kernel = Kernel::new(true);
        kernel.services().advance(Duration::from_secs(3)).unwrap();
        let wall = UNIX_EPOCH + Duration::from_secs(100);
        let clock = clock_at(kernel.services(), wall).unwrap();
        assert_eq!(clock.read(Domain::Monotonic), Ok(3_000_000_000));
        assert_eq!(clock.read(Domain::Wall), Ok(100_000_000_000));
        kernel.services().advance(Duration::from_secs(2)).unwrap();
        assert_eq!(clock.read(Domain::Wall), Ok(102_000_000_000));
        assert_eq!(clock.read(Domain::Monotonic), Ok(5_000_000_000));
        for invalid in [
            UNIX_EPOCH - Duration::from_secs(1),
            UNIX_EPOCH + Duration::from_secs(u64::MAX / 1_000_000_000 + 1),
        ] {
            assert_eq!(
                clock_at(kernel.services(), invalid).err(),
                Some("clock-unavailable")
            );
        }
    }
}
