//! Authored guest draws executed in command order on Vulkan (#142): a
//! graphics command buffer sets the NGG passthrough and pixel state, draws
//! triangles with authored programs into a linear 8-bit target and flips
//! it, and the pixels are compared exactly, with every float converted to
//! UNORM8 by the documented rule. Everything outside the modelled shape is
//! refused. Run with the validation layer (including
//! synchronization validation); any message fails the batch.

use nw_gpu::authoring::*;
use nw_gpu::decode::{Queue, decode};
use nw_gpu::ordered::LaunchError;
use nw_memory::{ByteRange, GuestVa, Memory, Protection};
use nw_shader::testing::{asm::*, buffer_descriptor};
use nw_vulkan::provider::{Attributes, PixelFormat, Provider};
use nw_vulkan::schedule::{Error as ScheduleError, Scheduler};
use nw_vulkan::submission::{Error, Executor, Report};

const VERTEX: u64 = 0x30_0000_0000;
const PIXEL: u64 = 0x30_0001_0000;
const COMMANDS: u64 = 0x30_0002_0000;
const TARGET: u64 = 0x30_0010_0000;
const POSITIONS: u64 = 0x30_0020_0000;
const INDICES: u64 = 0x30_0030_0000;
/// A display-sized target, up to 3840x2160.
const LARGE: u64 = 0x31_0000_0000;
const LARGE_BYTES: usize = 3840 * 2160 * 4;
const WIDTH: u32 = 64;
const HEIGHT: u32 = 16;
const PIXELS: usize = (WIDTH * HEIGHT) as usize;
/// Bytes a pixel the draw does not cover keeps.
const SENTINEL: u32 = 0x5A5A_5A5A;

/// The rectangle the draws cover: pixels x < 32, y < 8. Its corners in
/// clip space (the viewport maps x -1..1 to 0..64 and y 1..-1 to 0..16):
/// (0, 0), (32, 0), (32, 8) and (0, 8) on the target.
const CORNERS: [[f32; 4]; 4] = [
    [-1.0, 1.0, 0.5, 1.0],
    [0.0, 1.0, 0.5, 1.0],
    [0.0, 0.0, 0.5, 1.0],
    [-1.0, 0.0, 0.5, 1.0],
];
/// Two triangles, both clockwise on the target (y down).
const TRIANGLES: [usize; 6] = [0, 1, 2, 0, 2, 3];

/// The NGG passthrough vertex program, wave64: the guest prologue (the
/// primitive export of v0 the host drops), the position of vertex v5 from
/// the buffer whose V# is s[8:11], and param 0 from s12..s15.
fn vertex_program() -> Vec<u32> {
    let mut code = nw_shader::testing::vertex_waves::prologue();
    for c in 0..4 {
        // buffer_load_dword v(10 + c), v5, s[8:11], idxen offset:4c
        code.extend(mubuf(
            OP_BUFFER_LOAD_DWORD,
            10 + c,
            5,
            2,
            inline_u32(0),
            4 * c,
            true,
            false,
            false,
        ));
    }
    code.push(sopp(0x0C, 0)); // s_waitcnt 0
    for c in 0..4 {
        code.push(vop1(OP_V_MOV_B32, 14 + c, 12 + c)); // v_mov_b32 v(14 + c), s(12 + c)
    }
    code.extend(exp(12, 0xF, [10, 11, 12, 13], true, false)); // pos0
    code.extend(exp(32, 0xF, [14, 15, 16, 17], false, false)); // param0
    code.push(S_ENDPGM);
    code
}

/// The pixel program: M0 from the primitive mask in s0 (as guest programs
/// do before interpolating), param 0's x interpolated with the perspective
/// barycentrics in v0 and v1 and its other channels moved flat, exported
/// to color target 0 with DONE and VM.
fn pixel_program() -> Vec<u32> {
    let mut code = vec![
        s_mov_b32(M0, 0),
        v_interp(0, 2, 0, 0, 0), // v_interp_p1_f32 v2, v0, attr0.x
        v_interp(1, 2, 1, 0, 0), // v_interp_p2_f32 v2, v1, attr0.x
    ];
    for c in 1..4 {
        code.push(v_interp_mov(2 + c, 2, 0, c)); // v_interp_mov_f32 P0
    }
    code.extend(exp(0, 0xF, [2, 3, 4, 5], true, true));
    code.push(S_ENDPGM);
    code
}

fn bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn read(m: &Memory, address: u64, words: usize) -> Vec<u32> {
    let mut b = vec![0; words * 4];
    m.read_exact(GuestVa(address), &mut b).unwrap();
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .collect()
}

/// Separate backings for each program, the commands, the target, the
/// positions and the indices.
fn memory() -> Memory {
    memory_with(8 << 20, &[])
}

