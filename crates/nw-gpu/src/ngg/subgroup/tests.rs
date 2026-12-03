use super::*;

const R16: u32 = 0xFFFF;

/// The decoder tests' baseline stage (a wave64 NGG VS), with the given
/// input type and subgroup limits, every launch VGPR loaded and
/// `PRIMITIVEID_EN` set.
fn stage(input: InputPrimitive, vertices: u16, primitives: u16) -> NggStage {
    let mut s = crate::ngg::tests::expected();
    s.module.output = match input {
        InputPrimitive::PointList => OutputPrimitive::PointList,
        InputPrimitive::LineList | InputPrimitive::LineStrip => OutputPrimitive::LineStrip,
        _ => OutputPrimitive::TriStrip,
    };
    s.module.es_vgpr_components = 3;
    s.module.gs_vgpr_components = 3;
    s.module.primitive_id = true;
    s.input = input;
    s.limits = SubgroupLimits {
        vertices,
        primitives,
        instanced_primitives: 256,
        output_vertices: 256,
        amplification: 1,
        threads: 0,
        group_primitives: 256,
        group_vertices: 256,
        break_at_instance_end: false,
    };
    s
}

/// T_max and, for brevity, `NGG_DISABLE_PROVOK_REUSE`, which [`run`]
/// writes into the stage before decoding the former from it.
#[derive(Clone, Copy)]
struct FormOptions {
    max_threads: u16,
    unique_provoking: bool,
}

const OPTIONS: FormOptions = FormOptions {
    max_threads: 256,
    unique_provoking: false,
};

fn run<'a>(
    stage: &NggStage,
    draw: DrawInput<'a>,
    options: FormOptions,
) -> Result<Subgroups<'a>, SubgroupError> {
    let mut stage = *stage;
    stage.module.provoking_reuse_disabled |= options.unique_provoking;
    subgroups(&Former::new(&stage)?, draw, options.max_threads)
}

fn u16_bytes(indices: &[u32]) -> Vec<u8> {
    indices
        .iter()
        .flat_map(|&i| (i as u16).to_le_bytes())
        .collect()
}

fn u32_bytes(indices: &[u32]) -> Vec<u8> {
    indices.iter().flat_map(|&i| i.to_le_bytes()).collect()
}

fn form(stage: &NggStage, draw: DrawInput, options: FormOptions) -> Vec<Subgroup> {
    let groups: Vec<_> = run(stage, draw, options).unwrap().collect();
    check(stage, options, &groups);
    groups
}

fn indexed16(stage: &NggStage, indices: &[u32], restart: Option<u32>) -> Vec<Subgroup> {
    let bytes = u16_bytes(indices);
    form(
        stage,
        DrawInput {
            source: IndexSource::Indexed {
                bytes: &bytes,
                index: IndexType::U16,
                restart,
            },
            count: indices.len() as u32,
            instances: 1,
        },
        OPTIONS,
    )
}

fn corners(stage: &NggStage) -> usize {
    match stage.module.output {
        OutputPrimitive::PointList => 1,
        OutputPrimitive::LineStrip => 2,
        _ => 3,
    }
}

