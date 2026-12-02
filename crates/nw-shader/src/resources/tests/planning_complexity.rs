// SPDX-License-Identifier: GPL-2.0-only

//! The planning complexity fixes: generated programs plan and materialise
//! exactly as with the replaced algorithms ([`super::reference`]), the new
//! structures agree with the searches and walks they replaced, and large
//! programs plan in a number of steps linear in their size.

use super::reference::{self, Counter};
use super::*;
use crate::testing::asm::{
    LITERAL, OP_V_MOV_B32, inline_u32, s_mov_b32, smem as smem_at, vop1, vop2,
};
use graph::{EquivalenceIndex, RestsOn};
use validator::{RuntimeValueValidator, ValidationMemo};

/// xorshift64*: deterministic test input.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn below(&mut self, n: u32) -> u32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        ((self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) % n as u64) as u32
    }
}

const OP_S_AND_B32: u32 = 0x0E;
const OP_S_OR_B32: u32 = 0x10;
const OP_S_XOR_B32: u32 = 0x12;
const OP_S_CBRANCH_SCC0: u32 = 0x04;
const OP_V_READFIRSTLANE_B32: u32 = 0x02;
const OP_V_XOR_B32: u32 = 0x1D;
const EXEC_LO: u32 = 126;

/// A random program over user data s0..s15: scalar and scalar-buffer
/// loads (often repeated, so reads are equivalent), ALU chains sharing
/// operands, first-lane reads under changed EXEC masks, branches and loops
/// (phis), and buffer and image accesses through what was computed.
fn generate(seed: u64) -> (Vec<u32>, u32) {
    let mut r = Rng::new(seed);
    let mut w: Vec<u32> = Vec::new();
    let mut loads: Vec<Vec<u32>> = Vec::new();
    // s16..s47 start as copies of the user data.
    for register in 16..48 {
        w.push(sop1(OP_S_MOV_B32, register, register % 16));
    }
    let source = |r: &mut Rng| match r.below(5) {
        0 => inline_u32(r.below(16)),
        _ => r.below(48),
    };
    let destination = |r: &mut Rng, width: u32| 16 + width * r.below(32 / width.min(32));
    let salu = |r: &mut Rng| {
        let ops = [
            OP_S_ADD_U32,
            OP_S_ADDC_U32,
            OP_S_AND_B32,
            OP_S_OR_B32,
            OP_S_XOR_B32,
            OP_S_LSHL_B32,
        ];
        let op = ops[r.below(ops.len() as u32) as usize];
        sop2(op, 16 + r.below(32), source(r), source(r))
    };
    let load = |r: &mut Rng| {
        let op = r.below(5);
        smem_at(
            op,
            destination(r, 1 << op),
            r.below(24),
            4 * r.below(8),
            NULL,
        )
    };
    for _ in 0..4 + r.below(28) {
        match r.below(16) {
            0 | 1 => {
                let words = load(&mut r);
                loads.push(words.clone());
                w.extend(words);
            }
            2 => {
                let op = r.below(3);
                let words = smem_at(
                    SMEM_BUFFER_LOAD_DWORD + op,
                    destination(&mut r, 1 << op),
                    2 * r.below(12),
                    4 * r.below(8),
                    NULL,
                );
                loads.push(words.clone());
                w.extend(words);
            }
            3 | 4 => w.push(salu(&mut r)),
            5 => w.push(sop1(OP_S_MOV_B32, 16 + r.below(32), source(&mut r))),
            6 => w.extend(buffer_load_dword(1, 0, 4 * r.below(12))),
            7 => w.extend(image_sample(2, 0, 8 * r.below(6), 4 * r.below(12))),
            8 => {
                let v = 2 + r.below(3);
                w.push(vop1(OP_V_MOV_B32, v, r.below(48)));
                if r.below(2) == 0 {
                    w.push(vop2(OP_V_XOR_B32, v, r.below(48), 2 + r.below(3)));
                }
                w.push(vop1(OP_V_READFIRSTLANE_B32, 16 + r.below(32), 256 + v));
            }
            9 => w.push(sop1(OP_S_MOV_B32, EXEC_LO, r.below(48))),
            10 => {
                // if (a == b) { one instruction }
                w.push(sopc(OP_S_CMP_EQ_U32, r.below(48), source(&mut r)));
                let then = match r.below(2) {
                    0 => vec![salu(&mut r)],
                    _ => load(&mut r),
                };
                w.push(sopp(OP_S_CBRANCH_SCC1, then.len() as i16));
                w.extend(then);
            }
            11 if r.below(3) == 0 => {
                // for (s60 = 0; s60 != 3; s60++) { one instruction }
                w.push(sop1(OP_S_MOV_B32, 60, inline_u32(0)));
                let start = w.len();
                match r.below(3) {
                    0 => w.push(salu(&mut r)),
                    1 => w.push(sop2(OP_S_ADD_U32, 16 + r.below(32), 60, r.below(48))),
                    _ => w.extend(load(&mut r)),
                }
                w.push(sop2(OP_S_ADD_U32, 60, 60, inline_u32(1)));
                w.push(sopc(OP_S_CMP_EQ_U32, 60, inline_u32(3)));
                let back = start as i32 - (w.len() as i32 + 1);
                w.push(sopp(OP_S_CBRANCH_SCC0, back as i16));
            }
            12 if !loads.is_empty() => {
                let again = loads[r.below(loads.len() as u32) as usize].clone();
                w.extend(again);
            }
            _ => w.extend(buffer_load_dword(1, 0, 16 + 4 * r.below(8))),
        }
    }
    w.extend(buffer_load_dword(1, 0, 4 * r.below(12)));
    w.push(S_ENDPGM);
    (w, if r.below(2) == 0 { 32 } else { 64 })
}