/// [`memory`] with a `limit` and `more` backings.
fn memory_with(limit: usize, more: &[(u64, usize)]) -> Memory {
    let m = Memory::new(limit);
    let fixed = [
        (VERTEX, 4096),
        (PIXEL, 4096),
        (COMMANDS, 64 * 1024),
        (TARGET, PIXELS * 4),
        (POSITIONS, 4096),
        (INDICES, 4096),
    ];
    for &(base, size) in fixed.iter().chain(more) {
        let b = m.allocate(size).unwrap();
        m.map(
            ByteRange::new(GuestVa(base), size as u64).unwrap(),
            b,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    }
    m.write_exact(GuestVa(VERTEX), &bytes(&vertex_program()))
        .unwrap();
    m.write_exact(GuestVa(PIXEL), &bytes(&pixel_program()))
        .unwrap();
    // Six positions for non-indexed draws, then the four corners.
    let corners: Vec<u32> = CORNERS.iter().flat_map(|c| c.map(f32::to_bits)).collect();
    m.write_exact(GuestVa(POSITIONS), &bytes(&listed_positions()))
        .unwrap();
    m.write_exact(GuestVa(POSITIONS + 0x100), &bytes(&corners))
        .unwrap();
    m
}

/// The positions of the six listed vertices.
fn listed_positions() -> Vec<u32> {
    TRIANGLES
        .iter()
        .flat_map(|&i| CORNERS[i].map(f32::to_bits))
        .collect()
}

fn clear_target(m: &Memory) {
    m.write_exact(GuestVa(TARGET), &bytes(&[SENTINEL; PIXELS]))
        .unwrap();
}

/// The draw state: positions from `positions` (`records` of them), param
/// 0 `color`, `cull` in `PA_SU_SC_MODE_CNTL`.
fn setup(positions: u64, records: u32, color: [f32; 4], cull: u32, bgra: bool) -> DrawSetup {
    let v = buffer_descriptor(positions, 16, records, 0x1101_6FAC);
    DrawSetup {
        vertex: VERTEX,
        pixel: PIXEL,
        target: TARGET,
        width: WIDTH,
        height: HEIGHT,
        bgra,
        wave32: false,
        interpolants: 1,
        // PERSP_CENTER_ENA.
        inputs: 1 << 1,
        vertex_user_data: [&v[..], &color.map(f32::to_bits)[..]].concat(),
        pixel_user_data: Vec::new(),
        instance_index: false,
        cull,
    }
}

/// `color` drawn with six listed vertices and `instances` instances.
fn listed(color: [f32; 4], cull: u32, bgra: bool, instances: u32) -> Vec<u32> {
    [
        draw_state(&setup(POSITIONS, 6, color, cull, bgra)),
        num_instances(instances),
        draw_auto(6),
    ]
    .concat()
}

/// `color` drawn from the four corners through six indices, 32-bit when
/// `wide`.
fn indexed(color: [f32; 4], wide: bool) -> Vec<u32> {
    [
        draw_state(&setup(POSITIONS + 0x100, 4, color, 0, false)),
        num_instances(1),
        index_type(u32::from(wide)),
        draw_indexed(INDICES, 6),
    ]
    .concat()
}

/// The draw of `setup` with the generic scissor's top-left at `(x, y)`
/// (window offset disabled).
fn scissored_draw(setup: &DrawSetup, (x, y): (u32, u32)) -> Vec<u32> {
    use nw_gpu::decode::RegSpace;
    use nw_gpu::graphics::reg;
    let tl = x | y << 16 | 1 << 31;
    [
        draw_state(setup),
        set_registers(&[(RegSpace::Context, reg::PA_SC_GENERIC_SCISSOR_TL, tl)]),
        num_instances(1),
        draw_auto(6),
    ]
    .concat()
}

/// `color` drawn with the generic scissor's top-left at `at`.
fn scissored(color: [f32; 4], at: (u32, u32)) -> Vec<u32> {
    scissored_draw(&setup(POSITIONS, 6, color, 0, false), at)
}

fn write_indices(m: &Memory, wide: bool) {
    let b: Vec<u8> = if wide {
        TRIANGLES
            .iter()
            .flat_map(|&i| (i as u32).to_le_bytes())
            .collect()
    } else {
        TRIANGLES
            .iter()
            .flat_map(|&i| (i as u16).to_le_bytes())
            .collect()
    };
    m.write_exact(GuestVa(INDICES), &b).unwrap();
}

fn decode_graphics(m: &Memory, words: &[u32]) -> nw_gpu::decode::Decoded {
    m.write_exact(GuestVa(COMMANDS), &bytes(words)).unwrap();
    decode(m, Queue::Graphics, GuestVa(COMMANDS), words.len() as u32).unwrap()
}

/// The target after `pixel` was written over the covered rectangle.
fn expected(pixel: u32) -> Vec<u32> {
    (0..PIXELS)
        .map(|i| {
            let (x, y) = (i as u32 % WIDTH, i as u32 / WIDTH);
            if x < 32 && y < 8 { pixel } else { SENTINEL }
        })
        .collect()
}

/// Every device whose scheduler opens, as (index, scheduler).
fn schedulers(m: &Memory) -> Vec<(usize, Scheduler)> {
    let n = nw_vulkan::discover().unwrap().len();
    let found: Vec<_> = (0..n)
        .filter_map(|i| {
            Scheduler::new(m.clone(), i, 8, 64 << 20)
                .ok()
                .map(|s| (i, s))
        })
        .collect();
    assert!(!found.is_empty(), "no device opened a scheduler");
    found
}

/// Whether `result` says the device cannot run guest draws at all.
fn unsupported(result: &Result<Report, Error>) -> bool {
    result.as_ref().err().is_some_and(cannot_draw)
}

fn cannot_draw(error: &Error) -> bool {
    matches!(
        error,
        Error::Wave { .. }
            | Error::Schedule {
                error: ScheduleError::Unsupported,
                ..
            }
    )
}

const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
/// Clamped by the UNORM conversion: red, opaque.
const LOUD_RED: [f32; 4] = [2.0, -1.0, -0.0, f32::INFINITY];
const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
const RGBA_RED: u32 = 0xFF00_00FF;
const BGRA_RED: u32 = 0xFFFF_0000;
const RGBA_GREEN: u32 = 0xFF00_FF00;

/// Listed and indexed draws (16- and 32-bit), instancing, RGBA and BGRA
/// targets, the UNORM clamp of out-of-range colors, a scissor away from the
/// origin and every cull and face combination give the exact expected
/// pixels, and pixels the draw does not cover keep their bytes.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn guest_draws_write_exactly_the_covered_pixels() {
    let m = memory();
    let mut ran = 0;
    for (device, mut scheduler) in schedulers(&m) {
        let mut executor = Executor::new(scheduler.device_waves());
        let untouched = vec![SENTINEL; PIXELS];
        let mut cases: Vec<(&str, Vec<u32>, Vec<u32>)> = vec![
            ("listed", listed(RED, 0, false, 1), expected(RGBA_RED)),
            ("bgra", listed(RED, 0, true, 1), expected(BGRA_RED)),
            ("clamped", listed(LOUD_RED, 0, false, 1), expected(RGBA_RED)),
            (
                "instanced",
                listed(GREEN, 0, false, 2),
                expected(RGBA_GREEN),
            ),
            (
                "no instances",
                listed(GREEN, 0, false, 0),
                untouched.clone(),
            ),
            // PA_SU_SC_MODE_CNTL: CULL_FRONT 1, CULL_BACK 2, FACE (CW) 4.
            ("cull back ccw", listed(RED, 2, false, 1), untouched.clone()),
            (
                "cull front ccw",
                listed(RED, 1, false, 1),
                expected(RGBA_RED),
            ),
            (
                "cull back cw",
                listed(RED, 2 | 4, false, 1),
                expected(RGBA_RED),
            ),
            (
                "cull front cw",
                listed(RED, 1 | 4, false, 1),
                untouched.clone(),
            ),
        ];
        // Only x 16..32 and y 4..8 of the rectangle are inside the scissor.
        let mut clipped = untouched.clone();
        for y in 4..8 {
            clipped[y * WIDTH as usize + 16..y * WIDTH as usize + 32].fill(RGBA_RED);
        }
        cases.push(("scissored", scissored(RED, (16, 4)), clipped));
        // An empty scissor draws nothing (its vertex program still runs,
        // over a 1x1 render area, and no resolve is recorded); the draw
        // after it in the batch reuses the images.
        let empty = [scissored(RED, (0, HEIGHT)), listed(GREEN, 0, false, 1)].concat();
        cases.push(("empty scissor", empty, expected(RGBA_GREEN)));
        // Reusing the images must clear prior coverage even when the next
        // draw covers no fragments. Guest bytes from the first draw survive.
        for (name, second) in [
            ("culled reuse", listed(GREEN, 3, false, 1)),
            ("zero-instance reuse", listed(GREEN, 0, false, 0)),
        ] {
            cases.push((
                name,
                [listed(RED, 0, false, 1), second].concat(),
                expected(RGBA_RED),
            ));
        }
        for wide in [false, true] {
            let name = if wide { "indexed32" } else { "indexed16" };
            cases.push((name, indexed(GREEN, wide), expected(RGBA_GREEN)));
        }
        let mut skipped = false;
        for (name, words, pixels) in cases {
            clear_target(&m);
            write_indices(&m, name == "indexed32");
            let decoded = decode_graphics(&m, &words);
            let result = executor.execute(&mut scheduler, &decoded);
            if unsupported(&result) {
                eprintln!("device {device}: skipped ({result:?})");
                skipped = true;
                break;
            }
            let report = result.unwrap_or_else(|e| panic!("device {device} {name}: {e:?}"));
            if matches!(
                name,
                "empty scissor" | "culled reuse" | "zero-instance reuse"
            ) {
                assert_eq!(
                    (report.draws, report.tokens.len()),
                    (2, 1),
                    "device {device}"
                );
            } else {
                assert_eq!(report.draws, 1, "device {device} {name}");
            }
            assert_eq!(read(&m, TARGET, PIXELS), pixels, "device {device} {name}");
            assert!(
                scheduler.validation_messages().is_empty(),
                "device {device} {name}: {:?}",
                scheduler.validation_messages()
            );
        }
        if skipped {
            continue;
        }
        // One translation per program, reused by every draw.
        assert_eq!(executor.cache().statistics().misses, 2, "device {device}");
        scheduler.finish().unwrap();
        assert_eq!(scheduler.retained_device_objects(), 0, "batch retired");
        eprintln!("device {device}: passed");
        ran += 1;
    }
    assert!(ran > 0, "no device ran a guest draw");
}

