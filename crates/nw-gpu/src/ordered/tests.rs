use super::*;
use crate::decode::{Command, Location};
use std::collections::BTreeMap;

fn at() -> Location {
    Location {
        buffer: 0,
        offset: 0,
    }
}

fn dispatch() -> Op {
    Op::Dispatch {
        groups: Groups::Direct([1, 1, 1]),
        shader: GuestVa(0x1000),
        threads: [64, 1, 1],
        wave32: false,
        shared_vgprs: Some(0),
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 32) as u32
    }
    fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }
}

const SPACES: [RegSpace; 4] = [
    RegSpace::Config,
    RegSpace::Sh,
    RegSpace::Context,
    RegSpace::Uconfig,
];

/// A random submission over 24 registers per space, so writes collide often.
fn random(rng: &mut Rng, commands: usize) -> Decoded {
    let mut d = Decoded {
        buffers: Vec::new(),
        commands: Vec::new(),
        data: Vec::new(),
    };
    for _ in 0..commands {
        let op = match rng.below(10) {
            0..=5 => {
                let space = SPACES[rng.below(4) as usize];
                let offset = rng.below(20);
                let count = 1 + rng.below(4) as usize;
                let start = d.data.len();
                for _ in 0..count {
                    d.data.push(rng.next());
                }
                Op::SetRegisters {
                    space,
                    offset,
                    values: start..d.data.len(),
                }
            }
            6 => Op::ClearState,
            7 => Op::Acquire,
            _ => dispatch(),
        };
        d.commands.push(Command { at: at(), op });
    }
    d
}

/// Naive model: replay every command in order into a map, answering each
/// query from the state just before its command.
fn naive(d: &Decoded) -> Vec<BTreeMap<(RegSpace, u32), u32>> {
    let mut state = BTreeMap::new();
    let mut before = Vec::with_capacity(d.commands.len() + 1);
    for command in &d.commands {
        before.push(state.clone());
        match &command.op {
            Op::SetRegisters {
                space,
                offset,
                values,
            } => {
                for (i, &v) in d.data[values.clone()].iter().enumerate() {
                    state.insert((*space, offset + i as u32), v);
                }
            }
            Op::ClearState => state.retain(|(space, _), _| *space != RegSpace::Context),
            _ => {}
        }
    }
    before.push(state);
    before
}

#[test]
fn every_lookup_matches_an_in_order_replay() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut checked = 0u64;
    for round in 0..300 {
        let d = random(&mut rng, 1 + round % 97);
        let ordered = Ordered::new(&d).unwrap();
        let model = naive(&d);
        for (command, state) in model.iter().enumerate() {
            for space in SPACES {
                for offset in 0..26 {
                    assert_eq!(
                        ordered.register(command, space, offset),
                        state.get(&(space, offset)).copied(),
                        "round {round} command {command} {space:?} {offset:#x}"
                    );
                    checked += 1;
                }
            }
        }
    }
    assert!(checked > 1_000_000);
}

fn set(d: &mut Decoded, space: RegSpace, offset: u32, values: &[u32]) {
    let start = d.data.len();
    d.data.extend_from_slice(values);
    d.commands.push(Command {
        at: at(),
        op: Op::SetRegisters {
            space,
            offset,
            values: start..d.data.len(),
        },
    });
}

fn push(d: &mut Decoded, op: Op) {
    d.commands.push(Command { at: at(), op });
}

/// USER_SGPR = n, TGID_X/Y_EN, TIDIG_COMP_CNT = 1, LDS_SIZE = 2 blocks.
const fn rsrc2(user: u32) -> u32 {
    user << 1 | 1 << 7 | 1 << 8 | 1 << 11 | 2 << 15
}

fn empty() -> Decoded {
    Decoded {
        buffers: Vec::new(),
        commands: Vec::new(),
        data: Vec::new(),
    }
}

#[test]
fn each_dispatch_launches_with_the_state_it_was_reached_with() {
    let mut d = empty();
    set(
        &mut d,
        RegSpace::Sh,
        reg::COMPUTE_PGM_RSRC1,
        &[0xC0 << 12, rsrc2(2)],
    );
    set(&mut d, RegSpace::Sh, reg::COMPUTE_USER_DATA_0, &[10, 11]);
    push(&mut d, dispatch());
    set(&mut d, RegSpace::Sh, reg::COMPUTE_USER_DATA_0 + 1, &[21]);
    set(&mut d, RegSpace::Sh, reg::COMPUTE_PGM_RSRC2, &[rsrc2(3)]);
    set(&mut d, RegSpace::Sh, reg::COMPUTE_USER_DATA_0 + 2, &[22]);
    push(&mut d, dispatch());
    // Written after the last dispatch: must not reach either launch.
    set(
        &mut d,
        RegSpace::Sh,
        reg::COMPUTE_USER_DATA_0,
        &[99, 99, 99],
    );
    let ordered = Ordered::new(&d).unwrap();
    let first = ordered.compute_launch(2).unwrap();
    assert_eq!(first.user_data(), [10, 11]);
    assert_eq!(first.workgroup_ids, [true, true, false]);
    assert_eq!(first.thread_id_components, 2);
    assert_eq!(first.lds_bytes, 1024);
    assert_eq!(first.rsrc1, 0xC0 << 12);
    let second = ordered.compute_launch(6).unwrap();
    assert_eq!(second.user_data(), [10, 21, 22]);
    assert_eq!(second.command, 6);
    assert_eq!(
        ordered.compute_launch(1),
        Err(LaunchError::NotADispatch),
        "a register write is not a dispatch"
    );
}