/// `count` nested first-lane reads that each read both earlier values (as
/// in `nested_first_lane_reads_do_not_take_exponential_time`).
fn nested_first_lanes(count: usize) -> Vec<u32> {
    let mov = |v: u32, s: u32| 0x7e00_0200 | v << 17 | s;
    let first_lane = |s: u32, v: u32| 0x7e00_0500 | s << 17 | (256 + v);
    let xor = |v: u32, a: u32, b: u32| 0x1d << 25 | v << 17 | b << 9 | (256 + a);
    let mut code = vec![mov(0, 0), mov(1, 2)];
    for _ in 0..count {
        code.extend([first_lane(4, 0), first_lane(5, 1)]);
        code.extend([mov(2, 4), mov(3, 5), xor(0, 2, 3), xor(1, 3, 3)]);
    }
    code.push(first_lane(0, 0));
    code.extend(buffer_load_dword(1, 0, 0));
    code.push(S_ENDPGM);
    code
}

/// Every generated program: extraction plans it with the new and the
/// replaced algorithms and checks plans and materialisations are equal.
#[test]
fn generated_programs_plan_and_materialize_as_before() {
    let mut planned = 0;
    let mut total = 0;
    let stages = [ShaderStage::Compute, ShaderStage::Pixel];
    for seed in 0..400u64 {
        let (words, wave) = generate(seed);
        let program = assemble(&[&words]);
        for options in [PlanOptions::default(), PlanOptions::guest_memory()] {
            let stage = stages[seed as usize % 2];
            let plan = ShaderResourcePlan::extract_with(
                program.clone(),
                stage,
                seed,
                0,
                16,
                None,
                wave,
                options,
            );
            total += 1;
            planned += plan.is_ok() as usize;
        }
    }
    for count in [1, 2, 5, 20] {
        let program = assemble(&[&nested_first_lanes(count)]);
        for wave in [32, 64] {
            let plan = ShaderResourcePlan::extract(
                program.clone(),
                ShaderStage::Compute,
                1,
                0,
                16,
                None,
                wave,
            );
            total += 1;
            planned += plan.is_ok() as usize;
        }
    }
    // Most programs plan, so the comparison covers whole plans.
    assert!(planned * 2 > total, "{planned} of {total} planned");
}

