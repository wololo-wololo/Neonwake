//! Guest clock domains over the kernel service clock (#67). Every domain derives
//! from `Services::now`, so the manual clock makes all of them deterministic.
//! See docs/STARTUP_SERVICES.md for the contract and its decisions.
use crate::{Error, Services};
use std::{num::NonZeroU64, time::Duration};

const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// The `TSC_AUX` value a translated `RDTSCP` returns in ECX and a translated
/// `RDPID` returns in its destination register: both read the same MSR, so #63
/// must lower both to this constant. No guest CPU placement is modeled, 0 is a
/// valid CPU number, and the host value would expose host CPU layout and vary
/// between runs.
pub const TSC_AUX: u32 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    /// Service monotonic time. Every deadline lives in this domain.
    Monotonic,
    /// Monotonic time since the first guest entry, excluding loader work.
    ProcessElapsed,
    /// Monotonic plus an offset; setting it never moves monotonic time.
    Wall,
    /// Unsupported until execution accounts per-thread running time.
    ThreadCpu,
    /// Unsupported until execution accounts per-thread running time.
    ProcessCpu,
    /// Virtual counter derived from monotonic time at `tsc_frequency()`.
    Tsc,
}

/// One coherent guest clock. Reads take `&self`; only the bootstrap marks
/// process start and sets the wall offset, through `&mut self`.
pub struct GuestClock {
    services: Services,
    tsc_hz: NonZeroU64,
    /// Monotonic nanoseconds at the first guest entry.
    process_start: Option<u64>,
    /// Wall nanoseconds minus monotonic nanoseconds. Unset until supplied.
    wall_offset: Option<i128>,
}
impl GuestClock {
    pub fn new(services: Services, tsc_hz: NonZeroU64) -> Self {
        Self {
            services,
            tsc_hz,
            process_start: None,
            wall_offset: None,
        }
    }
    /// The frequency the counter advances at, consistent with `Tsc` by construction.
    pub fn tsc_frequency(&self) -> NonZeroU64 {
        self.tsc_hz
    }
    /// Call once, at the first guest entry. A second call is AlreadyExists.
    pub fn mark_process_start(&mut self) -> Result<(), Error> {
        if self.process_start.is_some() {
            return Err(Error::AlreadyExists);
        }
        self.process_start = Some(self.monotonic_ns()?);
        Ok(())
    }
    /// Sets the current wall time in nanoseconds since the Unix epoch. Only the
    /// offset changes; monotonic time and every monotonic deadline are untouched.
    pub fn set_wall(&mut self, wall_ns: u64) -> Result<(), Error> {
        let mono = self.monotonic_ns()?;
        self.wall_offset = Some(i128::from(wall_ns) - i128::from(mono));
        Ok(())
    }
    /// Nanoseconds, or ticks for `Tsc`. Unset wall/start is NotStarted, CPU time
    /// is UnsupportedService, and an unrepresentable result is Overflow.
    pub fn read(&self, domain: Domain) -> Result<u64, Error> {
        let mono = self.monotonic_ns()?;
        match domain {
            Domain::Monotonic => Ok(mono),
            Domain::ProcessElapsed => mono
                .checked_sub(self.process_start.ok_or(Error::NotStarted)?)
                .ok_or(Error::Overflow),
            Domain::Wall => {
                let offset = self.wall_offset.ok_or(Error::NotStarted)?;
                u64::try_from(i128::from(mono) + offset).map_err(|_| Error::Overflow)
            }
            Domain::ThreadCpu | Domain::ProcessCpu => Err(Error::UnsupportedService),
            Domain::Tsc => ns_to_ticks(mono, self.tsc_hz),
        }
    }
    /// A translated `RDTSCP`: the `Tsc` reading and [`TSC_AUX`]. A translated
    /// `RDTSC` is `read(Domain::Tsc)`; neither reads the host TSC.
    pub fn rdtscp(&self) -> Result<(u64, u32), Error> {
        Ok((self.read(Domain::Tsc)?, TSC_AUX))
    }
    /// Host delay until a guest monotonic deadline, or zero when already due.
    /// A future manual-clock deadline returns None: advancing that clock must
    /// notify the caller's driver because host time cannot make it due.
    pub fn host_wait_until(&self, deadline: Duration) -> Result<Option<Duration>, Error> {
        self.services.host_wait_until(deadline)
    }
    /// Converts an absolute wall time to a monotonic deadline once, at wait start.
    /// A wall time already passed is the current instant, an expired deadline.
    /// Later `set_wall` calls do not move the returned deadline.
    pub fn wall_deadline(&self, wall_ns: u64) -> Result<Duration, Error> {
        let offset = self.wall_offset.ok_or(Error::NotStarted)?;
        let mono = self.monotonic_ns()?;
        let target = (i128::from(wall_ns) - offset).max(i128::from(mono));
        u64::try_from(target)
            .map(Duration::from_nanos)
            .map_err(|_| Error::Overflow)
    }
    fn monotonic_ns(&self) -> Result<u64, Error> {
        u64::try_from(self.services.now()?.as_nanos()).map_err(|_| Error::Overflow)
    }
}
/// Floor conversion; monotonic in `ns`. Overflow is rejected.
pub fn ns_to_ticks(ns: u64, hz: NonZeroU64) -> Result<u64, Error> {
    u64::try_from(u128::from(ns) * u128::from(hz.get()) / NANOS_PER_SECOND)
        .map_err(|_| Error::Overflow)
}
/// Floor conversion; `ticks_to_ns(ns_to_ticks(x)) <= x`. Overflow is rejected.
pub fn ticks_to_ns(ticks: u64, hz: NonZeroU64) -> Result<u64, Error> {
    u64::try_from(u128::from(ticks) * NANOS_PER_SECOND / u128::from(hz.get()))
        .map_err(|_| Error::Overflow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Kernel;

    #[test]
    fn manual_clock_deadlines_need_notification_until_due() {
        let kernel = Kernel::new(true);
        let c = clock(&kernel);
        assert_eq!(c.host_wait_until(SECOND), Ok(None));
        kernel.services().advance(SECOND).unwrap();
        assert_eq!(c.host_wait_until(SECOND), Ok(Some(Duration::ZERO)));
        assert_eq!(c.host_wait_until(SECOND + SECOND), Ok(None));
    }
    const HZ: NonZeroU64 = NonZeroU64::new(1_600_000_000).unwrap();
    const SECOND: Duration = Duration::from_secs(1);
    fn clock(k: &Kernel) -> GuestClock {
        GuestClock::new(k.services(), HZ)
    }

    #[test]
    fn domain_table_and_unset_or_unsupported_domains() {
        let k = Kernel::new(true);
        let mut c = clock(&k);
        k.services().advance(Duration::from_nanos(1_500)).unwrap();
        // Nanoseconds for every domain except Tsc, which is in ticks.
        for (domain, value) in [
            (Domain::Monotonic, Ok(1_500)),
            (Domain::ProcessElapsed, Err(Error::NotStarted)),
            (Domain::Wall, Err(Error::NotStarted)),
            (Domain::ThreadCpu, Err(Error::UnsupportedService)),
            (Domain::ProcessCpu, Err(Error::UnsupportedService)),
            (Domain::Tsc, Ok(2_400)),
        ] {
            assert_eq!(c.read(domain), value, "{domain:?}");
        }
        // No wall origin means no wall deadline, never an implied zero offset.
        assert_eq!(c.wall_deadline(1_500), Err(Error::NotStarted));
        assert_eq!(c.wall_deadline(u64::MAX), Err(Error::NotStarted));
        // Pre-execution work is excluded from process elapsed time.
        c.mark_process_start().unwrap();
        assert_eq!(c.mark_process_start(), Err(Error::AlreadyExists));
        k.services().advance(Duration::from_nanos(700)).unwrap();
        assert_eq!(c.read(Domain::ProcessElapsed), Ok(700));
        assert_eq!(c.read(Domain::Monotonic), Ok(2_200));
        c.set_wall(5_000).unwrap();
        assert_eq!(c.read(Domain::Wall), Ok(5_000));
        k.services().advance(Duration::from_nanos(1)).unwrap();
        assert_eq!(c.read(Domain::Wall), Ok(5_001));
    }

    #[test]
    fn tsc_and_reported_frequency_agree_by_construction() {
        let k = Kernel::new(true);
        let c = clock(&k);
        assert_eq!(c.tsc_frequency(), HZ);
        let mut last = c.read(Domain::Tsc).unwrap();
        assert_eq!(last, 0);
        for seconds in 1..=5 {
            k.services().advance(SECOND).unwrap();
            let now = c.read(Domain::Tsc).unwrap();
            assert_eq!(now - last, c.tsc_frequency().get(), "second {seconds}");
            assert_eq!(ticks_to_ns(now, HZ), Ok(c.read(Domain::Monotonic).unwrap()));
            last = now;
        }
        // A translated RDTSCP reads the same counter and a constant TSC_AUX of 0.
        assert_eq!(c.rdtscp(), Ok((last, 0)));
        k.services().advance(Duration::from_nanos(5)).unwrap();
        assert_eq!(c.rdtscp(), Ok((c.read(Domain::Tsc).unwrap(), TSC_AUX)));
        assert_eq!(c.rdtscp().unwrap().0, last + 8);
        // Sub-tick time floors and never runs ahead of the monotonic clock.
        let odd = NonZeroU64::new(3).unwrap();
        assert_eq!(ns_to_ticks(333_333_334, odd), Ok(1));
        assert_eq!(ns_to_ticks(333_333_333, odd), Ok(0));
        // Inexact tick lengths floor in nanoseconds too.
        assert_eq!(ticks_to_ns(1, odd), Ok(333_333_333));
        assert_eq!(ticks_to_ns(2, odd), Ok(666_666_666));
        assert_eq!(ticks_to_ns(4, odd), Ok(1_333_333_333));
        assert_eq!(ticks_to_ns(1, NonZeroU64::new(7).unwrap()), Ok(142_857_142));
        for ns in [0, 1, 999, 1_000_000_007, u64::MAX / 2] {
            let ticks = ns_to_ticks(ns, odd).unwrap();
            assert!(ticks_to_ns(ticks, odd).unwrap() <= ns);
        }
    }

    #[test]
    fn conversions_reject_overflow_instead_of_wrapping_or_saturating() {
        let max = NonZeroU64::new(u64::MAX).unwrap();
        let one = NonZeroU64::new(1).unwrap();
        assert_eq!(ns_to_ticks(1_000_000_000, max), Ok(u64::MAX));
        assert_eq!(ns_to_ticks(1_000_000_001, max), Err(Error::Overflow));
        assert_eq!(ns_to_ticks(u64::MAX, one), Ok(u64::MAX / 1_000_000_000));
        assert_eq!(
            ticks_to_ns(u64::MAX / 1_000_000_000, one),
            Ok(18_446_744_073_000_000_000)
        );
        assert_eq!(
            ticks_to_ns(u64::MAX / 1_000_000_000 + 1, one),
            Err(Error::Overflow)
        );
        assert_eq!(ticks_to_ns(u64::MAX, max), Ok(1_000_000_000));
        let k = Kernel::new(true);
        let mut c = clock(&k);
        k.services()
            .advance(Duration::from_nanos(u64::MAX))
            .unwrap();
        assert_eq!(c.read(Domain::Monotonic), Ok(u64::MAX));
        assert_eq!(c.read(Domain::Tsc), Err(Error::Overflow));
        c.set_wall(u64::MAX).unwrap();
        assert_eq!(
            c.wall_deadline(u64::MAX),
            Ok(Duration::from_nanos(u64::MAX))
        );
        k.services().advance(Duration::from_nanos(1)).unwrap();
        // Monotonic time past u64 nanoseconds is reported, not truncated.
        assert_eq!(c.read(Domain::Monotonic), Err(Error::Overflow));
        let k = Kernel::new(true);
        let mut c = clock(&k);
        k.services().advance(SECOND).unwrap();
        c.set_wall(0).unwrap();
        assert_eq!(c.read(Domain::Wall), Ok(0));
        assert_eq!(c.wall_deadline(u64::MAX), Err(Error::Overflow));
    }

    #[test]
    fn wall_changes_never_move_monotonic_time_or_deadlines() {
        let k = Kernel::new(true);
        let s = k.services();
        let mut c = clock(&k);
        c.set_wall(10 * 3_600 * 1_000_000_000).unwrap();
        let deadline = s.deadline_after(SECOND).unwrap();
        let wall_deadline = c.wall_deadline(c.read(Domain::Wall).unwrap() + 2_000_000_000);
        assert_eq!(wall_deadline, Ok(2 * SECOND));
        for wall in [0, u64::MAX, 7] {
            c.set_wall(wall).unwrap();
            assert_eq!(c.read(Domain::Wall), Ok(wall));
            assert_eq!(c.read(Domain::Monotonic), Ok(0));
            assert_eq!(s.deadline_after(SECOND), Ok(deadline));
        }
        // A wall time already passed converts to an expired deadline.
        assert_eq!(c.wall_deadline(0), Ok(Duration::ZERO));
        s.advance(SECOND).unwrap();
        s.sleep_until(deadline, None).unwrap();
        assert_eq!(c.read(Domain::Monotonic), Ok(1_000_000_000));
        assert_eq!(c.read(Domain::Wall), Ok(1_000_000_007));
        // A passed wall time is the current instant, never an earlier one.
        assert_eq!(c.wall_deadline(0), Ok(SECOND));
    }

    #[test]
    fn manual_readings_never_go_backward_and_repeat_exactly() {
        let run = || {
            let k = Kernel::new(true);
            let mut c = clock(&k);
            c.set_wall(1_000).unwrap();
            c.mark_process_start().unwrap();
            let mut trace = Vec::new();
            let mut previous = [0; 4];
            for step in 0..200u64 {
                k.services()
                    .advance(Duration::from_nanos(step * step % 977))
                    .unwrap();
                if step % 50 == 0 {
                    c.set_wall(step).unwrap();
                }
                let now = [
                    c.read(Domain::Monotonic).unwrap(),
                    c.read(Domain::ProcessElapsed).unwrap(),
                    c.read(Domain::Tsc).unwrap(),
                    c.read(Domain::Wall).unwrap(),
                ];
                // Wall is excluded: set_wall moves it by design.
                for (i, (now, previous)) in now.iter().zip(previous).take(3).enumerate() {
                    assert!(*now >= previous, "domain {i} step {step}");
                }
                previous = now;
                trace.push(now);
            }
            trace
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn real_clock_domains_are_monotonic() {
        let k = Kernel::default();
        let c = clock(&k);
        let a = (
            c.read(Domain::Monotonic).unwrap(),
            c.read(Domain::Tsc).unwrap(),
        );
        let deadline = k
            .services()
            .deadline_after(Duration::from_millis(1))
            .unwrap();
        k.services().sleep_until(deadline, None).unwrap();
        let b = (
            c.read(Domain::Monotonic).unwrap(),
            c.read(Domain::Tsc).unwrap(),
        );
        assert!(b.0 >= a.0 + 1_000_000 && b.1 > a.1);
    }
}