/// Every subgroup invariant: limits, s2/s3 per wave, launch VGPRs.
fn check(stage: &NggStage, options: FormOptions, groups: &[Subgroup]) {
    let l = &stage.limits;
    let n = corners(stage);
    let passthrough = stage.module.passthrough != Passthrough::Off;
    for g in groups {
        let (v, p) = (g.vertices.len() as u32, g.primitives.len() as u32);
        assert!(p >= 1, "no empty subgroups");
        assert!(v <= u32::from(l.vertices.min(l.group_vertices).min(l.output_vertices)));
        assert!(p <= u32::from(l.primitives.min(l.group_primitives)));
        assert_eq!(g.threads(), v.max(p));
        assert!(g.threads() <= u32::from(options.max_threads).min(256));
        assert_eq!(g.waves(), g.threads().div_ceil(64));
        assert_eq!(g.gs_tg_info(), v << 12 | p << 22);
        assert_eq!(g.gs_tg_info() >> 12 & 0x1FF, v);
        assert_eq!(g.gs_tg_info() >> 22 & 0x1FF, p);
        let (mut vs, mut ps) = (0, 0);
        for w in 0..g.waves() {
            let s3 = g.merged_wave_info(w);
            let (wv, wp) = (s3 & 0xFF, s3 >> 8 & 0xFF);
            assert_eq!(wv, v.saturating_sub(64 * w).min(64));
            assert_eq!(wp, p.saturating_sub(64 * w).min(64));
            assert_eq!(s3 >> 16 & 0xFF, 0);
            assert_eq!(s3 >> 24 & 0xF, w);
            assert_eq!(s3 >> 28, g.waves());
            vs += wv;
            ps += wp;
        }
        assert_eq!((vs, ps), (v, p), "waves cover the subgroup exactly");
        let mut used = vec![false; v as usize];
        for (k, prim) in g.primitives.iter().enumerate() {
            for (j, &s) in prim.iter().enumerate() {
                if j < n {
                    assert!(u32::from(s) < v);
                    used[usize::from(s)] = true;
                } else {
                    assert_eq!(s, 0);
                }
            }
            let lanes = g.launch_vgprs(k as u32, 0);
            let slot = |x: u32| x as u8;
            if passthrough {
                let e = lanes[0];
                assert_eq!(
                    [
                        slot(e & 0x1FF),
                        slot(e >> 10 & 0x1FF),
                        slot(e >> 20 & 0x1FF)
                    ],
                    *prim
                );
                assert_eq!(e & (1 << 9 | 1 << 19 | 1 << 29 | 1 << 31), 0);
                assert_eq!(lanes[1], 0);
            } else {
                assert_eq!([slot(lanes[0] & 0xFFFF), slot(lanes[0] >> 16)], prim[..2]);
                // v1 is loaded from GS_VGPR_COMP_CNT = 1.
                let c = if stage.module.gs_vgpr_components >= 1 {
                    prim[2]
                } else {
                    0
                };
                assert_eq!(lanes[1], u32::from(c));
            }
            let id = stage.module.primitive_id && stage.module.gs_vgpr_components >= 2;
            assert_eq!(
                lanes[2],
                if id {
                    g.first_primitive_id + k as u32
                } else {
                    0
                }
            );
            assert_eq!([lanes[3], lanes[4]], [0, 0]);
        }
        assert!(used.iter().all(|&u| u), "every slot is used");
        // NGG_DISABLE_PROVOK_REUSE: each provoking slot is referenced by
        // exactly one primitive, once.
        if stage.module.provoking_reuse_disabled || options.unique_provoking {
            let at = match stage.module.provoking {
                ProvokingVertex::First => 0,
                ProvokingVertex::Last => n - 1,
            };
            let mut uses = vec![0u32; v as usize];
            for prim in &g.primitives {
                for &s in &prim[..n] {
                    uses[usize::from(s)] += 1;
                }
            }
            for prim in &g.primitives {
                assert_eq!(uses[usize::from(prim[at])], 1, "provoking slot shared");
            }
        }
        if stage.vertex_reuse_off {
            assert_eq!(v as usize, p as usize * n, "no slot is shared");
        }
        for t in 0..g.waves() * 64 {
            let lanes = g.launch_vgprs(t, 0);
            if t >= p {
                assert_eq!(lanes[..5], [0; 5]);
            }
            match g.vertices.get(t as usize) {
                Some(&id) => assert_eq!([lanes[5], lanes[8]], [id, 0]),
                None => assert_eq!([lanes[5], lanes[8]], [0, 0]),
            }
            assert_eq!([lanes[6], lanes[7]], [0, 0]);
            // Only the ES instance id depends on the instance.
            let mut other = g.launch_vgprs(t, 0xDEAD_BEEF);
            if t < v && stage.module.es_vgpr_components >= 3 {
                assert_eq!(other[8], 0xDEAD_BEEF);
                other[8] = 0;
            }
            assert_eq!(other, lanes);
        }
    }
}

/// (primitive id, guest vertex ids) of every primitive of an instance.
fn flatten(stage: &NggStage, groups: &[Subgroup]) -> Vec<(u32, Vec<u32>)> {
    let n = corners(stage);
    groups
        .iter()
        .flat_map(|g| {
            g.primitives().iter().enumerate().map(move |(k, p)| {
                let ids = p[..n]
                    .iter()
                    .map(|&s| g.vertices()[usize::from(s)])
                    .collect();
                (g.first_primitive_id() + k as u32, ids)
            })
        })
        .collect()
}

/// Vulkan's provoking-first primitive formulas ("Primitive Topologies"),
/// applied to each run between restarts. Each tuple comes with the
/// position in it of the vertex that provokes in last mode (v_{i+2} of a
/// triangle, the second vertex of a line). In last mode the tuple is
/// rotated cyclically to put that vertex last, which keeps the winding.
/// Independent of the streaming assembler.
fn reference(
    input: InputPrimitive,
    last: bool,
    indices: &[u32],
    restart: Option<u32>,
) -> Vec<(u32, Vec<u32>)> {
    let mut prims: Vec<(Vec<u32>, usize)> = Vec::new();
    for r in indices.split(|&i| Some(i) == restart) {
        let tris = r.len().saturating_sub(2);
        match input {
            InputPrimitive::PointList => prims.extend(r.iter().map(|&v| (vec![v], 0))),
            InputPrimitive::LineList => {
                prims.extend(r.as_chunks::<2>().0.iter().map(|c| (c.to_vec(), 1)))
            }
            InputPrimitive::LineStrip => prims.extend(r.windows(2).map(|w| (w.to_vec(), 1))),
            InputPrimitive::TriList => {
                prims.extend(r.as_chunks::<3>().0.iter().map(|c| (c.to_vec(), 2)))
            }
            InputPrimitive::TriStrip => prims.extend((0..tris).map(|i| {
                let o = i % 2;
                // r[i + 2] is at position 2 when i is even, 1 when odd.
                (vec![r[i], r[i + 1 + o], r[i + 2 - o]], 2 - o)
            })),
            InputPrimitive::TriFan => {
                prims.extend((0..tris).map(|i| (vec![r[i + 1], r[i + 2], r[0]], 1)))
            }
            _ => unreachable!(),
        }
    }
    prims
        .into_iter()
        .enumerate()
        .map(|(id, (mut p, at))| {
            if last {
                let n = p.len();
                p.rotate_left((at + 1) % n);
            }
            (id as u32, p)
        })
        .collect()
}