/// Graphs to compare the new structures on: every generated program's,
/// and one with phis whose invariant value rests on the phi itself.
pub(in super::super) fn graphs() -> Vec<ScalarValueGraph> {
    let mut graphs: Vec<ScalarValueGraph> = (0..120u64)
        .filter_map(|seed| {
            let (words, wave) = generate(seed);
            ScalarValueGraph::build(assemble(&[&words]), 0, 16, None, wave).ok()
        })
        .collect();
    let mut g = ScalarValueGraph::build(assemble(&[&[S_ENDPGM]]), 0, 16, None, 64).unwrap();
    let (one, user) = (g.constant(1), g.user_data(3));
    let mut values = vec![user];
    for i in 0..6 {
        // p = phi(x, x) with x = p + 1: p's invariant value is x, which
        // rests on p (a cycle past the invariant phi).
        let p = g.phi(i % 2, ValueType::U32);
        let x = g.operation(ScalarOp::IAdd32, ValueType::U32, &[p, one]);
        g.set_phi_operands(p, vec![-1, 0], vec![x, x]);
        // q merges different values; r is invariant.
        let q = g.phi(i % 2, ValueType::U32);
        g.set_phi_operands(q, vec![-1, 0], vec![values[values.len() - 1], q]);
        let r = g.phi(i % 3, ValueType::U32);
        let y = g.operation(ScalarOp::IAdd32, ValueType::U32, &[user, one]);
        g.set_phi_operands(r, vec![-1, 0], vec![y, r]);
        let s = g.operation(ScalarOp::Xor32, ValueType::U32, &[p, r]);
        let t = g.operation(ScalarOp::Xor32, ValueType::U32, &[x, y]);
        values.extend([p, x, q, r, s, t]);
    }
    // b = phi(u, f) with f = b + 1 is on a cycle; a = phi(u, f) is not, but
    // is equivalent to b. Both must be in one class.
    let b = g.phi(0, ValueType::U32);
    let f = g.operation(ScalarOp::IAdd32, ValueType::U32, &[b, one]);
    g.set_phi_operands(b, vec![-1, 0], vec![user, f]);
    let a = g.phi(0, ValueType::U32);
    g.set_phi_operands(a, vec![-1, 0], vec![user, f]);
    assert!(g.equivalent(a, b));
    // Merging phis of one block, without cycles, with different operands.
    let c = g.constant(7);
    for k in 0..8 {
        let lit = g.constant(0x100 + k);
        let phi = g.phi(1, ValueType::U32);
        g.set_phi_operands(phi, vec![-1, 0], vec![c, lit]);
        g.operation(ScalarOp::IAdd32, ValueType::U32, &[phi, user]);
    }
    graphs.push(g);
    graphs
}

/// The class index finds the same first equivalent entry as the linear
/// search it replaced, over every value of each graph in a random order.
#[test]
fn equivalence_index_finds_what_the_linear_search_found() {
    let mut found = 0;
    for (n, graph) in graphs().iter().enumerate() {
        let mut r = Rng::new(n as u64);
        let mut order: Vec<ValueId> = graph.values().collect();
        for i in (1..order.len()).rev() {
            order.swap(i, r.below(i as u32 + 1) as usize);
        }
        // Each value more than once, so entries are met again.
        order.extend(order.clone().iter().take(64));
        let mut entries: Vec<ValueId> = Vec::new();
        let mut index = EquivalenceIndex::default();
        for &value in &order {
            let linear = entries
                .iter()
                .position(|&e| graph.equivalent(value, e))
                .map(|e| e as u32);
            let indexed = index.find(graph, 0, &[value], |e| {
                graph.equivalent(value, entries[e as usize])
            });
            assert_eq!(indexed, linear, "graph {n} value {value:?}");
            found += linear.is_some() as usize;
            if linear.is_none() {
                index.insert(graph, 0, &[value], entries.len() as u32);
                entries.push(value);
            }
        }
    }
    assert!(found > 1000, "{found}");
}

