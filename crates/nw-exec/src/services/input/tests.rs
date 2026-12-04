//! Authored users, devices and fixtures only; no host device is touched.
use super::*;

const PRESS: Controls = Controls {
    buttons: buttons::SOUTH | buttons::START,
    sticks: [0, 255, 128, 40],
    triggers: [255, 7],
};
fn connected(controls: Controls, focused: bool) -> Sample {
    Sample::Connected { controls, focused }
}
fn step(port: u8, at: u64, sample: Sample) -> Step {
    Step { port, at, sample }
}
fn local(users: &[(u32, u8)], steps: &[Step]) -> Local {
    Local::new(
        Profile::new(users).unwrap(),
        Some(Box::new(Fixture::new(steps).unwrap())),
    )
}
fn ready(users: &[(u32, u8)], steps: &[Step]) -> Local {
    let mut l = local(users, steps);
    assert_eq!(l.user_init(), Ok(0));
    assert_eq!(l.input_init(), Ok(0));
    l
}
fn fields(record: [u8; STATE_LEN]) -> (u32, [u8; 4], [u8; 2], u8, u64, u64) {
    assert_eq!(record[11..16], [0; 5]);
    (
        u32::from_le_bytes(record[..4].try_into().unwrap()),
        record[4..8].try_into().unwrap(),
        record[8..10].try_into().unwrap(),
        record[10],
        u64::from_le_bytes(record[16..24].try_into().unwrap()),
        u64::from_le_bytes(record[24..32].try_into().unwrap()),
    )
}
fn read(l: &mut Local, handle: u64, now: u64) -> (u32, [u8; 4], [u8; 2], u8, u64, u64) {
    fields(l.read(handle, || Ok(now)).unwrap().unwrap())
}

#[test]
fn profiles_are_checked_and_never_invented() {
    assert_eq!(Profile::new(&[]), Ok(Profile::default()));
    assert_eq!(Profile::new(&[(0, 0)]), Err(ProfileError::User(0)));
    assert_eq!(
        Profile::new(&[(1, 0), (NO_USER, 1)]),
        Err(ProfileError::User(1))
    );
    assert_eq!(Profile::new(&[(1, PORTS)]), Err(ProfileError::Port(0)));
    assert_eq!(
        Profile::new(&[(1, 0), (2, 1), (1, 2)]),
        Err(ProfileError::Duplicate(2))
    );
    assert_eq!(
        Profile::new(&[(1, 0), (2, 0)]),
        Err(ProfileError::Duplicate(1))
    );
    assert_eq!(
        Profile::new(&[(1, 0), (2, 1), (3, 2), (4, 3), (5, 0)]),
        Err(ProfileError::TooMany)
    );
    assert!(Profile::new(&[(1, 0), (2, 1), (3, 2), (4, 3)]).is_ok());

    // No user configured: initialization works, but no user exists.
    let mut l = Local::new(Profile::default(), None);
    assert_eq!(l.initial_user(), Err(Errno::ENXIO));
    assert_eq!(l.user_list(), Err(Errno::ENXIO));
    assert_eq!(l.user_init(), Ok(0));
    assert_eq!(l.user_init(), Err(Errno::EALREADY));
    assert_eq!(l.initial_user(), Err(Errno::ENOENT));
    assert_eq!(l.user_list(), Err(Errno::EOPNOTSUPP));
}

#[test]
fn a_list_slot_with_no_user_is_refused_not_invented() {
    // Every profile size below USERS_MAX leaves a slot whose console value
    // is unproven.
    let users = [(0x51, 2), (0x7000_0001, 0), (7, 1)];
    for n in 0..users.len() {
        let mut l = local(&users[..n], &[]);
        assert_eq!(l.user_init(), Ok(0));
        assert_eq!(l.user_list(), Err(Errno::EOPNOTSUPP), "{n} users");
    }
    let mut l = local(&users[..1], &[]);
    l.user_init().unwrap();
    assert_eq!(l.initial_user(), Ok(0x51));
}