/// Decision: draws run in command order with the writes around them. A
/// write before the draw is overdrawn, a second draw overdraws the first,
/// and a write after both lands on top; then a flip in the same command
/// buffer shows exactly those bytes.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn draws_run_in_command_order_and_a_later_flip_presents_them() {
    let m = memory();
    let mut ran = 0;
    let n = nw_vulkan::discover().unwrap().len();
    for device in 0..n {
        let Ok(scheduler) = Scheduler::new(m.clone(), device, 8, 64 << 20) else {
            continue;
        };
        let mut p = Provider::new(scheduler);
        let display = p.open_display().unwrap();
        let attributes = Attributes {
            width: WIDTH,
            height: HEIGHT,
            pitch: WIDTH,
            format: PixelFormat::Rgba8,
        };
        p.register_buffer(display, 0, GuestVa(TARGET), attributes)
            .unwrap();
        clear_target(&m);
        // Zero positions and indices draw nothing: the draws must read
        // what the commands before them write, in the same batch.
        let positions = listed_positions();
        m.write_exact(GuestVa(POSITIONS), &bytes(&vec![0; positions.len()]))
            .unwrap();
        m.write_exact(GuestVa(INDICES), &[0; 12]).unwrap();
        let flip = nw_gpu::builder::Flip {
            display,
            index: 0,
            mode: 8,
            argument: 7,
        };
        let indices: Vec<u32> = TRIANGLES
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[a, b]| a as u32 | (b as u32) << 16)
            .collect();
        let words = [
            write_data(TARGET, &[1, 2]),
            write_data(POSITIONS, &positions),
            listed(RED, 0, false, 1),
            write_data(INDICES, &indices),
            indexed(GREEN, false),
            write_data(TARGET + 4, &[3]),
            flip.encode().to_vec(),
            write_data(TARGET + 8, &[4]),
        ]
        .concat();
        m.write_exact(GuestVa(COMMANDS), &bytes(&words)).unwrap();
        let (id, report) = match p.submit(Queue::Graphics, GuestVa(COMMANDS), words.len() as u32) {
            Ok(done) => done,
            Err(nw_vulkan::provider::Error::Execute(e)) if cannot_draw(&e) => {
                eprintln!("device {device}: skipped ({e:?})");
                continue;
            }
            Err(e) => panic!("device {device}: {e:?}"),
        };
        assert_eq!(report.draws, 2);
        assert_eq!(report.flips.len(), 1);
        let mut pixels = expected(RGBA_GREEN);
        pixels[1] = 3;
        pixels[2] = 4;
        assert_eq!(read(&m, TARGET, PIXELS), pixels, "device {device}");
        let shown = p.flip_status(display).unwrap().1.unwrap();
        assert_eq!((shown.argument, shown.after), (7, id));
        assert!(p.scheduler().validation_messages().is_empty());
        p.scheduler().finish().unwrap();
        eprintln!("device {device}: passed");
        ran += 1;
    }
    assert!(ran > 0, "no device ran a guest draw");
}