/// The one-pass bits answer what the walks they replaced answered.
#[test]
fn rests_on_answers_what_the_walks_answered() {
    let prefixes = [
        "BufferLoadFormat",
        "SAndB32",
        "VAdd3U32",
        "VCvtU32F32",
        "VRcpIflagF32",
    ];
    let mut hits = 0;
    for mut graph in graphs() {
        let rests_on = RestsOn::new(&graph);
        // Values made after the pass are walked.
        let late = graph.operation(ScalarOp::IAdd32, ValueType::U32, &[ValueId(0), ValueId(1)]);
        for value in graph.values().chain([late]) {
            for prefix in prefixes {
                let walked = graph.has_undefined_origin(value, prefix);
                assert_eq!(rests_on.undefined_origin(&graph, value, prefix), walked);
                hits += walked as usize;
            }
            let mut pending = vec![value];
            let mut seen = std::collections::HashSet::new();
            let mut walked = false;
            while let Some(v) = pending.pop() {
                if seen.insert(v) {
                    walked |= graph.kind(v) == ValueKind::ScalarBufferWord;
                    pending.extend(graph.operands(v).iter().copied());
                }
            }
            assert_eq!(rests_on.scalar_buffer_word(&graph, value), walked);
            hits += walked as usize;
        }
    }
    assert!(hits > 100, "{hits}");
}

/// One validator that keeps what it learned answers every value as a
/// fresh validator of the replaced algorithm does, control dependence
/// included.
#[test]
fn shared_validator_answers_what_fresh_ones_answered() {
    let mut accepted = 0;
    for (n, graph) in graphs().iter().enumerate() {
        let mut r = Rng::new(n as u64 + 7);
        for table_read_count in [0, 3] {
            let mut memo = ValidationMemo::default();
            for _ in 0..2 * graph.len() {
                let value = ValueId(r.below(graph.len() as u32));
                let mut fresh = reference::Validator::new(graph, table_read_count);
                let expected = (fresh.validate(value), fresh.control_dependent);
                let shared =
                    RuntimeValueValidator::validate_with(graph, table_read_count, &mut memo, value);
                assert_eq!(shared, expected, "graph {n} value {value:?}");
                accepted += expected.0 as usize;
            }
        }
    }
    assert!(accepted > 1000, "{accepted}");
}

/// The counts of planning (and materialising) `words` with the new
/// algorithms, and the plan.
fn plan_counts(
    words: Vec<u32>,
    user_data_count: u32,
    wave: u32,
    materialize: bool,
) -> ([u64; 5], ShaderResourcePlan) {
    crate::stack::with_large_stack(move || {
        let program = assemble(&[&words]);
        let graph = ScalarValueGraph::build(program, 0, user_data_count, None, wave).unwrap();
        reference::take_counts();
        let plan = ShaderResourcePlan::from_graph(graph, ShaderStage::Compute, 0).unwrap();
        if materialize {
            let user_data = vec![0x1000u32; user_data_count as usize];
            let read = |_| Some(0);
            let mut inputs = ResourceRuntimeInputs::new(&user_data, 0x1000);
            inputs.read_memory = Some(&read);
            inputs.read_clean_memory = Some(&read);
            materialize::materialize(&plan, &inputs).unwrap();
        }
        (reference::take_counts(), plan)
    })
    .unwrap()
}

/// `loads` `s_load_dwordx16`, the second half reading what the first half
/// read again (16 * `loads` scalar reads, half of them equivalent to one
/// before them): slots were found by comparing each read with every slot
/// before it, 2^30 comparisons at 4096 loads; now one per read met again.
#[test]
fn many_scalar_reads_plan_in_linear_steps() {
    // The small size fails fast when the search is quadratic again.
    for loads in [128u32, 4096] {
        let mut words = Vec::new();
        for i in 0..loads {
            words.extend(smem_at(4, 8, 0, (i % (loads / 2)) * 64, NULL));
        }
        words.push(S_ENDPGM);
        let (counts, plan) = plan_counts(words, 4, 32, false);
        let reads = 16 * loads as u64;
        assert_eq!(plan.table_reads.len() as u64, reads / 2);
        assert!(
            counts[Counter::Equivalent as usize] < 8 * reads,
            "{counts:?}"
        );
        assert!(
            counts[Counter::ValidatedNode as usize] < 8 * plan.graph.len() as u64,
            "{counts:?}"
        );
    }
}

