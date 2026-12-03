// SPDX-License-Identifier: GPL-2.0-only

//! Quad-wave (#8 WP4b, `docs/WAVE_LOWERING.md`): each pixel quad is one guest
//! wave of four lanes. The authored quad programs of
//! `nw_shader::testing::quad_waves` run on the interpreter as one four-lane
//! wave per quad, against results computed here from the pixel positions
//! alone, for every pattern of helper pixels; and they lower to Quad-wave
//! modules.

use nw_shader::ssa::{Op, Stage};
use nw_shader::testing::quad_waves::{self, QuadProgram, pixel, run_quad, spill_lane};
use nw_shader::wave::WaveLowering;

/// Quads whose top-left pixels are these, with different conditions,
/// trip counts and keys.
const QUADS: [(u32, u32); 5] = [(0, 0), (6, 10), (2, 4), (30, 6), (12, 2)];

/// A quad's pixels and which of them are live (not helpers).
struct Quad {
    x: [u32; 4],
    y: [u32; 4],
    live: [bool; 4],
}

impl Quad {
    fn new(x: u32, y: u32, helpers: [bool; 4]) -> Self {
        let at = |k: u32| pixel(x, y, k);
        Quad {
            x: std::array::from_fn(|k| at(k as u32).0),
            y: std::array::from_fn(|k| at(k as u32).1),
            live: helpers.map(|h| !h),
        }
    }

    fn id(&self, k: usize) -> u32 {
        self.y[k] << 16 | self.x[k]
    }

    fn first_live(&self) -> usize {
        self.live.iter().position(|&l| l).unwrap()
    }

    /// The lanes where bit 1 of x + y is set, among the live ones.
    fn condition(&self) -> u32 {
        (0..4)
            .filter(|&k| self.live[k] && (self.x[k] + self.y[k]) & 2 != 0)
            .fold(0, |m, k| m | 1 << k)
    }

    /// What lane `k` writes to target 0 under `program`, a live lane.
    fn expected(&self, program: &str, wave: u32, k: usize) -> [u32; 4] {
        let id = self.id(k);
        let (x, y) = (self.x[k], self.y[k]);
        match program {
            // Neighbours in whole-quad mode; the diagonal one live only.
            "derivatives" => [
                self.id(k ^ 1),
                self.id(k ^ 2),
                self.id(0),
                if self.live[3 - k] {
                    self.id(3 - k)
                } else {
                    0x77
                },
            ],
            "ballots" => {
                let mask = self.condition();
                let first = if mask == 0 {
                    0xFF
                } else {
                    mask.trailing_zeros()
                };
                [
                    (mask & ((1 << k) - 1)).count_ones(),
                    mask.count_ones() | first << 8 | u32::from(mask != 0) << 16,
                    self.id(self.first_live()),
                    self.id(2),
                ]
            }
            "branches" => {
                let mask = self.condition();
                let then = if mask & 1 << k != 0 {
                    let other = k ^ 1;
                    let read = if mask & 1 << other != 0 {
                        self.id(other)
                    } else {
                        0
                    };
                    read + mask.count_ones()
                } else {
                    0
                };
                let trips: [u32; 4] =
                    std::array::from_fn(|j| ((self.x[j] >> 1) + (self.y[j] >> 1) + self.x[j]) & 3);
                let mut sum = 0;
                for turn in 1..=trips[k] {
                    let active = |j: usize| self.live[j] && trips[j] >= turn;
                    let neighbour = if active(k ^ 2) { turn } else { 0 };
                    sum += neighbour + (0..4).filter(|&j| active(j)).count() as u32;
                }
                [then, trips[k], sum, trips[k]]
            }
            "waterfall" => {
                let keys: [u32; 4] = std::array::from_fn(|j| (self.x[j] + self.y[j]) & 3);
                let mut left: Vec<usize> = (0..4).filter(|&j| self.live[j]).collect();
                let (mut turn, mut mine) = (0, 0);
                while let Some(&first) = left.first() {
                    let key = keys[first];
                    if keys[k] == key {
                        mine = key + 16 * turn;
                    }
                    left.retain(|&j| keys[j] != key);
                    turn += 1;
                }
                [mine, turn, keys[k], id]
            }
            "spill" => [self.id(self.first_live()), id, y, x],
            "lane-two" => [self.id(2), self.x[3] + self.y[3], id, x + y],
            "absent-lane" => [0, id, id, id],
            "helper-absent" => [id, id, 4 * k as u32, k as u32],
            "wqm-export" => [id, x, y, id],
            _ => panic!("no model for {program} (wave{wave})"),
        }
    }
}