#[test]
fn triangle_list_reuses_shared_vertices() {
    let s = stage(InputPrimitive::TriList, 256, 256);
    let g = indexed16(&s, &[10, 11, 12, 12, 11, 13], None);
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].vertices, [10, 11, 12, 13]);
    assert_eq!(g[0].primitives, [[0, 1, 2], [2, 1, 3]]);
    // s2: V = 4, P = 2; one wave.
    assert_eq!(g[0].gs_tg_info(), 4 << 12 | 2 << 22);
    assert_eq!(g[0].merged_wave_info(0), 4 | 2 << 8 | 1 << 28);
    // Thread 1: v0 = 2 | 1 << 16, v1 = 3, v2 = id 1; ES v5 = 11, v8 = 0.
    assert_eq!(
        g[0].launch_vgprs(1, 0),
        [2 | 1 << 16, 3, 1, 0, 0, 11, 0, 0, 0]
    );
    assert_eq!(g[0].launch_vgprs(3, 0), [0, 0, 0, 0, 0, 13, 0, 0, 0]);
}

#[test]
fn repeated_index_in_one_primitive_shares_a_slot() {
    let s = stage(InputPrimitive::TriList, 256, 256);
    let g = indexed16(&s, &[5, 5, 6], None);
    assert_eq!(g[0].vertices, [5, 6]);
    assert_eq!(g[0].primitives, [[0, 0, 1]]);
}

#[test]
fn vertex_reuse_off_gives_every_corner_its_own_slot() {
    let mut s = stage(InputPrimitive::TriList, 256, 256);
    s.vertex_reuse_off = true;
    let g = indexed16(&s, &[10, 11, 12, 12, 11, 12], None);
    assert_eq!(g[0].vertices(), [10, 11, 12, 12, 11, 12]);
    assert_eq!(g[0].primitives(), [[0, 1, 2], [3, 4, 5]]);
    // So 6 vertex slots hold exactly 2 triangles.
    s.limits.vertices = 6;
    let g = indexed16(&s, &[0, 0, 0, 0, 0, 0, 0, 0, 0], None);
    let shape: Vec<_> = g.iter().map(|g| g.primitives().len()).collect();
    assert_eq!(shape, [2, 1]);
}

#[test]
fn primitive_id_needs_primitiveid_en() {
    let mut s = stage(InputPrimitive::TriList, 256, 256);
    s.module.primitive_id = false;
    let g = indexed16(&s, &[0, 1, 2, 3, 4, 5], None);
    assert_eq!(
        g[0].launch_vgprs(1, 0),
        [3 | 4 << 16, 5, 0, 0, 0, 1, 0, 0, 0]
    );
    s.module.primitive_id = true;
    let g = indexed16(&s, &[0, 1, 2, 3, 4, 5], None);
    assert_eq!(g[0].launch_vgprs(1, 0)[2], 1);
}

#[test]
fn strips_fans_and_lists_follow_vulkan_order() {
    let s = stage(InputPrimitive::TriStrip, 256, 256);
    let g = indexed16(&s, &[0, 1, 2, 3, 4], None);
    assert_eq!(
        flatten(&s, &g),
        [(0, vec![0, 1, 2]), (1, vec![1, 3, 2]), (2, vec![2, 3, 4])]
    );
    let s = stage(InputPrimitive::TriFan, 256, 256);
    let g = indexed16(&s, &[0, 1, 2, 3], None);
    assert_eq!(flatten(&s, &g), [(0, vec![1, 2, 0]), (1, vec![2, 3, 0])]);
    let s = stage(InputPrimitive::LineStrip, 256, 256);
    let g = indexed16(&s, &[7, 8, 9], None);
    assert_eq!(flatten(&s, &g), [(0, vec![7, 8]), (1, vec![8, 9])]);
    assert_eq!(g[0].primitives, [[0, 1, 0], [1, 2, 0]]);
    let s = stage(InputPrimitive::LineList, 256, 256);
    let g = indexed16(&s, &[7, 8, 9], None);
    assert_eq!(flatten(&s, &g), [(0, vec![7, 8])]);
    let s = stage(InputPrimitive::PointList, 256, 256);
    let g = indexed16(&s, &[4, 4, 9], None);
    assert_eq!(g[0].vertices, [4, 9]);
    assert_eq!(g[0].primitives, [[0, 0, 0], [0, 0, 0], [1, 0, 0]]);
}

