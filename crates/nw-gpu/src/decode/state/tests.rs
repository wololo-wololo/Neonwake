use super::*;

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

const SPACES: [RegSpace; 4] = [
    RegSpace::Config,
    RegSpace::Sh,
    RegSpace::Context,
    RegSpace::Uconfig,
];

/// A register biased towards named groups and chunk edges, so groups are
/// revisited often.
fn register(rng: &mut Rng) -> (RegSpace, u32) {
    if rng.next(2) == 0 {
        let (_, ranges) = NAMED[rng.next(NAMED.len() as u64) as usize];
        let (space, start, end) = ranges[rng.next(ranges.len() as u64) as usize];
        (space, start + rng.next(u64::from(end - start)) as u32)
    } else {
        let space = SPACES[rng.next(4) as usize];
        (space, rng.next(u64::from(space.bounds().1)) as u32)
    }
}

/// The incremental keys equal a full recompute after every random sequence
/// of writes (few distinct values, so rewrites of the current value are
/// common), submission resets and `CLEAR_STATE`s, and register reads match a
/// naive model.
#[test]
fn incremental_key_equals_full_recompute() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for _ in 0..100 {
        let mut shadow = Shadow::new();
        let mut model: Vec<Option<u32>> = vec![None; REGISTERS];
        assert_eq!(shadow.full(), shadow.keys);
        for _ in 0..2_000 {
            match rng.next(40) {
                0 => {
                    shadow.reset();
                    model.fill(None);
                }
                1 => {
                    shadow.clear_context();
                    let context = flat_base(RegSpace::Context)..flat_base(RegSpace::Uconfig);
                    model[context].fill(None);
                }
                2..=9 => {
                    let kind = if rng.next(2) == 0 {
                        Kind::Graphics
                    } else {
                        Kind::Compute
                    };
                    let (key, _) = shadow.key(kind);
                    let full = shadow.full();
                    assert_eq!(key, full[kind as usize]);
                    assert_eq!(shadow.keys, full);
                    assert_eq!(shadow.dirty, [0; WORDS]);
                }
                _ => {
                    let (space, offset) = register(&mut rng);
                    let value = rng.next(3) as u32;
                    shadow.write(space, offset, value);
                    model[Shadow::index(space, offset)] = Some(value);
                }
            }
        }
        for space in SPACES {
            for offset in 0..space.bounds().1 {
                assert_eq!(
                    shadow.get(space, offset),
                    model[Shadow::index(space, offset)]
                );
            }
        }
    }
}

/// Groups partition the registers: named groups as listed, the rest in
/// aligned chunks of at most 64 registers that never cross a space or the
/// compute SH boundary.
#[test]
fn groups_partition_every_register() {
    let mut seen = vec![false; REGISTERS];
    for g in 0..GROUPS {
        let (first, end) = members_of(g);
        let regs = &MEMBERS.regs[first..end];
        assert!(regs.windows(2).all(|w| w[0] < w[1]));
        for &r in regs {
            assert!(!seen[r as usize]);
            seen[r as usize] = true;
            assert_eq!(GROUP_OF[r as usize] as usize, g);
        }
        if g >= NAMED.len() {
            assert!(regs.len() <= CHUNK);
            assert!(regs.iter().all(|&r| r as usize / CHUNK == g - NAMED.len()));
        }
    }
    assert!(seen.iter().all(|&s| s));
    let (first, end) = members_of(NAMED.iter().position(|n| n.0 == "blend").unwrap());
    assert_eq!(end - first, 2 + 4 + 8 + 1);
    // The sizes docs/GPU_COMMANDS.md states.
    assert_eq!(GROUPS, 376);
    let largest = (0..NAMED.len())
        .map(|g| members_of(g).1 - members_of(g).0)
        .max();
    assert_eq!(largest, Some(140));
}

/// Only the dirty groups are rehashed; rewriting a current value dirties
/// nothing; graphics groups leave the compute key alone and vice versa.
#[test]
fn only_dirty_groups_are_rehashed() {
    let mut shadow = Shadow::new();
    assert_eq!(shadow.key(Kind::Graphics).1, 0);
    let compute = shadow.key(Kind::Compute).0;
    // CB_BLEND0_CONTROL, twice in the same group.
    shadow.write(RegSpace::Context, 0x1E0, 1);
    shadow.write(RegSpace::Context, 0x1E1, 1);
    let (graphics, rehashed) = shadow.key(Kind::Graphics);
    assert_eq!(rehashed, 1);
    assert_eq!(shadow.key(Kind::Compute), (compute, 0));
    shadow.write(RegSpace::Context, 0x1E0, 1);
    assert_eq!(shadow.key(Kind::Graphics), (graphics, 0));
    // A compute register leaves the graphics key alone.
    shadow.write(RegSpace::Sh, 0x20C, 9);
    assert_eq!(shadow.key(Kind::Graphics), (graphics, 1));
    assert_ne!(shadow.key(Kind::Compute).0, compute);
    // A uconfig register changes both.
    shadow.write(RegSpace::Uconfig, 0x242, 4);
    let (g, _) = shadow.key(Kind::Graphics);
    assert_ne!(g, graphics);
}

/// A written zero is not an unwritten register, and a reset returns to the
/// initial keys.
#[test]
fn written_zero_differs_from_unwritten() {
    let mut shadow = Shadow::new();
    let initial = shadow.keys;
    shadow.write(RegSpace::Context, 0x200, 0);
    assert_eq!(shadow.get(RegSpace::Context, 0x200), Some(0));
    assert_ne!(shadow.key(Kind::Graphics).0, initial[0]);
    shadow.clear_context();
    assert_eq!(shadow.get(RegSpace::Context, 0x200), None);
    assert_eq!(shadow.key(Kind::Graphics).0, initial[0]);
    shadow.write(RegSpace::Sh, 0x0C, 5);
    shadow.write(RegSpace::Config, 0, 5);
    shadow.reset();
    shadow.key(Kind::Graphics);
    assert_eq!(shadow.keys, initial);
    assert_eq!(shadow.touched, [0; WORDS]);
}

/// `CLEAR_STATE` visits only touched context groups: other touched groups
/// keep their registers and stay touched, untouched ones are never visited.
#[test]
fn clear_state_visits_only_context_groups() {
    let mut shadow = Shadow::new();
    shadow.write(RegSpace::Sh, 0x0C, 1);
    shadow.write(RegSpace::Uconfig, 0x3000, 2);
    shadow.write(RegSpace::Context, 0x1E0, 3);
    shadow.key(Kind::Graphics);
    let touched = shadow.touched;
    shadow.clear_context();
    let blend = GROUP_OF[Shadow::index(RegSpace::Context, 0x1E0)] as usize;
    let mut expected = touched;
    expected[blend / 64] &= !(1 << (blend % 64));
    assert_eq!(shadow.touched, expected);
    let mut dirty = [0; WORDS];
    set(&mut dirty, blend);
    assert_eq!(shadow.dirty, dirty);
    assert_eq!(shadow.get(RegSpace::Sh, 0x0C), Some(1));
    assert_eq!(shadow.get(RegSpace::Uconfig, 0x3000), Some(2));
    assert_eq!(shadow.get(RegSpace::Context, 0x1E0), None);
    // Every context register, and nothing else, is in a context group.
    for (i, &g) in GROUP_OF.iter().enumerate() {
        let g = g as usize;
        let context = (flat_base(RegSpace::Context)..flat_base(RegSpace::Uconfig)).contains(&i);
        assert_eq!(CONTEXT_GROUPS[g / 64] >> (g % 64) & 1 == 1, context);
    }
}