/// 4000 buffer loads, each through a V# whose first word adds one more
/// register to the last (4000 sources): each source was compared with
/// every one before it.
#[test]
fn many_descriptor_sources_intern_in_linear_steps() {
    // Each of these tests runs a small size first: a quadratic path fails
    // its count there in moments instead of running long at the large size.
    for loads in [250, 4000] {
        let mut words = Vec::new();
        for _ in 0..loads {
            words.push(sop2(OP_S_XOR_B32, 4, 4, 8));
            words.extend(buffer_load_dword(1, 0, 4));
        }
        words.push(S_ENDPGM);
        let (counts, plan) = plan_counts(words, 16, 32, false);
        assert_eq!(plan.descriptor_sources.len(), loads);
        assert!(
            counts[Counter::Equivalent as usize] < 4 * plan.graph.len() as u64,
            "{counts:?}"
        );
    }
}

/// `loads` buffer loads after a join of `branches` branches, each through a
/// V# loaded from an address that adds two registers merged by phis. All
/// those phis had one class, so each address was compared with every other.
#[test]
fn addresses_behind_merging_phis_intern_in_linear_steps() {
    let program = |loads: u32, branches: u32| {
        let mut words = Vec::new();
        for r in 16..80 {
            words.push(s_mov_b32(r, LITERAL));
            words.push(0x800);
        }
        // Each branch skips to the join; falling through sets new values.
        let skip = 2 * 64 + branches - 1;
        for b in 0..branches {
            words.push(sopp(OP_S_CBRANCH_SCC1, (skip - b) as i16));
        }
        for r in 16..80 {
            words.push(s_mov_b32(r, LITERAL));
            words.push(0x900 + r);
        }
        for i in 0..loads {
            let (a, b) = (16 + i % 64, 16 + (i / 64) % 64);
            // s100 = a + b; s101 = s1; s[104:107] = load s[100:101].
            words.push(sop2(OP_S_ADD_U32, 100, a, b));
            words.push(s_mov_b32(101, 1));
            // SMEM names the base as a register pair (50 is s[100:101]).
            words.extend(smem_at(2, 104, 50, 0, NULL));
            words.extend(buffer_load_dword(1, 0, 104));
        }
        words.push(S_ENDPGM);
        words
    };
    let mut steps = Vec::new();
    for loads in [300, 1200] {
        let (counts, _) = plan_counts(program(loads, 60), 16, 32, false);
        steps.push(counts[Counter::Equivalent as usize]);
    }
    // Before the fix: 11.5 million steps at 300 loads, and 184 million at
    // 1,200. Quadratic growth is about 16 times as many steps for 4 times the
    // loads; this takes about 3.6 times.
    assert!(steps[1] < 6 * steps[0] && steps[1] < 64 * 1200, "{steps:?}");
}

/// A V# word behind a 4000-instruction chain, read by 400 buffer loads:
/// each load walked the whole chain several times.
#[test]
fn buffer_loads_behind_a_long_chain_plan_in_linear_steps() {
    for (chain, loads) in [(250, 100), (4000, 400)] {
        let mut words = Vec::new();
        for _ in 0..chain {
            words.push(sop1(0x2C, 4, 4));
        }
        for _ in 0..loads {
            words.extend(buffer_load_dword(1, 0, 4));
        }
        words.push(S_ENDPGM);
        let (counts, plan) = plan_counts(words, 16, 32, true);
        let nodes = plan.graph.len() as u64;
        for counter in [
            Counter::ValidatedNode,
            Counter::DerivableNode,
            Counter::WalkedNode,
        ] {
            assert!(
                counts[counter as usize] < 4 * nodes,
                "{counter:?} {counts:?} {nodes}"
            );
        }
    }
}