#[test]
fn provoking_last_puts_the_provoking_vertex_last() {
    let mut s = stage(InputPrimitive::TriStrip, 256, 256);
    s.module.provoking = ProvokingVertex::Last;
    let g = indexed16(&s, &[0, 1, 2, 3], None);
    assert_eq!(flatten(&s, &g), [(0, vec![0, 1, 2]), (1, vec![2, 1, 3])]);
    s.input = InputPrimitive::TriFan;
    let g = indexed16(&s, &[0, 1, 2, 3], None);
    assert_eq!(flatten(&s, &g), [(0, vec![0, 1, 2]), (1, vec![0, 2, 3])]);
}

#[test]
fn unique_provoking_gives_each_provoking_vertex_its_own_slot() {
    for (provoking, at) in [(ProvokingVertex::First, 0), (ProvokingVertex::Last, 2)] {
        let mut s = stage(InputPrimitive::TriList, 256, 256);
        s.module.provoking = provoking;
        let options = FormOptions {
            unique_provoking: true,
            ..OPTIONS
        };
        let indices = [0, 0, 0, 0, 1, 0, 1, 0, 1];
        let bytes = u16_bytes(&indices);
        let draw = DrawInput {
            source: IndexSource::Indexed {
                bytes: &bytes,
                index: IndexType::U16,
                restart: None,
            },
            count: 9,
            instances: 1,
        };
        let g = form(&s, draw, options);
        let mut provoking_slots = Vec::new();
        for p in &g[0].primitives {
            let others: Vec<_> = (0..3).filter(|&j| j != at).map(|j| p[j]).collect();
            assert!(!others.contains(&p[at]));
            provoking_slots.push(p[at]);
        }
        let others: Vec<_> = g[0]
            .primitives
            .iter()
            .flat_map(|p| (0..3).filter(|&j| j != at).map(|j| p[j]))
            .collect();
        provoking_slots.sort_unstable();
        provoking_slots.dedup();
        assert_eq!(provoking_slots.len(), 3, "no two primitives share one");
        assert!(provoking_slots.iter().all(|s| !others.contains(s)));
        assert_eq!(flatten(&s, &g), reference(s.input, at == 2, &indices, None));
    }
}

#[test]
fn restart_ends_the_run_and_keeps_counting_ids() {
    let s = stage(InputPrimitive::TriStrip, 256, 256);
    let g = indexed16(&s, &[0, 1, 2, 3, R16, 4, 5, 6, R16, 7, 8], Some(R16));
    assert_eq!(
        flatten(&s, &g),
        [(0, vec![0, 1, 2]), (1, vec![1, 3, 2]), (2, vec![4, 5, 6])]
    );
    // A list drops the incomplete primitive before a restart.
    let s = stage(InputPrimitive::TriList, 256, 256);
    let g = indexed16(&s, &[0, 1, R16, 2, 3, 4], Some(R16));
    assert_eq!(flatten(&s, &g), [(0, vec![2, 3, 4])]);
    // Without restart enabled the value is an ordinary index.
    let g = indexed16(&s, &[0, 1, R16], None);
    assert_eq!(flatten(&s, &g), [(0, vec![0, 1, R16])]);
}

#[test]
fn full_subgroups_then_a_partial_last_one() {
    let s = stage(InputPrimitive::TriList, 256, 64);
    let indices: Vec<u32> = (0..300).collect();
    let g = indexed16(&s, &indices, None);
    let shape: Vec<_> = g
        .iter()
        .map(|g| (g.vertices.len(), g.primitives.len(), g.first_primitive_id))
        .collect();
    assert_eq!(shape, [(192, 64, 0), (108, 36, 64)]);
}

#[test]
fn vertex_limit_breaks_before_the_primitive_that_does_not_fit() {
    // Exactly 2 distinct triangles fit 6 vertices; the 3rd starts anew.
    let s = stage(InputPrimitive::TriList, 6, 256);
    let indices: Vec<u32> = (0..15).collect();
    let g = indexed16(&s, &indices, None);
    let shape: Vec<_> = g.iter().map(|g| g.vertices.len()).collect();
    assert_eq!(shape, [6, 6, 3]);
    // The smallest limit that holds a triangle.
    let s = stage(InputPrimitive::TriList, 3, 256);
    assert_eq!(indexed16(&s, &indices, None).len(), 5);
    // A strip reuses two vertices, so 4 slots hold 2 triangles.
    let s = stage(InputPrimitive::TriStrip, 4, 256);
    let g = indexed16(&s, &[0, 1, 2, 3, 4], None);
    assert_eq!(g.len(), 2);
    assert_eq!(g[0].primitives.len(), 2);
}

#[test]
fn a_primitive_that_cannot_fit_is_rejected() {
    let draw = DrawInput {
        source: IndexSource::Auto,
        count: 3,
        instances: 1,
    };
    let s = stage(InputPrimitive::TriList, 2, 256);
    assert_eq!(
        run(&s, draw, OPTIONS).err(),
        Some(SubgroupError::PrimitiveDoesNotFit {
            vertices: 3,
            vertex_limit: 2,
            primitive_limit: 256
        })
    );
    let s = stage(InputPrimitive::LineStrip, 256, 256);
    let options = FormOptions {
        max_threads: 1,
        ..OPTIONS
    };
    assert_eq!(
        run(&s, draw, options).err(),
        Some(SubgroupError::PrimitiveDoesNotFit {
            vertices: 2,
            vertex_limit: 1,
            primitive_limit: 1
        })
    );
    let options = FormOptions {
        max_threads: 0,
        ..OPTIONS
    };
    let s = stage(InputPrimitive::PointList, 256, 256);
    assert!(matches!(
        run(&s, draw, options),
        Err(SubgroupError::PrimitiveDoesNotFit {
            primitive_limit: 0,
            ..
        })
    ));
    // One point per subgroup is the smallest valid shape.
    let options = FormOptions {
        max_threads: 1,
        ..OPTIONS
    };
    assert_eq!(run(&s, draw, options).unwrap().count(), 3);
}