#[test]
fn a_full_profile_lists_every_user_in_login_order() {
    let users = [(9, 3), (0x7000_0008, 2), (7, 1), (6, 0)];
    let mut l = local(&users, &[]);
    assert_eq!(l.user_list(), Err(Errno::ENXIO));
    l.user_init().unwrap();
    assert_eq!(l.initial_user(), Ok(9));
    let record = l.user_list().unwrap();
    let ids: Vec<u32> = record
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    assert_eq!(ids, [9, 0x7000_0008, 7, 6]);
}

#[test]
fn sample_counter_overflow_is_a_host_failure() {
    let mut l = ready(&[(10, 0)], &[]);
    let h = l.open(10).unwrap();
    l.open[0].as_mut().unwrap().samples = u64::MAX;
    assert_eq!(l.read(h, || Ok(0)), Err(Error::Host));
}

#[test]
fn input_needs_a_host_source_and_initialization() {
    let mut none = Local::new(Profile::new(&[(1, 0)]).unwrap(), None);
    assert_eq!(none.input_init(), Err(Errno::ENODEV));
    assert_eq!(none.open(1), Err(Errno::ENXIO));

    let mut l = local(&[(1, 0)], &[]);
    assert_eq!(l.open(1), Err(Errno::ENXIO));
    assert_eq!(l.input_init(), Ok(0));
    assert_eq!(l.input_init(), Err(Errno::EALREADY));
    // Input does not need the user service, but users must exist.
    assert_eq!(l.open(2), Err(Errno::EINVAL));
    assert_eq!(l.open(0), Err(Errno::EINVAL));
    assert_eq!(l.open(NO_USER), Err(Errno::EINVAL));
    assert_eq!(l.open(1), Ok(1));
}

#[test]
fn handles_are_per_user_and_never_reused() {
    let mut l = ready(&[(10, 0), (20, 1)], &[]);
    assert_eq!(l.open(10), Ok(1));
    assert_eq!(l.open(10), Err(Errno::EBUSY));
    assert_eq!(l.open(20), Ok(2));
    assert_eq!(l.close(1), Ok(0));
    assert_eq!(l.close(1), Err(Errno::EBADF));
    assert_eq!(l.read(1, || Ok(0)), Ok(Err(Errno::EBADF)));
    assert_eq!(l.open(10), Ok(3));
    // The closed handle stays dead after its user reopened.
    assert_eq!(l.read(1, || Ok(0)), Ok(Err(Errno::EBADF)));
    for bad in [0, 4, u64::MAX, 1 << 32 | 3] {
        assert_eq!(l.close(bad), Err(Errno::EBADF));
        assert_eq!(l.read(bad, || Ok(0)), Ok(Err(Errno::EBADF)));
    }
    assert_eq!(l.close(2), Ok(0));
    assert_eq!(l.close(3), Ok(0));
}

#[test]
fn handle_exhaustion_is_eagain() {
    let mut l = ready(&[(10, 0)], &[]);
    l.next = u32::MAX;
    assert_eq!(l.open(10), Err(Errno::EAGAIN));
    assert_eq!(l.read(u64::from(u32::MAX), || Ok(0)), Ok(Err(Errno::EBADF)));
}

#[test]
fn no_device_is_always_connected() {
    // No step for the port: it never connects.
    let mut l = ready(&[(10, 3)], &[step(0, 0, connected(PRESS, true))]);
    let h = l.open(10).unwrap();
    for n in 1..=5 {
        assert_eq!(read(&mut l, h, 7), (0, [128; 4], [0; 2], 0, n, 7));
    }
}