/// Decision: one batch publishes whole, so a concurrent reader of the
/// target sees either the frame before or the frame after, 100 times, and
/// the last of two draws always wins.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn concurrent_readers_see_whole_frames_in_command_order() {
    use nw_memory::Error as MemoryError;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    struct StopReader<'a>(&'a AtomicBool);
    impl Drop for StopReader<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let m = memory();
    let target = m
        .resolve(ByteRange::new(GuestVa(TARGET), (PIXELS * 4) as u64).unwrap())
        .unwrap();
    let mut ran = 0;
    for (device, mut scheduler) in schedulers(&m) {
        let mut executor = Executor::new(scheduler.device_waves());
        clear_target(&m);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_reader = StopReader(&stop);
        let read_gate = Arc::new(Mutex::new(()));
        let reader = {
            let (m, stop, read_gate) = (m.clone(), stop.clone(), read_gate.clone());
            std::thread::spawn(move || {
                let mut seen = 0usize;
                while !stop.load(Ordering::Acquire) {
                    let mut b = vec![0; PIXELS * 4];
                    let result = {
                        let _read = read_gate.lock().unwrap();
                        m.read_exact(GuestVa(TARGET), &mut b)
                    };
                    match result {
                        Ok(()) => {}
                        Err(MemoryError::Busy) => continue,
                        Err(error) => panic!("read failed: {error:?}"),
                    }
                    let words: Vec<u32> = b
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|w| u32::from_le_bytes(*w))
                        .collect();
                    // `expected(SENTINEL)` is the cleared target.
                    let whole = [SENTINEL, RGBA_RED, RGBA_GREEN]
                        .into_iter()
                        .any(|c| words == expected(c));
                    assert!(whole, "a torn frame");
                    seen += 1;
                }
                seen
            })
        };
        let mut skipped = false;
        let mut refused_admissions = 0;
        for k in 0..100 {
            let (first, last, pixel) = if k % 2 == 0 {
                (GREEN, RED, RGBA_RED)
            } else {
                (RED, GREEN, RGBA_GREEN)
            };
            let words = [listed(first, 0, false, 1), listed(last, 0, false, 1)].concat();
            let decoded = decode_graphics(&m, &words);
            // Hold one read through the first admission to exercise the
            // nonblocking ownership collision regardless of thread timing.
            let held_read = (k == 0).then(|| m.try_lease_read(target).unwrap());
            let before = scheduler.stats();
            let result = executor.execute(&mut scheduler, &decoded);
            drop(held_read);
            let result = if matches!(
                &result,
                Err(Error::Schedule {
                    error: ScheduleError::Memory(MemoryError::Busy),
                    ..
                })
            ) {
                // A concurrent CPU reader may prevent publication admission.
                // Only retry when no earlier work was scheduled or published,
                // even uncertainly, and no canonical publication remains.
                let _pause_reader = read_gate.lock().unwrap();
                assert_eq!(scheduler.stats(), before);
                assert_eq!(m.pending_operations(), Ok(0));
                refused_admissions += 1;
                executor.execute(&mut scheduler, &decoded)
            } else {
                result
            };
            if unsupported(&result) {
                skipped = true;
                break;
            }
            result.unwrap_or_else(|e| panic!("device {device} frame {k}: {e:?}"));
            assert_eq!(read(&m, TARGET, PIXELS), expected(pixel), "frame {k}");
        }
        drop(stop_reader);
        let seen = reader.join().unwrap();
        if skipped {
            eprintln!("device {device}: skipped");
            continue;
        }
        assert!(seen > 0);
        assert!(
            refused_admissions > 0,
            "the held reader refused an admission"
        );
        assert!(scheduler.validation_messages().is_empty());
        scheduler.finish().unwrap();
        eprintln!("device {device}: passed, {seen} reads");
        ran += 1;
    }
    assert!(ran > 0, "no device ran a guest draw");
}