#[test]
fn every_limit_applies() {
    let indices: Vec<u32> = (0..600).collect();
    let mut s = stage(InputPrimitive::TriList, 256, 256);
    s.limits.group_vertices = 30;
    assert!(
        indexed16(&s, &indices, None)
            .iter()
            .all(|g| g.vertices.len() == 30)
    );
    let mut s = stage(InputPrimitive::TriList, 256, 256);
    s.limits.output_vertices = 9;
    let g = indexed16(&s, &indices, None);
    assert!(g[..g.len() - 1].iter().all(|g| g.vertices.len() == 9));
    assert_eq!(g.last().unwrap().vertices.len(), 6);
    let mut s = stage(InputPrimitive::PointList, 256, 256);
    s.limits.group_primitives = 7;
    let g = indexed16(&s, &indices, None);
    assert!(g[..g.len() - 1].iter().all(|g| g.primitives.len() == 7));
}

#[test]
fn thread_cap_below_guest_limits() {
    let s = stage(InputPrimitive::TriList, 256, 256);
    let indices: Vec<u32> = (0..900).collect();
    let bytes = u16_bytes(&indices);
    let draw = DrawInput {
        source: IndexSource::Indexed {
            bytes: &bytes,
            index: IndexType::U16,
            restart: None,
        },
        count: 900,
        instances: 1,
    };
    let options = FormOptions {
        max_threads: 128,
        ..OPTIONS
    };
    let g = form(&s, draw, options);
    assert!(g.iter().all(|g| g.threads() <= 128 && g.waves() <= 2));
    assert_eq!(g[0].vertices.len(), 126);
    // Above 256 the cap is the NGG bound.
    let options = FormOptions {
        max_threads: 1024,
        ..OPTIONS
    };
    let g = form(&s, draw, options);
    assert_eq!(g[0].vertices.len(), 255);
}

#[test]
fn more_primitives_than_vertices_launch_zero_vertex_waves() {
    // 200 triangles over 4 vertices: V = 4, P = 200, so waves 1-3 have no
    // vertices (P > V + 63).
    let s = stage(InputPrimitive::TriList, 256, 256);
    let indices: Vec<u32> = (0..600).map(|i| [0, 1, 2, 1, 3, 2][i % 6]).collect();
    let g = indexed16(&s, &indices, None);
    assert_eq!(g.len(), 1);
    let g = &g[0];
    assert_eq!(
        (g.vertices.len(), g.primitives.len(), g.waves()),
        (4, 200, 4)
    );
    let s3: Vec<_> = (0..4).map(|w| g.merged_wave_info(w)).collect();
    assert_eq!(
        s3,
        [
            4 | 64 << 8 | 4 << 28,
            64 << 8 | 1 << 24 | 4 << 28,
            64 << 8 | 2 << 24 | 4 << 28,
            8 << 8 | 3 << 24 | 4 << 28,
        ]
    );
    assert_eq!(g.gs_tg_info(), 4 << 12 | 200 << 22);
}

#[test]
fn instances_are_a_dispatch_dimension() {
    // A quad drawn u32::MAX times forms one subgroup, once: the cost does
    // not depend on the instance count.
    let s = stage(InputPrimitive::TriStrip, 256, 256);
    let bytes = u16_bytes(&[0, 1, 2, 3]);
    let draw = DrawInput {
        source: IndexSource::Indexed {
            bytes: &bytes,
            index: IndexType::U16,
            restart: None,
        },
        count: 4,
        instances: u32::MAX,
    };
    let formed = run(&s, draw, OPTIONS).unwrap();
    assert_eq!(formed.instances(), u32::MAX);
    let g: Vec<_> = formed.collect();
    check(&s, OPTIONS, &g);
    assert_eq!(g.len(), 1);
    assert_eq!(
        flatten(&s, &g),
        reference(s.input, false, &[0, 1, 2, 3], None)
    );
    // Per instance: only v8 changes; primitive ids start at 0 in each.
    for instance in [0, 1, 7, u32::MAX - 1] {
        assert_eq!(
            g[0].launch_vgprs(1, instance),
            [1 | 3 << 16, 2, 1, 0, 0, 1, 0, 0, instance]
        );
        assert_eq!(
            g[0].launch_vgprs(3, instance),
            [0, 0, 0, 0, 0, 3, 0, 0, instance]
        );
        assert_eq!(g[0].launch_vgprs(4, instance), [0; 9]);
    }
}