#[test]
fn launches_refuse_missing_and_unmodelled_state() {
    let launch = |rsrc: Option<[u32; 2]>, user: &[u32]| {
        let mut d = empty();
        if let Some(rsrc) = rsrc {
            set(&mut d, RegSpace::Sh, reg::COMPUTE_PGM_RSRC1, &rsrc);
        }
        if !user.is_empty() {
            set(&mut d, RegSpace::Sh, reg::COMPUTE_USER_DATA_0, user);
        }
        push(&mut d, dispatch());
        let n = d.commands.len() - 1;
        Ordered::new(&d).unwrap().compute_launch(n)
    };
    let missing = |what| Err(LaunchError::MissingState { what });
    let unsupported = |field| Err(LaunchError::Unsupported { field });
    assert_eq!(launch(None, &[]), missing("COMPUTE_PGM_RSRC1"));
    assert_eq!(
        launch(Some([0, rsrc2(3)]), &[1, 2]),
        missing("COMPUTE_USER_DATA")
    );
    assert!(launch(Some([0, rsrc2(2)]), &[1, 2]).is_ok());
    assert_eq!(launch(Some([0, 1]), &[]), unsupported("SCRATCH_EN"));
    assert_eq!(launch(Some([0, 1 << 6]), &[]), unsupported("TRAP_PRESENT"));
    assert_eq!(launch(Some([0, 1 << 10]), &[]), unsupported("TG_SIZE_EN"));
    assert_eq!(
        launch(Some([0, 3 << 11]), &[]),
        unsupported("TIDIG_COMP_CNT")
    );
    assert_eq!(launch(Some([0, 1 << 13]), &[]), unsupported("EXCP_EN"));
    assert_eq!(launch(Some([0, 1 << 24]), &[]), unsupported("EXCP_EN"));
    assert_eq!(
        launch(Some([0, 1 << 31]), &[]),
        unsupported("COMPUTE_PGM_RSRC2 bit 31")
    );
    assert_eq!(launch(Some([0, 17 << 1]), &[]), unsupported("USER_SGPR"));
    assert_eq!(launch(Some([1 << 20, 0]), &[]), unsupported("PRIV"));
    assert_eq!(launch(Some([1 << 22, 0]), &[]), unsupported("DEBUG_MODE"));
    assert_eq!(launch(Some([1 << 25, 0]), &[]), unsupported("CDBG_USER"));
    for bit in [27, 28] {
        assert_eq!(
            launch(Some([1 << bit, 0]), &[]),
            unsupported("COMPUTE_PGM_RSRC1 bits 28:27")
        );
    }
    // The float mode, clamp, IEEE and FP16 overflow fields, and the
    // scheduling hints (priority, bulky, WGP mode, memory order, forward
    // progress), pass through.
    let modelled = 0xFF << 12 | 1 << 21 | 1 << 23 | 1 << 26 | 3 << 10 | 1 << 24 | 7 << 29;
    assert_eq!(
        launch(Some([modelled, 0]), &[]).map(|l| l.rsrc1),
        Ok(modelled)
    );
}

#[test]
fn clear_state_unwrites_only_context_registers_written_before_it() {
    let mut d = empty();
    set(&mut d, RegSpace::Context, 5, &[1]);
    set(&mut d, RegSpace::Sh, 5, &[2]);
    push(&mut d, Op::ClearState);
    set(&mut d, RegSpace::Context, 6, &[3]);
    push(&mut d, dispatch());
    let o = Ordered::new(&d).unwrap();
    assert_eq!(o.register(2, RegSpace::Context, 5), Some(1));
    assert_eq!(o.register(4, RegSpace::Context, 5), None);
    assert_eq!(o.register(4, RegSpace::Sh, 5), Some(2));
    assert_eq!(o.register(4, RegSpace::Context, 6), Some(3));
    assert_eq!(o.register(usize::MAX, RegSpace::Context, 6), Some(3));
}

/// A frame of `draws` dispatches, each preceded by four user-data writes:
/// the index holds exactly one entry per written value, with no per-dispatch
/// growth beyond it, at three sizes.
#[test]
fn index_size_is_linear_in_register_values() {
    for draws in [1_000, 4_000, 16_000] {
        let mut d = empty();
        set(&mut d, RegSpace::Sh, reg::COMPUTE_PGM_RSRC1, &[0, rsrc2(4)]);
        for i in 0..draws {
            set(
                &mut d,
                RegSpace::Sh,
                reg::COMPUTE_USER_DATA_0,
                &[i, i + 1, i + 2, i + 3],
            );
            push(&mut d, dispatch());
        }
        let start = std::time::Instant::now();
        let o = Ordered::new(&d).unwrap();
        let built = start.elapsed();
        assert_eq!(o.history.len(), 2 + 4 * draws as usize);
        assert_eq!(o.keys.len(), 6);
        assert_eq!(o.starts.len(), 7);
        let start = std::time::Instant::now();
        for (i, command) in (2..d.commands.len()).step_by(2).enumerate() {
            let launch = o.compute_launch(command).unwrap();
            assert_eq!(launch.user_data()[3], i as u32 + 3);
        }
        eprintln!(
            "{draws} dispatches: index {built:?}, launches {:?}",
            start.elapsed()
        );
    }
}