/// Decision: what the host cannot reproduce exactly is refused by name,
/// after the commands before it publish, and leaves the target alone.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn draws_outside_the_modelled_shape_are_refused() {
    let m = memory();
    let mut ran = 0;
    for (device, mut scheduler) in schedulers(&m) {
        let mut executor = Executor::new(scheduler.device_waves());
        clear_target(&m);
        let decoded = decode_graphics(&m, &listed(RED, 0, false, 1));
        let result = executor.execute(&mut scheduler, &decoded);
        if unsupported(&result) {
            eprintln!("device {device}: skipped");
            continue;
        }
        result.unwrap();
        clear_target(&m);
        let last = |d: &nw_gpu::decode::Decoded| d.commands.len() - 1;

        // 8-bit indices.
        let mut words = indexed(GREEN, false);
        let at = words.len() - 6 - 2;
        words.splice(at.., [index_type(2), draw_indexed(INDICES, 6)].concat());
        let decoded = decode_graphics(&m, &[write_data(TARGET, &[9]), words].concat());
        assert_eq!(
            executor.execute(&mut scheduler, &decoded),
            Err(Error::Launch {
                command: last(&decoded),
                error: LaunchError::Unsupported {
                    field: "8-bit indices"
                }
            })
        );
        assert_eq!(read(&m, TARGET, 1), [9], "the write before it ran");
        clear_target(&m);

        // A triangle list that ends mid-triangle.
        let words = [
            draw_state(&setup(POSITIONS, 6, RED, 0, false)),
            num_instances(1),
            draw_auto(5),
        ]
        .concat();
        let decoded = decode_graphics(&m, &words);
        assert_eq!(
            executor.execute(&mut scheduler, &decoded),
            Err(Error::Unsupported {
                command: last(&decoded),
                what: "incomplete triangle"
            })
        );

        // The target is also a program buffer: exactly (one shared
        // binding), or in part.
        let aliased = |records| {
            let words = [
                draw_state(&setup(TARGET, records, RED, 0, false)),
                num_instances(1),
                draw_auto(6),
            ]
            .concat();
            decode_graphics(&m, &words)
        };
        let decoded = aliased(PIXELS as u32 / 4);
        assert_eq!(
            executor.execute(&mut scheduler, &decoded),
            Err(Error::Resources {
                command: last(&decoded),
                what: "color target bound as a program buffer"
            })
        );
        let decoded = aliased(6);
        assert_eq!(
            executor.execute(&mut scheduler, &decoded),
            Err(Error::Unsupported {
                command: last(&decoded),
                what: "overlapping or oversized ranges within one command"
            })
        );

        // A draw with no state at all.
        let decoded = decode_graphics(&m, &[num_instances(1), draw_auto(3)].concat());
        assert!(matches!(
            executor.execute(&mut scheduler, &decoded),
            Err(Error::Launch {
                error: LaunchError::MissingState { .. },
                ..
            })
        ));
        assert_eq!(read(&m, TARGET, PIXELS), vec![SENTINEL; PIXELS]);

        // And the executor still draws afterwards.
        let decoded = decode_graphics(&m, &listed(RED, 0, false, 1));
        executor.execute(&mut scheduler, &decoded).unwrap();
        assert_eq!(read(&m, TARGET, PIXELS), expected(RGBA_RED));
        assert!(scheduler.validation_messages().is_empty());
        scheduler.finish().unwrap();
        eprintln!("device {device}: passed");
        ran += 1;
    }
    assert!(ran > 0, "no device ran a guest draw");
}