/// Every pattern of helpers that leaves a live pixel in the quad.
fn helper_patterns() -> impl Iterator<Item = [bool; 4]> {
    (0..15u32).map(|bits| std::array::from_fn(|k| bits & 1 << k != 0))
}

#[test]
fn quad_programs_match_their_models_for_every_helper_pattern() {
    for wave in [32, 64] {
        for program in quad_waves::all() {
            let f = quad_waves::compile(&program, wave).unwrap();
            for &(x, y) in &QUADS {
                for helpers in helper_patterns() {
                    let quad = Quad::new(x, y, helpers);
                    let got = run_quad(&f, x, y, helpers).unwrap();
                    for (k, written) in got.iter().enumerate() {
                        let expected = quad.live[k].then(|| quad.expected(program.name, wave, k));
                        assert_eq!(
                            *written, expected,
                            "{} wave{wave} quad ({x}, {y}) helpers {helpers:?} lane {k}",
                            program.name
                        );
                    }
                }
            }
        }
    }
}

/// The models differ between quads and helper patterns: the programs
/// observe both.
#[test]
fn the_models_depend_on_the_quad_and_its_helpers() {
    let programs = ["derivatives", "ballots", "branches", "waterfall"];
    for program in programs {
        let results: std::collections::HashSet<_> = QUADS
            .iter()
            .flat_map(|&(x, y)| {
                helper_patterns().map(move |helpers| {
                    let quad = Quad::new(x, y, helpers);
                    (0..4)
                        .map(|k| quad.live[k].then(|| quad.expected(program, 64, k)[0..2].to_vec()))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        assert!(results.len() > QUADS.len(), "{program}: {}", results.len());
    }
}

/// Whether `f` reads a lane past the quad, by a constant lane.
fn reads_past_the_quad(f: &nw_shader::ssa::Function) -> bool {
    f.values.iter().any(|v| {
        v.block.is_some()
            && matches!(v.op, Op::ReadLane | Op::Shuffle)
            && f.as_const(v.args[1]).is_some_and(|lane| lane >= 4)
    })
}

/// The spill to a lane past the quad is forwarded by the optimizer: no read
/// of that lane is left, so the module reads no absent lane.
#[test]
fn a_spill_past_the_quad_leaves_no_lane_read() {
    let program = quad_waves::all()
        .into_iter()
        .find(|p| p.name == "spill")
        .unwrap();
    for wave in [32, 64] {
        assert!(spill_lane(wave) >= 4);
        let f = quad_waves::compile(&program, wave).unwrap();
        assert!(!reads_past_the_quad(&f), "wave{wave}");
    }
    // A read of an absent lane is kept.
    let absent = quad_waves::all()
        .into_iter()
        .find(|p| p.name == "absent-lane")
        .unwrap();
    assert!(reads_past_the_quad(
        &quad_waves::compile(&absent, 64).unwrap()
    ));
}

/// SPIR-V words of `module`: (opcode, operands) per instruction.
fn instructions(module: &nw_shader::spirv::Module) -> Vec<(u16, Vec<u32>)> {
    let words: Vec<u32> = module
        .bytes()
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    let mut out = Vec::new();
    let mut at = 5;
    while at < words.len() {
        let count = (words[at] >> 16) as usize;
        out.push((words[at] as u16, words[at + 1..at + count].to_vec()));
        at += count;
    }
    out
}

fn program(name: &str) -> QuadProgram {
    quad_waves::all()
        .into_iter()
        .find(|p| p.name == name)
        .unwrap()
}

/// Each program lowers to a Quad-wave pixel module that requires full quads
/// and quad derivatives, reads `HelperInvocation` (Volatile), and does not
/// depend on the host subgroup's size.
#[test]
fn quad_programs_lower_to_quad_wave_modules() {
    const CAPABILITY: u16 = 17;
    const EXECUTION_MODE: u16 = 16;
    const EXTENSION: u16 = 10;
    const DECORATE: u16 = 71;
    const BUILT_IN: u32 = 11;
    const VOLATILE: u32 = 21;
    const HELPER_INVOCATION: u32 = 23;
    const SUBGROUP_SIZE: u32 = 36;
    for wave in [32, 64] {
        for p in quad_waves::all() {
            let module = quad_waves::module(&p, wave).unwrap();
            let i = module.interface();
            assert_eq!(i.stage, Stage::Pixel);
            assert_eq!(i.wave_lowering, Some(WaveLowering::QuadWave));
            let targets = if p.name == "wqm-export" { 0b11 } else { 1 };
            assert_eq!((i.params, i.targets, i.barycentric), (0, targets, false));
            let code = instructions(&module);
            let has = |opcode: u16, operands: &[u32]| {
                code.iter()
                    .any(|(o, args)| *o == opcode && args.ends_with(operands))
            };
            for capability in [61, 68, 5087] {
                assert!(has(CAPABILITY, &[capability]), "{} {capability}", p.name);
            }
            for mode in [5088, 5089, 6023] {
                assert!(has(EXECUTION_MODE, &[mode]), "{} {mode}", p.name);
            }
            let quad_control: Vec<u32> = b"SPV_KHR_quad_control\0\0\0\0"
                .chunks(4)
                .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
                .collect();
            assert!(
                code.iter()
                    .any(|(o, args)| *o == EXTENSION && *args == quad_control)
            );
            let helper = code
                .iter()
                .find(|(o, args)| *o == DECORATE && args[1..] == [BUILT_IN, HELPER_INVOCATION])
                .map(|(_, args)| args[0])
                .expect("HelperInvocation");
            assert!(
                code.contains(&(DECORATE, vec![helper, VOLATILE])),
                "{}",
                p.name
            );
            assert!(!has(DECORATE, &[BUILT_IN, SUBGROUP_SIZE]), "{}", p.name);
        }
    }
    // The model's names are the programs'.
    assert_eq!(program("derivatives").status, 0);
    assert_eq!(
        program("absent-lane").status,
        nw_shader::spirv::status::ABSENT_LANE
    );
}

/// A function translated for a pixel wave starts with EXEC = the live
/// pixels: a quad whose only live pixel is lane 3 runs as such, and the
/// default pixel options say so.
#[test]
fn pixel_waves_start_with_the_live_pixels() {
    use nw_shader::ssa::SystemValue;
    use nw_shader::translate::{InitialExec, TranslateOptions};
    assert_eq!(
        TranslateOptions::with_user_data(64, Stage::Pixel, 0).initial_exec,
        InitialExec::NotSystem(SystemValue::HelperInvocation)
    );
    for stage in [Stage::Vertex, Stage::Compute] {
        assert_eq!(
            TranslateOptions::with_user_data(64, stage, 0).initial_exec,
            InitialExec::All
        );
    }
    let f = quad_waves::compile(&program("ballots"), 64).unwrap();
    let got = run_quad(&f, 0, 0, [true, true, true, false]).unwrap();
    // The first live lane is lane 3, (1, 1).
    assert_eq!(got[3].unwrap()[2], 1 << 16 | 1);
}

/// A pixel function whose EXEC starts with every lane, helpers included, is
/// refused: under Quad-wave its helpers would join its ballots.
#[test]
fn a_pixel_function_must_start_with_the_live_pixels() {
    use nw_shader::spirv::{self, Error};
    use nw_shader::testing::compile_planned;
    use nw_shader::translate::InitialExec;
    let program = program("ballots");
    for wave in [32, 64] {
        let mut options = quad_waves::options(wave);
        let (function, plan) =
            compile_planned(&(program.code)(wave), quad_waves::CODE_ADDRESS, &options).unwrap();
        assert!(function.live_pixel_exec);
        assert!(spirv::emit_pixel(&function, &plan).is_ok());
        options.initial_exec = InitialExec::All;
        let (function, plan) =
            compile_planned(&(program.code)(wave), quad_waves::CODE_ADDRESS, &options).unwrap();
        assert!(!function.live_pixel_exec);
        assert_eq!(
            spirv::emit_pixel(&function, &plan).unwrap_err(),
            Error::PixelExec
        );
    }
}