#[test]
fn draws_without_primitives_form_nothing() {
    let s = stage(InputPrimitive::TriList, 256, 256);
    for (count, instances) in [(0, 5), (2, u32::MAX), (300, 0)] {
        let draw = DrawInput {
            source: IndexSource::Auto,
            count,
            instances,
        };
        assert_eq!(run(&s, draw, OPTIONS).unwrap().count(), 0);
    }
    // Only restarts: no primitives in any instance.
    let bytes = u16_bytes(&[R16; 4]);
    let draw = DrawInput {
        source: IndexSource::Indexed {
            bytes: &bytes,
            index: IndexType::U16,
            restart: Some(R16),
        },
        count: 4,
        instances: u32::MAX,
    };
    assert_eq!(run(&s, draw, OPTIONS).unwrap().count(), 0);
}

#[test]
fn es_and_gs_component_counts_zero_the_unloaded_vgprs() {
    let mut s = stage(InputPrimitive::TriList, 256, 256);
    s.module.gs_vgpr_components = 0;
    s.module.es_vgpr_components = 2;
    let draw = DrawInput {
        source: IndexSource::Auto,
        count: 3,
        instances: 2,
    };
    let g: Vec<_> = run(&s, draw, OPTIONS).unwrap().collect();
    assert_eq!(g[0].launch_vgprs(0, 1), [1 << 16, 0, 0, 0, 0, 0, 0, 0, 0]);
    s.module.gs_vgpr_components = 1;
    let g: Vec<_> = run(&s, draw, OPTIONS).unwrap().collect();
    assert_eq!(g[0].launch_vgprs(0, 1), [1 << 16, 2, 0, 0, 0, 0, 0, 0, 0]);
    // The instance id is loaded from ES_VGPR_COMP_CNT = 3.
    s.module.es_vgpr_components = 3;
    let g: Vec<_> = run(&s, draw, OPTIONS).unwrap().collect();
    assert_eq!(g[0].launch_vgprs(0, 1), [1 << 16, 2, 0, 0, 0, 0, 0, 0, 1]);
    s.module.es_vgpr_components = 2;
    // The primitive id is loaded from GS_VGPR_COMP_CNT = 2.
    let draw = DrawInput { count: 6, ..draw };
    let g: Vec<_> = run(&s, draw, OPTIONS).unwrap().collect();
    assert_eq!(g[0].launch_vgprs(1, 0)[2], 0);
    s.module.gs_vgpr_components = 2;
    let g: Vec<_> = run(&s, draw, OPTIONS).unwrap().collect();
    assert_eq!(
        g[0].launch_vgprs(1, 0),
        [3 | 4 << 16, 5, 1, 0, 0, 1, 0, 0, 0]
    );
}

#[test]
fn passthrough_v0_is_the_export_value() {
    let mut s = stage(InputPrimitive::TriList, 256, 256);
    s.module.passthrough = Passthrough::NoMessage;
    let indices: Vec<u32> = (0..9).rev().collect();
    let g = indexed16(&s, &indices, None);
    assert_eq!(g[0].launch_vgprs(2, 0)[..3], [6 | 7 << 10 | 8 << 20, 0, 2]);
    assert_eq!(g[0].export_primitive(2), Some(6 | 7 << 10 | 8 << 20));
    assert_eq!(g[0].export_primitive(3), None);
}

#[test]
fn index_sizes_are_little_endian() {
    let s = stage(InputPrimitive::TriList, 256, 256);
    let ids = [0x0102_0304, 0xFFFF_FFFE, 7];
    let wide = u32_bytes(&ids);
    let narrow = [3u8, 0xFE, 7];
    for (bytes, index, expected) in [
        (&wide[..], IndexType::U32, ids),
        (&wide[..6], IndexType::U16, [0x0304, 0x0102, 0xFFFE]),
        (&narrow[..], IndexType::U8, [3, 0xFE, 7]),
    ] {
        let draw = DrawInput {
            source: IndexSource::Indexed {
                bytes,
                index,
                restart: None,
            },
            count: 3,
            instances: 1,
        };
        let g = form(&s, draw, OPTIONS);
        assert_eq!(g[0].vertices, expected);
    }
    // 32-bit restart compares the full value.
    let bytes = u32_bytes(&[0, 1, u32::MAX, 2, 3, 4]);
    let draw = DrawInput {
        source: IndexSource::Indexed {
            bytes: &bytes,
            index: IndexType::U32,
            restart: Some(u32::MAX),
        },
        count: 6,
        instances: 1,
    };
    assert_eq!(flatten(&s, &form(&s, draw, OPTIONS)), [(0, vec![2, 3, 4])]);
}