/// Separate guest addresses cannot hide target feedback. Adjacent bytes
/// within the same backing remain a valid independent vertex resource.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn canonical_target_aliases_are_refused_but_adjacent_bytes_draw() {
    const ALIAS: u64 = 0x30_0040_0000;
    let mut rendered = 0;
    for offset in [0u64, 256, (PIXELS * 4) as u64] {
        let m = memory();
        let target_range = ByteRange::new(GuestVa(TARGET), (PIXELS * 4) as u64).unwrap();
        m.unmap(m.resolve(target_range).unwrap()).unwrap();
        let backing = m.allocate(8192).unwrap();
        m.map(target_range, backing, 0, Protection::ReadWrite)
            .unwrap();
        m.map(
            ByteRange::new(GuestVa(ALIAS), 96).unwrap(),
            backing,
            offset,
            Protection::ReadWrite,
        )
        .unwrap();
        for (device, mut scheduler) in schedulers(&m) {
            clear_target(&m);
            m.write_exact(GuestVa(ALIAS), &bytes(&listed_positions()))
                .unwrap();
            let before = read(&m, TARGET, PIXELS);
            let words = [
                draw_state(&setup(ALIAS, 6, RED, 0, false)),
                num_instances(1),
                draw_auto(6),
            ]
            .concat();
            let decoded = decode_graphics(&m, &words);
            let mut executor = Executor::new(scheduler.device_waves());
            let result = executor.execute(&mut scheduler, &decoded);
            if offset < (PIXELS * 4) as u64 {
                assert!(
                    matches!(
                        result,
                        Err(Error::Schedule {
                            error: ScheduleError::Invalid,
                            ..
                        })
                    ),
                    "device {device}, offset {offset}: {result:?}"
                );
                assert_eq!(
                    read(&m, TARGET, PIXELS),
                    before,
                    "rejected before publication"
                );
            } else if !unsupported(&result) {
                assert_eq!(result.unwrap().draws, 1);
                assert_eq!(read(&m, TARGET, PIXELS), expected(RGBA_RED));
                rendered += 1;
            }
            scheduler.finish().unwrap();
            assert!(scheduler.validation_messages().is_empty());
        }
    }
    assert!(
        rendered > 0,
        "no supported device rendered the disjoint case"
    );
}
/// Pin ER_TRI=0xA against the tested device's actual pixel-center boundary
/// behavior. This is hardware evidence for that device, not all vendors.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn pixel_center_edges_include_left_and_top_but_exclude_right_and_bottom() {
    let m = memory();
    // Move the existing rectangle by exactly half a pixel on each axis:
    // its boundary passes through sample centers, not pixel boundaries.
    let positions: Vec<u32> = TRIANGLES
        .iter()
        .flat_map(|&i| {
            let [x, y, z, w] = CORNERS[i];
            [x + 1.0 / WIDTH as f32, y - 1.0 / HEIGHT as f32, z, w].map(f32::to_bits)
        })
        .collect();
    m.write_exact(GuestVa(POSITIONS), &bytes(&positions))
        .unwrap();
    let mut ran = 0;
    for (device, mut scheduler) in schedulers(&m) {
        clear_target(&m);
        let decoded = decode_graphics(&m, &listed(RED, 0, false, 1));
        let mut executor = Executor::new(scheduler.device_waves());
        let result = executor.execute(&mut scheduler, &decoded);
        if !unsupported(&result) {
            assert_eq!(result.unwrap().draws, 1);
            assert_eq!(
                read(&m, TARGET, PIXELS),
                expected(RGBA_RED),
                "device {device}: left/top sample centers included, right/bottom excluded"
            );
            ran += 1;
        }
        scheduler.finish().unwrap();
        assert!(scheduler.validation_messages().is_empty());
    }
    assert!(ran > 0, "no supported device ran the boundary oracle");
}