/// 3000 first-lane reads of a value behind 7000 vector operations: the
/// evaluator and the validator kept each value once per read's active
/// mask (21 million results, over 1 GB).
#[test]
fn first_lane_reads_keep_each_value_once() {
    for (chain, reads) in [(500, 250), (7000, 3000)] {
        let mut words = vec![vop1(OP_V_MOV_B32, 1, 2)];
        for _ in 0..chain {
            words.push(vop2(OP_V_XOR_B32, 1, 2, 1));
        }
        for _ in 0..reads {
            words.extend([
                sop1(OP_S_MOV_B32, EXEC_LO, 3),
                vop1(OP_V_READFIRSTLANE_B32, 5, 256 + 1),
                sop2(OP_S_XOR_B32, 4, 4, 5),
            ]);
        }
        words.extend(buffer_load_dword(1, 0, 4));
        words.push(S_ENDPGM);
        let (counts, plan) = plan_counts(words, 16, 32, true);
        let nodes = plan.graph.len() as u64;
        for counter in [Counter::EvaluatorEntry, Counter::ValidatedNode] {
            assert!(
                counts[counter as usize] < 4 * nodes,
                "{counter:?} {counts:?} {nodes}"
            );
        }
    }
}

/// A value a first-lane read's mask changes is kept per mask, also behind
/// a flattened-table word; the others once.
#[test]
fn values_under_an_active_mask_are_kept_per_mask() {
    let mut p = plan(assemble(&[&[S_ENDPGM]]), ShaderStage::Compute, 4);
    let g = &mut p.graph;
    let (five, seven) = (g.constant(5), g.constant(7));
    // EXEC from user data s3 (zero): outside a first-lane read the select
    // takes 7; under that mask, its active arm 5.
    let mask = g.user_data(3);
    let selected = g.select(mask, five, seven);
    let read = g.first_lane(selected, mask, 0x40);
    let both = g.operation(ScalarOp::IAdd32, ValueType::U32, &[selected, read]);
    let word = g.resource_table_word(0);
    let word_read = g.first_lane(word, mask, 0x44);
    let word_both = g.operation(ScalarOp::IAdd32, ValueType::U32, &[word, word_read]);
    let shared = g.operation(ScalarOp::Xor32, ValueType::U32, &[five, mask]);
    let shared_read = g.first_lane(shared, mask, 0x48);
    let shared_both = g.operation(ScalarOp::IAdd32, ValueType::U32, &[shared, shared_read]);
    p.table_reads.push(ResourceTableRead {
        value: selected,
        flat_offset: 0,
    });
    let user_data = [0u32; 4];
    let run = || {
        reference::take_counts();
        let e = RuntimeValueEvaluator::new(&p, ResourceRuntimeInputs::new(&user_data, 0));
        let values = [
            e.evaluate(both),
            e.evaluate(word_both),
            e.evaluate(shared_both),
        ];
        (
            values,
            reference::take_counts()[Counter::EvaluatorEntry as usize],
        )
    };
    let (values, entries) = run();
    assert_eq!(values, [Some(12), Some(12), Some(10)]);
    assert_eq!(reference::with_old(run).0, values);
    // The replaced evaluator kept `shared` and `mask` under the mask too.
    assert_eq!(reference::with_old(run).1, entries + 2);
}

/// `has_only_image_consumers` finds instructions and blocks by binary
/// search, as `Program::index_of_pc` and `ControlFlowGraph::block_of` do:
/// both ascend by pc.
#[test]
fn instructions_and_blocks_ascend_by_pc() {
    let mut blocks = 0;
    for graph in graphs() {
        let instructions = &graph.program().instructions;
        assert!(instructions.windows(2).all(|w| w[0].pc < w[1].pc));
        let flow = graph.control_flow();
        assert!(flow.blocks.windows(2).all(|w| w[0].end_pc <= w[1].start_pc));
        blocks += flow.blocks.len();
    }
    assert!(blocks > 300, "{blocks}");
}