#[test]
fn short_index_buffers_are_rejected() {
    let s = stage(InputPrimitive::TriList, 256, 256);
    let bytes = [0u8; 11];
    for (index, count, needed) in [
        (IndexType::U32, 3, 12),
        (IndexType::U16, 6, 12),
        (IndexType::U8, 12, 12),
        (IndexType::U32, u32::MAX, u64::from(u32::MAX) * 4),
    ] {
        let draw = DrawInput {
            source: IndexSource::Indexed {
                bytes: &bytes,
                index,
                restart: None,
            },
            count,
            instances: 1,
        };
        assert_eq!(
            run(&s, draw, OPTIONS).err(),
            Some(SubgroupError::IndexBufferTooSmall {
                needed,
                available: 11
            })
        );
    }
    // Trailing bytes past the last index are ignored; no indices need none.
    for count in [0, 2] {
        let draw = DrawInput {
            source: IndexSource::Indexed {
                bytes: &bytes[..count * 4 + 3],
                index: IndexType::U32,
                restart: None,
            },
            count: count as u32,
            instances: 1,
        };
        assert_eq!(run(&s, draw, OPTIONS).unwrap().count(), 0);
    }
}

#[test]
fn unsupported_stages_and_types_are_named() {
    let draw = DrawInput {
        source: IndexSource::Auto,
        count: 3,
        instances: 1,
    };
    for input in [
        InputPrimitive::Rectangle2d,
        InputPrimitive::LineListAdjacency,
        InputPrimitive::LineStripAdjacency,
        InputPrimitive::TriListAdjacency,
        InputPrimitive::TriStripAdjacency,
        InputPrimitive::RectList,
        InputPrimitive::LineLoop,
        InputPrimitive::QuadList,
        InputPrimitive::QuadStrip,
        InputPrimitive::Polygon,
    ] {
        let mut s = stage(InputPrimitive::TriList, 256, 256);
        s.input = input;
        assert_eq!(
            run(&s, draw, OPTIONS).err(),
            Some(SubgroupError::Input(input))
        );
    }
    let base = stage(InputPrimitive::TriList, 256, 256);
    type Change = fn(&mut NggStage);
    let cases: [(Change, &str, u32); 5] = [
        (|s| s.module.wave = WaveSize::Wave32, "GS_W32_EN", 1),
        (|s| s.module.fast_launch = true, "GS_FAST_LAUNCH", 1),
        (|s| s.limits.amplification = 2, "PRIM_AMP_FACTOR", 2),
        (
            |s| s.module.index_buffer_edge_flags = true,
            "INDEX_BUF_EDGE_FLAG_ENA",
            1,
        ),
        // The stage reads primitive ids, which would not reset per instance.
        (
            |s| s.primitive_id_no_reset = true,
            "DISABLE_RESET_ON_EOI",
            1,
        ),
    ];
    for (change, field, value) in cases {
        let mut s = base;
        change(&mut s);
        assert_eq!(
            run(&s, draw, OPTIONS).err(),
            Some(SubgroupError::Stage { field, value })
        );
    }
    // Without primitive ids in v2 (PRIMITIVEID_EN off, or v2 not loaded),
    // DISABLE_RESET_ON_EOI changes nothing.
    let mut s = base;
    s.primitive_id_no_reset = true;
    s.module.primitive_id = false;
    assert!(run(&s, draw, OPTIONS).is_ok());
    s.module.primitive_id = true;
    s.module.gs_vgpr_components = 1;
    assert!(run(&s, draw, OPTIONS).is_ok());
    s.module.gs_vgpr_components = 2;
    assert!(run(&s, draw, OPTIONS).is_err());
    let mut s = base;
    s.module.output = OutputPrimitive::LineStrip;
    assert_eq!(
        run(&s, draw, OPTIONS).err(),
        Some(SubgroupError::OutputMismatch {
            input: InputPrimitive::TriList,
            output: OutputPrimitive::LineStrip
        })
    );
    s.module.output = OutputPrimitive::RectList;
    assert!(run(&s, draw, OPTIONS).is_err());
}

/// xorshift64*: deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32
    }

    fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }
}

/// Every input primitive appears exactly once, in order, with its guest
/// vertex ids, across random draws, types, limits, caps and modes.
#[test]
fn random_draws_match_the_reference() {
    const TYPES: [InputPrimitive; 6] = [
        InputPrimitive::PointList,
        InputPrimitive::LineList,
        InputPrimitive::LineStrip,
        InputPrimitive::TriList,
        InputPrimitive::TriStrip,
        InputPrimitive::TriFan,
    ];
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for case in 0..3000 {
        let input = TYPES[case % TYPES.len()];
        let mut s = stage(input, 3 + rng.below(254) as u16, 1 + rng.below(256) as u16);
        s.limits.group_vertices = 3 + rng.below(254) as u16;
        s.limits.group_primitives = 1 + rng.below(256) as u16;
        s.limits.output_vertices = 3 + rng.below(254) as u16;
        let last = rng.below(2) == 1;
        if last {
            s.module.provoking = ProvokingVertex::Last;
        }
        if rng.below(3) == 0 {
            s.module.passthrough = Passthrough::On;
        }
        s.module.primitive_id = rng.below(2) == 0;
        s.module.gs_vgpr_components = rng.below(4) as u8;
        s.module.es_vgpr_components = rng.below(4) as u8;
        s.vertex_reuse_off = rng.below(4) == 0;
        s.module.provoking_reuse_disabled = rng.below(3) == 0;
        let options = FormOptions {
            max_threads: 3 + rng.below(300) as u16,
            unique_provoking: false,
        };
        // Index ranges from heavy reuse to all distinct.
        let bits = 2 + rng.below(16);
        let span = 1 + rng.below(1 << bits);
        let count = rng.below(1500);
        let restart = (rng.below(2) == 0).then_some(R16);
        let indices: Vec<u32> = (0..count)
            .map(|_| {
                if restart.is_some() && rng.below(40) == 0 {
                    R16
                } else {
                    rng.below(span) & 0xFFFE
                }
            })
            .collect();
        // The instance count only gates formation: 0 forms nothing.
        let instances = [0, 1, u32::MAX][rng.below(3) as usize];
        let bytes = u16_bytes(&indices);
        let draw = DrawInput {
            source: IndexSource::Indexed {
                bytes: &bytes,
                index: IndexType::U16,
                restart,
            },
            count,
            instances,
        };
        let g = form(&s, draw, options);
        let expected = if instances == 0 {
            Vec::new()
        } else {
            reference(input, last, &indices, restart)
        };
        assert_eq!(flatten(&s, &g), expected, "case {case}");
        check_greedy(&s, options, &g, last, case);
    }
}