/// Early work-limit refusal stops this command, while its already queued
/// prefix still publishes. It must not be classified as a submitted batch
/// failure, and no rejected draw should reach shader compilation.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn oversized_draw_refusal_publishes_the_earlier_command_prefix() {
    let m = memory();
    let marker = INDICES + 0x800;
    for (device, mut scheduler) in schedulers(&m) {
        for (vertices, instances) in [(3, 699_051), (6, 32_769)] {
            clear_target(&m);
            m.write_exact(GuestVa(marker), &[0; 4]).unwrap();
            let words = [
                write_data(marker, &[0xAB]),
                draw_state(&setup(POSITIONS, 6, RED, 0, false)),
                num_instances(instances),
                draw_auto(vertices),
            ]
            .concat();
            let decoded = decode_graphics(&m, &words);
            let mut executor = Executor::new(scheduler.device_waves());
            assert_eq!(
                executor.execute(&mut scheduler, &decoded),
                Err(Error::Unsupported {
                    command: decoded.commands.len() - 1,
                    what: "draw work limit",
                }),
                "device {device}, {vertices} vertices, {instances} instances"
            );
            assert_eq!(read(&m, marker, 1), [0xAB], "the earlier write published");
            assert_eq!(read(&m, TARGET, PIXELS), vec![SENTINEL; PIXELS]);
            assert_eq!(executor.cache().statistics().misses, 0);
        }
        scheduler.finish().unwrap();
        assert!(scheduler.validation_messages().is_empty());
    }
}

/// The UNORM8 byte of `f` by the rule `resolve.comp` implements
/// (`docs/GPU_SCHEDULING.md`, Guest draws), computed independently: NaN is
/// 0, other values clamp to [0, 1], and f * 255 (exact in f64, a 24-bit by
/// 8-bit product) rounds to nearest, ties to even.
fn unorm8(f: f32) -> u32 {
    if f.is_nan() {
        return 0;
    }
    (f64::from(f.clamp(0.0, 1.0)) * 255.0).round_ties_even() as u32
}

/// Boundary values of the float to UNORM8 conversion: every k/255 and every
/// (k + 1/2)/255 across the full output range with their neighbours one ulp
/// away, the one exact tie 0.5, the smallest value that is not 0, zeros,
/// denormals, infinities, NaNs and out-of-range values.
fn conversion_cases() -> Vec<f32> {
    let mut v = vec![
        0.5,
        1.0 / 510.0,
        1.0 / 512.0,
        1.0 / 256.0,
        0.0,
        -0.0,
        1.0,
        f32::from_bits(1),
        f32::from_bits(0x007F_FFFF),
        -f32::from_bits(1),
        f32::MIN_POSITIVE,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        f32::from_bits(0xFFC0_0000),
        f32::from_bits(0x7F80_0001),
        f32::MAX,
        -1.0,
        2.0,
    ];
    for k in 0u32..=255 {
        for center in [k as f32 / 255.0, (k as f32 + 0.5) / 255.0] {
            v.extend([center.next_down(), center, center.next_up()]);
        }
    }
    v
}