#[test]
fn reads_follow_the_fixture_connection_and_focus() {
    let steps = [
        step(1, 2, connected(PRESS, true)),
        step(1, 4, connected(PRESS, false)),
        step(1, 5, connected(NEUTRAL, true)),
        step(1, 6, Sample::Disconnected),
        step(1, 8, connected(PRESS, true)),
    ];
    let mut l = ready(&[(10, 1)], &steps);
    let h = l.open(10).unwrap();
    let pressed = (PRESS.buttons, PRESS.sticks, PRESS.triggers);
    let neutral = (0, [128; 4], [0; 2]);
    // Disconnected reads neutral too; only the flags differ.
    let off = (0, [128; 4], [0; 2]);
    let expected = [
        (off, 0),
        (off, 0),
        (pressed, CONNECTED),
        (pressed, CONNECTED),
        (neutral, CONNECTED | INTERCEPTED),
        (neutral, CONNECTED),
        (off, 0),
        (off, 0),
        (pressed, CONNECTED),
        (pressed, CONNECTED),
    ];
    for (i, ((b, s, t), flags)) in expected.into_iter().enumerate() {
        let now = 1000 * i as u64;
        assert_eq!(read(&mut l, h, now), (b, s, t, flags, i as u64 + 1, now));
    }
    // A reopened handle counts its own samples; the fixture keeps going.
    l.close(h).unwrap();
    let h = l.open(10).unwrap();
    assert_eq!(read(&mut l, h, 5).4, 1);
}

#[test]
fn fixtures_are_deterministic_per_port() {
    let steps = [
        step(0, 0, connected(PRESS, true)),
        step(0, 1, Sample::Disconnected),
        step(2, 1, connected(NEUTRAL, false)),
    ];
    let run = |order: &[u8]| {
        let mut f = Fixture::new(&steps).unwrap();
        let mut by_port = [const { Vec::new() }; PORTS as usize];
        for &p in order {
            by_port[p as usize].push(f.sample(p).unwrap());
        }
        by_port
    };
    // Interleaving ports never changes a port's own sequence.
    let a = run(&[0, 2, 0, 2, 0, 2]);
    let b = run(&[2, 2, 2, 0, 0, 0]);
    assert_eq!(a, b);
    assert_eq!(
        a[0],
        [
            connected(PRESS, true),
            Sample::Disconnected,
            Sample::Disconnected
        ]
    );
    assert_eq!(
        a[2],
        [
            Sample::Disconnected,
            connected(NEUTRAL, false),
            connected(NEUTRAL, false)
        ]
    );
    assert!(a[1].is_empty());
    let mut f = Fixture::new(&steps).unwrap();
    assert_eq!(f.sample(PORTS), Err(Error::Host));
}

#[test]
fn fixtures_are_checked() {
    let s = connected(NEUTRAL, true);
    assert_eq!(
        Fixture::new(&[step(PORTS, 0, s)]).err(),
        Some(FixtureError::Port(0))
    );
    let bad = connected(
        Controls {
            buttons: buttons::ALL + 1,
            ..NEUTRAL
        },
        true,
    );
    assert_eq!(
        Fixture::new(&[step(0, 0, s), step(0, 1, bad)]).err(),
        Some(FixtureError::Buttons(1))
    );
    for order in [
        [step(0, 1, s), step(0, 1, s)],
        [step(0, 2, s), step(0, 1, s)],
        [step(1, 0, s), step(0, 5, s)],
    ] {
        assert_eq!(Fixture::new(&order).err(), Some(FixtureError::Order(1)));
    }
    assert!(Fixture::new(&[step(0, 9, s), step(1, 0, s)]).is_ok());
    let many = vec![s; FIXTURE_MAX + 1];
    let steps: Vec<_> = many
        .iter()
        .enumerate()
        .map(|(i, &s)| step(0, i as u64, s))
        .collect();
    assert_eq!(Fixture::new(&steps).err(), Some(FixtureError::TooMany));
    assert!(Fixture::new(&steps[..FIXTURE_MAX]).is_ok());
}

/// A host source whose report breaks the button contract, or fails.
struct Broken(Result<Sample, Error>);
impl Source for Broken {
    fn sample(&mut self, _: u8) -> Result<Sample, Error> {
        self.0
    }
}