/// A subgroup ends only at the end of the draw or because the next
/// primitive did not fit; reusable slots never repeat a vertex.
fn check_greedy(s: &NggStage, options: FormOptions, g: &[Subgroup], last: bool, case: usize) {
    let l = &s.limits;
    let n = corners(s);
    let at = if last { n - 1 } else { 0 };
    let unique = s.module.provoking_reuse_disabled;
    let own = |j: usize| s.vertex_reuse_off || (unique && j == at);
    let v_lim = usize::from(
        l.vertices
            .min(l.group_vertices)
            .min(l.output_vertices)
            .min(options.max_threads),
    );
    let p_lim = usize::from(
        l.primitives
            .min(l.group_primitives)
            .min(options.max_threads),
    );
    // Guest ids of each subgroup's reusable (non-provoking-unique) slots.
    let reusable = |g: &Subgroup| {
        let mut owned = vec![s.vertex_reuse_off; g.vertices.len()];
        for p in &g.primitives {
            if unique {
                owned[usize::from(p[at])] = true;
            }
        }
        let mut ids: Vec<u32> = (0..g.vertices.len())
            .filter(|&i| !owned[i])
            .map(|i| g.vertices[i])
            .collect();
        ids.sort_unstable();
        ids
    };
    for sub in g {
        let ids = reusable(sub);
        assert!(
            ids.windows(2).all(|w| w[0] != w[1]),
            "case {case}: duplicate slot"
        );
    }
    for pair in g.windows(2) {
        let (prev, next) = (&pair[0], &pair[1]);
        if prev.primitives.len() == p_lim {
            continue;
        }
        let ids = reusable(prev);
        let c: Vec<u32> = next.primitives[0][..n]
            .iter()
            .map(|&s| next.vertices[usize::from(s)])
            .collect();
        let new = (0..n)
            .filter(|&j| {
                own(j)
                    || (ids.binary_search(&c[j]).is_err()
                        && !(0..j).any(|k| !own(k) && c[k] == c[j]))
            })
            .count();
        assert!(
            prev.vertices.len() + new > v_lim,
            "case {case}: ended early"
        );
    }
}

/// Formation throughput for 10K-, 100K- and 1M-index triangle lists over a 1024-wide grid
/// (each vertex shared by up to six triangles). Run with
/// `cargo test --release -p nw-gpu --lib -- --ignored formation_throughput --nocapture`.
#[test]
#[ignore = "benchmark"]
fn formation_throughput() {
    let s = stage(InputPrimitive::TriList, 128, 128);
    let mut indices = Vec::with_capacity(1 << 20);
    'grid: for y in 0..1023u32 {
        for x in 0..1023u32 {
            let v = y * 1024 + x;
            for i in [v, v + 1, v + 1024, v + 1, v + 1025, v + 1024] {
                if indices.len() == 999_999 {
                    break 'grid;
                }
                indices.push(i);
            }
        }
    }
    // Three sizes, to show the cost per primitive does not grow.
    for len in [9_999, 99_999, 999_999] {
        let bytes = u32_bytes(&indices[..len]);
        let draw = DrawInput {
            source: IndexSource::Indexed {
                bytes: &bytes,
                index: IndexType::U32,
                restart: None,
            },
            count: len as u32,
            instances: 1,
        };
        let primitives = len / 3;
        let mut best = f64::MAX;
        let mut groups = 0;
        for _ in 0..5 {
            let start = std::time::Instant::now();
            let mut total = 0;
            groups = 0;
            for g in run(&s, draw, OPTIONS).unwrap() {
                total += g.primitives.len();
                groups += 1;
                std::hint::black_box(&g);
            }
            best = best.min(start.elapsed().as_nanos() as f64 / primitives as f64);
            assert_eq!(total, primitives);
        }
        eprintln!(
            "{len} indices, {primitives} primitives, {groups} subgroups: {best:.1} ns/primitive"
        );
    }
}