/// Decision: a covered pixel's float exports convert to UNORM8 by the
/// documented rule (D3D11 3.2.3.6, within Vulkan's conversion rules): NaN
/// gives 0, values clamp to [0, 1] and f * 255 rounds to nearest, exactly.
/// Each boundary value goes through a flat channel and is compared with the
/// independent f64 reference.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn float_colors_convert_to_unorm8_by_the_documented_rule() {
    let m = memory();
    let cases = conversion_cases();
    let mut ran = 0;
    for (device, mut scheduler) in schedulers(&m) {
        let mut executor = Executor::new(scheduler.device_waves());
        let mut skipped = false;
        // Channel 0 is interpolated, so it carries an exact 0; the flat
        // channels carry the cases, three a draw.
        for chunk in cases.chunks(3) {
            let mut color = [0.0; 4];
            for (c, &f) in color[1..].iter_mut().zip(chunk) {
                *c = f;
            }
            clear_target(&m);
            let decoded = decode_graphics(&m, &listed(color, 0, false, 1));
            let result = executor.execute(&mut scheduler, &decoded);
            if unsupported(&result) {
                skipped = true;
                break;
            }
            result.unwrap_or_else(|e| panic!("device {device} {chunk:?}: {e:?}"));
            let [_, g, b, a] = color.map(unorm8);
            let pixel = g << 8 | b << 16 | a << 24;
            let got = read(&m, TARGET, 1)[0];
            assert_eq!(
                got,
                pixel,
                "device {device}: {:?} gave {got:#010x}",
                chunk.iter().map(|f| f.to_bits()).collect::<Vec<_>>()
            );
        }
        if skipped {
            eprintln!("device {device}: skipped");
            continue;
        }
        assert!(scheduler.validation_messages().is_empty());
        scheduler.finish().unwrap();
        eprintln!("device {device}: passed, {} values", cases.len());
        ran += 1;
    }
    assert!(ran > 0, "no device ran a guest draw");
}

/// `color` drawn into the `width` by `height` target at `LARGE`, with the
/// generic scissor's top-left at `at`.
fn large(color: [f32; 4], (width, height): (u32, u32), at: (u32, u32)) -> Vec<u32> {
    let setup = DrawSetup {
        target: LARGE,
        width,
        height,
        ..setup(POSITIONS, 6, color, 0, false)
    };
    scissored_draw(&setup, at)
}

/// Decision: a draw target's size is limited by the batch's binding limit
/// and the scheduler's budget, not by a fixed pixel cap: the batch's draws
/// share one color and one depth image sized to their scissors, and the
/// resolve reads them directly. At 1024x1024, 1920x1080 and 3840x2160, a
/// second draw into the same target with an offset scissor reuses the
/// images in the same batch. A third draw into the small target joins that
/// batch only while it stays within 8 MiB (1024x1024): after a display-sized
/// target it starts a second batch. Every pixel of both targets is exact.
#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn display_sized_targets_are_drawn_exactly() {
    let m = memory_with(64 << 20, &[(LARGE, LARGE_BYTES)]);
    let mut ran = 0;
    let n = nw_vulkan::discover().unwrap().len();
    for device in 0..n {
        let Ok(mut scheduler) = Scheduler::new(m.clone(), device, 2, 512 << 20) else {
            continue;
        };
        let mut executor = Executor::new(scheduler.device_waves());
        let mut skipped = false;
        for (width, height) in [(1024u32, 1024u32), (1920, 1080), (3840, 2160)] {
            let pixels = (width * height) as usize;
            m.write_exact(GuestVa(LARGE), &bytes(&vec![SENTINEL; pixels]))
                .unwrap();
            clear_target(&m);
            let extent = (width, height);
            let inner = (width / 4, height / 4);
            let words = [
                large(RED, extent, (0, 0)),
                large(GREEN, extent, inner),
                listed(GREEN, 0, false, 1),
            ]
            .concat();
            let decoded = decode_graphics(&m, &words);
            let result = executor.execute(&mut scheduler, &decoded);
            if unsupported(&result) {
                skipped = true;
                break;
            }
            let report =
                result.unwrap_or_else(|e| panic!("device {device} {width}x{height}: {e:?}"));
            assert_eq!(report.draws, 3);
            let batches = if pixels * 4 <= 8 << 20 { 1 } else { 2 };
            assert_eq!(report.tokens.len(), batches, "{width}x{height}");
            let got = read(&m, LARGE, pixels);
            let wrong = (0..pixels).find(|&i| {
                let (x, y) = (i as u32 % width, i as u32 / width);
                let quadrant = x < width / 2 && y < height / 2;
                let want = if quadrant && x >= inner.0 && y >= inner.1 {
                    RGBA_GREEN
                } else if quadrant {
                    RGBA_RED
                } else {
                    SENTINEL
                };
                got[i] != want
            });
            assert_eq!(wrong, None, "device {device} {width}x{height}");
            assert_eq!(read(&m, TARGET, PIXELS), expected(RGBA_GREEN));
            assert!(
                scheduler.validation_messages().is_empty(),
                "device {device}: {:?}",
                scheduler.validation_messages()
            );
        }
        if skipped {
            eprintln!("device {device}: skipped");
            continue;
        }
        scheduler.finish().unwrap();
        assert_eq!(scheduler.retained_device_objects(), 0, "batch retired");
        eprintln!("device {device}: passed");
        ran += 1;
    }
    assert!(ran > 0, "no device ran a guest draw");
}