#[test]
fn host_source_failures_end_the_session_not_the_guest_call() {
    let bad = connected(
        Controls {
            buttons: 1 << 31,
            ..NEUTRAL
        },
        true,
    );
    for source in [Broken(Ok(bad)), Broken(Err(Error::Host))] {
        let mut l = Local::new(Profile::new(&[(1, 0)]).unwrap(), Some(Box::new(source)));
        l.input_init().unwrap();
        let h = l.open(1).unwrap();
        assert_eq!(l.read(h, || Ok(0)), Err(Error::Host));
    }
    // Undefined bits are refused while unfocused too.
    let mut l = Local::new(
        Profile::new(&[(1, 0)]).unwrap(),
        Some(Box::new(Broken(Ok(Sample::Connected {
            controls: Controls {
                buttons: 1 << 31,
                ..NEUTRAL
            },
            focused: false,
        })))),
    );
    l.input_init().unwrap();
    let h = l.open(1).unwrap();
    assert_eq!(l.read(h, || Ok(0)), Err(Error::Host));
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod host {
    use super::*;
    use nw_host::xinput::{BUTTONS, Gamepad};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn host_buttons_map_by_position_onto_every_defined_bit() {
        assert_eq!(1u32 << BUTTONS.len(), buttons::ALL + 1);
        for (i, mask) in BUTTONS.iter().enumerate() {
            let pad = Gamepad {
                buttons: *mask,
                triggers: [0; 2],
                sticks: [0; 4],
            };
            assert_eq!(host_controls(&pad).buttons, 1 << i);
        }
        let all = Gamepad {
            buttons: BUTTONS.iter().fold(0, |a, b| a | b),
            triggers: [3, 250],
            sticks: [i16::MIN, i16::MAX, 0, 0],
        };
        let c = host_controls(&all);
        assert_eq!(c.buttons, buttons::ALL);
        assert_eq!(c.triggers, [3, 250]);
        // x: left is 0; y: up (positive) is 0.
        assert_eq!(c.sticks, [0, 0, 128, 128]);
        let down = Gamepad {
            buttons: 0,
            triggers: [0; 2],
            sticks: [i16::MAX, i16::MIN, -1, 1],
        };
        assert_eq!(host_controls(&down).sticks, [255, 255, 127, 127]);
        let rest = Gamepad {
            buttons: 0,
            triggers: [0; 2],
            sticks: [0; 4],
        };
        assert_eq!(host_controls(&rest).sticks, [128; 4]);
    }

    #[test]
    fn empty_host_ports_are_asked_again_only_after_the_reprobe_interval() {
        let t = std::time::Instant::now();
        assert!(due(None, t));
        assert!(!due(Some(t), t));
        assert!(!due(
            Some(t),
            t + REPROBE - std::time::Duration::from_nanos(1)
        ));
        assert!(due(Some(t), t + REPROBE));
        // A clock that seems to go back never skips forever.
        assert!(!due(Some(t + REPROBE), t));
    }

    /// Real host call: whatever is plugged in, a port reads either
    /// disconnected or connected with the window's focus flag.
    #[test]
    fn the_host_source_reports_connection_and_focus() {
        let focus = Arc::new(AtomicBool::new(false));
        let mut host = Host::new(focus.clone());
        for port in 0..PORTS {
            match host.sample(port).unwrap() {
                Sample::Disconnected => {}
                Sample::Connected { focused, .. } => assert!(!focused),
            }
        }
        assert_eq!(host.sample(PORTS), Err(Error::Host));
    }
}

#[test]
fn the_clock_is_read_only_for_an_open_handle() {
    let mut l = ready(&[(10, 0)], &[]);
    let never = || -> Result<u64, Error> { panic!("clock read for a bad handle") };
    assert_eq!(l.read(1, never), Ok(Err(Errno::EBADF)));
    let h = l.open(10).unwrap();
    assert_eq!(l.read(h, || Err(Error::Host)), Err(Error::Host));
    // The failed clock read consumed no sample.
    assert_eq!(read(&mut l, h, 3).4, 1);
}
