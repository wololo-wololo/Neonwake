use nw_gpu::{
    decode::{
        Access, Compare, Draw, Groups, IndexType, Location, MAX_BUFFERS, MAX_SUBMISSION_DWORDS, Op,
        Queue, Reason, RegSpace, decode, reg,
    },
    pm4::{self, op},
    type3_header,
};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};

const BASE: u64 = 0x12_0000_0000;
const SIZE: usize = 20 * 1024 * 1024;

fn memory() -> Memory {
    let m = Memory::new(SIZE);
    let b = m.allocate(SIZE).unwrap();
    m.map(
        ByteRange::new(GuestVa(BASE), SIZE as u64).unwrap(),
        b,
        0,
        Protection::ReadWrite,
    )
    .unwrap();
    m
}

fn put(m: &Memory, address: u64, words: &[u32]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    m.write_exact(GuestVa(address), &bytes).unwrap();
}

fn packet(opcode: u32, payload: &[u32]) -> Vec<u32> {
    let mut words = vec![type3_header(payload.len() as u32 + 1, opcode, 0, false, false).unwrap()];
    words.extend_from_slice(payload);
    words
}

/// Compute packets set the header's shader-type bit, which selects the
/// compute SET_BASE.
fn compute_packet(opcode: u32, payload: &[u32]) -> Vec<u32> {
    let mut words = packet(opcode, payload);
    words[0] |= 2;
    words
}

fn ib(address: u64, dwords: u32, chain: bool) -> Vec<u32> {
    packet(
        op::INDIRECT_BUFFER,
        &[
            address as u32,
            (address >> 32) as u32,
            dwords | u32::from(chain) << 20,
        ],
    )
}

fn sh(offset: u32, values: &[u32]) -> Vec<u32> {
    let mut payload = vec![offset];
    payload.extend_from_slice(values);
    packet(op::SET_SH_REG, &payload)
}

fn compute_state(shader: u64) -> Vec<u32> {
    [
        sh(reg::COMPUTE_NUM_THREAD_X, &[64, 1, 1]),
        sh(
            reg::COMPUTE_PGM_LO,
            &[(shader >> 8) as u32, (shader >> 40) as u32],
        ),
    ]
    .concat()
}

fn run(
    m: &Memory,
    queue: Queue,
    words: &[u32],
) -> Result<nw_gpu::decode::Decoded, nw_gpu::decode::Error> {
    put(m, BASE, words);
    decode(m, queue, GuestVa(BASE), words.len() as u32)
}

fn reason(m: &Memory, queue: Queue, words: &[u32]) -> Reason {
    run(m, queue, words).unwrap_err().reason
}

#[test]
fn dispatch_records_registers_program_threads_and_order() {
    let m = memory();
    let shader = 0x1234_5678_9A00;
    let words = [
        compute_state(shader),
        packet(op::DISPATCH_DIRECT, &[4, 2, 1, 1]),
    ]
    .concat();
    let d = run(&m, Queue::Compute, &words).unwrap();
    assert_eq!(d.buffers.len(), 1);
    assert_eq!(d.commands.len(), 3);
    assert_eq!(
        d.commands[0].op,
        Op::SetRegisters {
            space: RegSpace::Sh,
            offset: reg::COMPUTE_NUM_THREAD_X,
            values: 0..3
        }
    );
    assert_eq!(
        d.data,
        [64, 1, 1, (shader >> 8) as u32, (shader >> 40) as u32]
    );
    assert_eq!(
        d.commands[2].op,
        Op::Dispatch {
            groups: Groups::Direct([4, 2, 1]),
            shader: GuestVa(shader),
            threads: [64, 1, 1],
        }
    );
    assert_eq!(
        d.commands[2].at,
        Location {
            buffer: 0,
            offset: 9
        }
    );
    assert_eq!(d.commands[2].op.accesses().count(), 0);
}

#[test]
fn missing_or_cleared_state_is_reported_not_guessed() {
    let m = memory();
    let dispatch = packet(op::DISPATCH_DIRECT, &[1, 1, 1, 1]);
    assert_eq!(
        reason(&m, Queue::Compute, &dispatch),
        Reason::MissingState {
            what: "COMPUTE_PGM_LO"
        }
    );
    let disabled = [
        compute_state(0x1000),
        packet(op::DISPATCH_DIRECT, &[1, 1, 1, 0]),
    ]
    .concat();
    assert!(matches!(
        reason(&m, Queue::Compute, &disabled),
        Reason::UnsupportedField { .. }
    ));
    let indirect = [
        compute_state(0x1000),
        packet(op::DISPATCH_INDIRECT, &[0, 1]),
    ]
    .concat();
    assert_eq!(
        reason(&m, Queue::Compute, &indirect),
        Reason::MissingState { what: "SET_BASE" }
    );
    // The same offsets in another register space are not compute state.
    let elsewhere = [
        packet(
            op::SET_CONTEXT_REG,
            &[reg::COMPUTE_NUM_THREAD_X, 64, 1, 1, 0, 0, 0x10, 0],
        ),
        packet(op::DISPATCH_DIRECT, &[1, 1, 1, 1]),
    ]
    .concat();
    assert_eq!(
        reason(&m, Queue::Graphics, &elsewhere),
        Reason::MissingState {
            what: "COMPUTE_PGM_LO"
        }
    );
    // CLEAR_STATE is passed on and leaves compute (SH) registers alone.
    let words = [
        compute_state(0x1000),
        packet(op::SET_CONTEXT_REG, &[5, 9]),
        packet(op::CLEAR_STATE, &[0]),
        packet(op::NUM_INSTANCES, &[1]),
        packet(op::DRAW_INDEX_AUTO, &[3, 2]),
        packet(op::DISPATCH_DIRECT, &[1, 1, 1, 1]),
    ]
    .concat();
    let d = run(&m, Queue::Graphics, &words).unwrap();
    assert_eq!(d.commands[3].op, Op::ClearState);
    assert_eq!(
        d.commands[4].op,
        Op::Draw(Draw::Auto {
            vertices: 3,
            instances: 1
        })
    );
    assert!(matches!(d.commands[5].op, Op::Dispatch { .. }));
}

#[test]
fn indirect_dispatch_and_draws_report_their_argument_and_index_ranges() {
    let m = memory();
    let args = BASE + 0x1000;
    let base = |compute: bool| {
        let payload = [1, args as u32, (args >> 32) as u32];
        if compute {
            compute_packet(op::SET_BASE, &payload)
        } else {
            packet(op::SET_BASE, &payload)
        }
    };
    let compute = [
        compute_state(0x2000),
        base(true),
        compute_packet(op::DISPATCH_INDIRECT, &[12, 1]),
    ]
    .concat();
    let d = run(&m, Queue::Compute, &compute).unwrap();
    let range = |a, n| ByteRange::new(GuestVa(a), n).unwrap();
    assert_eq!(
        d.commands.last().unwrap().op.accesses().collect::<Vec<_>>(),
        [Access {
            range: range(args + 12, 12),
            write: false
        }]
    );
    let index = BASE + 0x2000;
    let graphics = [
        base(false),
        packet(op::INDEX_TYPE, &[1]),
        packet(op::NUM_INSTANCES, &[2]),
        packet(
            op::DRAW_INDEX_2,
            &[10, index as u32, (index >> 32) as u32, 6, 0],
        ),
        packet(op::INDEX_BASE, &[index as u32, (index >> 32) as u32]),
        packet(op::INDEX_BUFFER_SIZE, &[10]),
        packet(op::DRAW_INDIRECT, &[0, 0, 0, 2]),
        packet(op::DRAW_INDEX_INDIRECT, &[16, 0, 0, 0]),
    ]
    .concat();
    let d = run(&m, Queue::Graphics, &graphics).unwrap();
    let draws: Vec<_> = d.commands.iter().map(|c| c.op.clone()).collect();
    assert_eq!(
        draws,
        [
            Op::Draw(Draw::Indexed {
                indices: Some(range(index, 24)),
                count: 6,
                index: IndexType::U32,
                instances: 2
            }),
            Op::Draw(Draw::Indirect {
                args: range(args, 16)
            }),
            Op::Draw(Draw::IndexedIndirect {
                args: range(args + 16, 20),
                indices: range(index, 40),
                index: IndexType::U32
            }),
        ]
    );
    // An index count beyond the declared size, a wrong source select and an
    // opaque draw are each rejected.
    for words in [
        packet(op::DRAW_INDEX_2, &[5, index as u32, 0x12, 6, 0]),
        packet(op::DRAW_INDEX_AUTO, &[3, 0]),
        packet(op::DRAW_INDEX_AUTO, &[3, 2 | 1 << 6]),
    ] {
        let words = [
            packet(op::INDEX_TYPE, &[0]),
            packet(op::NUM_INSTANCES, &[1]),
            words,
        ]
        .concat();
        assert!(matches!(
            reason(&m, Queue::Graphics, &words),
            Reason::UnsupportedField { .. }
        ));
    }
}

#[test]
fn writes_copies_waits_and_releases_report_reads_and_writes() {
    let m = memory();
    let a = BASE + 0x4000;
    let (lo, hi) = (a as u32, (a >> 32) as u32);
    let words = [
        packet(op::WRITE_DATA, &[5 << 8, lo, hi, 7, 8]),
        packet(op::DMA_DATA, &[0, lo, hi, lo + 0x100, hi, 64]),
        packet(op::DMA_DATA, &[2 << 29, 0xAB, 0, lo + 0x200, hi, 16]),
        packet(op::WAIT_REG_MEM, &[1 << 4 | 3, lo, hi, 1, !0, 10]),
        packet(
            op::RELEASE_MEM,
            &[0x28, 2 << 29 | 1 << 24, lo + 0x300, hi, 5, 6, 0],
        ),
        packet(op::EVENT_WRITE, &[0x14]),
        packet(op::ACQUIRE_MEM, &[0, 0, 0, 0, 0, 0]),
    ]
    .concat();
    let d = run(&m, Queue::Graphics, &words).unwrap();
    let r = |offset, n| ByteRange::new(GuestVa(a + offset), n).unwrap();
    let ops: Vec<_> = d.commands.iter().map(|c| c.op.clone()).collect();
    assert_eq!(
        ops,
        [
            Op::WriteData {
                dst: r(0, 8),
                values: 0..2
            },
            Op::Copy {
                src: r(0, 64),
                dst: r(0x100, 64)
            },
            Op::Fill {
                dst: r(0x200, 16),
                value: 0xAB
            },
            Op::Wait {
                address: r(0, 4),
                compare: Compare::Equal,
                reference: 1,
                mask: !0
            },
            Op::Release {
                event: 0x28,
                write: Some((r(0x300, 8), 6 << 32 | 5)),
                interrupt: true
            },
            Op::Event { event: 0x14 },
            Op::Acquire,
        ]
    );
    assert_eq!(d.data, [7, 8]);
    let writes: Vec<_> = d
        .commands
        .iter()
        .flat_map(|c| c.op.accesses())
        .filter(|a| a.write)
        .map(|a| a.range)
        .collect();
    assert_eq!(writes, [r(0, 8), r(0x100, 64), r(0x200, 16), r(0x300, 8)]);
    // Unsupported variants are explicit.
    for (words, field) in [
        (packet(op::WRITE_DATA, &[0, lo, hi, 1]), "destination"),
        (
            packet(op::WAIT_REG_MEM, &[3, lo, hi, 1, 1, 1]),
            "register wait",
        ),
        (
            packet(op::RELEASE_MEM, &[0, 3 << 29, lo, hi, 0, 0, 0]),
            "data select",
        ),
        (
            packet(op::DMA_DATA, &[1 << 29, lo, hi, lo, hi, 4]),
            "source",
        ),
        (packet(op::EVENT_WRITE, &[0, lo, hi]), "event with address"),
    ] {
        assert_eq!(
            reason(&m, Queue::Graphics, &words),
            Reason::UnsupportedField {
                opcode: pm4::opcode(words[0]),
                field
            }
        );
    }
    assert_eq!(
        reason(
            &m,
            Queue::Graphics,
            &packet(op::WAIT_REG_MEM, &[1 << 4 | 7, lo, hi, 0, 0, 0])
        ),
        Reason::Malformed {
            opcode: op::WAIT_REG_MEM
        }
    );
    assert_eq!(
        reason(
            &m,
            Queue::Graphics,
            &packet(op::RELEASE_MEM, &[0, 2 << 29, lo + 4, hi, 0, 0, 0])
        ),
        Reason::Misaligned { address: a + 4 }
    );
}

#[test]
fn calls_return_chains_do_not_and_depth_and_cycles_are_bounded() {
    let m = memory();
    let (one, two) = (BASE + 0x1_0000, BASE + 0x2_0000);
    put(&m, one, &packet(op::EVENT_WRITE, &[1]));
    put(&m, two, &packet(op::EVENT_WRITE, &[2]));
    let words = [
        ib(one, 2, false),
        packet(op::EVENT_WRITE, &[3]),
        ib(two, 2, true),
        packet(op::EVENT_WRITE, &[4]),
    ]
    .concat();
    let d = run(&m, Queue::Graphics, &words).unwrap();
    let events: Vec<_> = d
        .commands
        .iter()
        .map(|c| match c.op {
            Op::Event { event } => (event, c.at.buffer),
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(events, [(1, 1), (3, 0), (2, 2)]);
    assert_eq!(d.buffers[1].range, ByteRange::new(GuestVa(one), 8).unwrap());

    // A called buffer can't call again.
    put(&m, one, &ib(two, 2, false));
    assert_eq!(
        reason(&m, Queue::Graphics, &ib(one, 4, false)),
        Reason::CallDepth
    );
    // A called buffer may chain, which stays at its level.
    put(&m, one, &ib(two, 2, true));
    let d = run(&m, Queue::Graphics, &ib(one, 4, false)).unwrap();
    assert_eq!(d.buffers.len(), 3);
    // Chaining back to a buffer already chained to is a cycle.
    put(&m, one, &ib(two, 4, true));
    put(&m, two, &ib(one, 4, true));
    assert_eq!(
        reason(&m, Queue::Graphics, &ib(one, 4, true)),
        Reason::ChainCycle { address: one }
    );
    for (words, expected) in [
        (ib(one, 0, false), Reason::EmptyBuffer),
        (
            ib(one + 2, 4, false),
            Reason::Misaligned { address: one + 2 },
        ),
        (
            ib(0x10, 4, false),
            Reason::Memory {
                address: 0x10,
                error: nw_memory::Error::OutOfBounds,
            },
        ),
    ] {
        assert_eq!(reason(&m, Queue::Graphics, &words), expected);
    }
}

#[test]
fn commands_produced_or_changed_by_the_submission_are_rejected() {
    let m = memory();
    let target = BASE + 0x3_0000;
    let (lo, hi) = (target as u32, (target >> 32) as u32);
    put(&m, target, &packet(op::EVENT_WRITE, &[1]));
    let produced = [
        packet(op::WRITE_DATA, &[5 << 8, lo, hi, 0]),
        ib(target, 2, false),
    ]
    .concat();
    assert_eq!(
        reason(&m, Queue::Graphics, &produced),
        Reason::GpuProducedCommands { address: target }
    );
    let changed = [
        ib(target, 2, false),
        packet(op::DMA_DATA, &[2 << 29, 0, 0, lo + 4, hi, 4]),
    ]
    .concat();
    assert_eq!(
        reason(&m, Queue::Graphics, &changed),
        Reason::WritesCommands {
            address: target + 4
        }
    );
    // The submitted buffer itself counts too.
    let own = packet(
        op::WRITE_DATA,
        &[5 << 8, BASE as u32, (BASE >> 32) as u32, 0],
    );
    assert_eq!(
        reason(&m, Queue::Graphics, &own),
        Reason::WritesCommands { address: BASE }
    );
    // Writes next to, not over, a fetched buffer are fine.
    let beside = [
        ib(target, 2, false),
        packet(op::WRITE_DATA, &[5 << 8, lo + 8, hi, 0]),
    ]
    .concat();
    assert!(run(&m, Queue::Graphics, &beside).is_ok());
}

#[test]
fn unsupported_framing_and_queue_errors_name_their_packet() {
    let m = memory();
    let prefix = packet(op::EVENT_WRITE, &[1]);
    for (bad, expected) in [
        (
            packet(op::SET_PREDICATION, &[0, 0, 0]),
            Reason::UnsupportedOpcode(op::SET_PREDICATION),
        ),
        (
            packet(op::COND_EXEC, &[0, 0, 0, 0]),
            Reason::UnsupportedOpcode(op::COND_EXEC),
        ),
        (packet(0xEE, &[0]), Reason::UnsupportedOpcode(0xEE)),
        (
            packet(op::SET_SH_REG, &[0x3FF, 1, 2]),
            Reason::RegisterRange {
                opcode: op::SET_SH_REG,
            },
        ),
        (
            packet(op::SET_SH_REG, &[0]),
            Reason::Malformed {
                opcode: op::SET_SH_REG,
            },
        ),
        (
            packet(op::DISPATCH_DIRECT, &[1, 1, 1]),
            Reason::Malformed {
                opcode: op::DISPATCH_DIRECT,
            },
        ),
        (
            vec![0x4000_0000],
            Reason::Framing(nw_gpu::Error::UnsupportedType {
                offset: 2,
                packet_type: 1,
            }),
        ),
    ] {
        let words = [prefix.clone(), bad].concat();
        let error = run(&m, Queue::Graphics, &words).unwrap_err();
        assert_eq!(
            error.at,
            Some(Location {
                buffer: 0,
                offset: 2
            })
        );
        assert_eq!(error.reason, expected);
    }
    // The last register of a space can be written; one past it can't.
    assert!(run(&m, Queue::Graphics, &packet(op::SET_SH_REG, &[0x3FF, 1])).is_ok());
    let truncated = [
        prefix.clone(),
        vec![type3_header(4, op::EVENT_WRITE, 0, false, false).unwrap()],
    ]
    .concat();
    assert!(matches!(
        reason(&m, Queue::Graphics, &truncated),
        Reason::Framing(nw_gpu::Error::Truncated { .. })
    ));
    for graphics in [
        packet(op::SET_CONTEXT_REG, &[0, 1]),
        packet(op::DRAW_INDEX_AUTO, &[3, 2]),
        packet(op::NUM_INSTANCES, &[1]),
        packet(op::CLEAR_STATE, &[0]),
    ] {
        assert_eq!(
            reason(&m, Queue::Compute, &graphics),
            Reason::WrongQueue {
                opcode: pm4::opcode(graphics[0])
            }
        );
    }
    // Fillers and NOPs decode to nothing.
    let quiet = [vec![pm4::FILLER], packet(op::NOP, &[0xDEAD])].concat();
    assert!(run(&m, Queue::Compute, &quiet).unwrap().commands.is_empty());
}

#[test]
fn buffer_and_dword_budgets_are_checked_before_fetching() {
    let m = memory();
    // MAX_BUFFERS one-packet buffers in a chain: the last chain is one too many.
    let at = |i: u64| BASE + 0x10_0000 + i * 16;
    for i in 0..MAX_BUFFERS as u64 {
        put(&m, at(i), &ib(at(i + 1), 4, true));
    }
    let d = decode(&m, Queue::Graphics, GuestVa(at(0)), 4);
    assert_eq!(d.unwrap_err().reason, Reason::Budget);
    put(
        &m,
        at(MAX_BUFFERS as u64 - 1),
        &[packet(op::EVENT_WRITE, &[1]), vec![pm4::FILLER; 2]].concat(),
    );
    let d = decode(&m, Queue::Graphics, GuestVa(at(0)), 4).unwrap();
    assert_eq!(d.buffers.len(), MAX_BUFFERS);

    // With the calling buffer counted, three calls of the largest buffer fit
    // the dword budget and a fourth doesn't.
    let big = BASE + 0x20_0000;
    let dwords = 0xF_FFFF;
    put(&m, big, &vec![pm4::FILLER; dwords as usize]);
    assert!(3 * dwords as usize + 12 <= MAX_SUBMISSION_DWORDS);
    assert!(4 * dwords as usize + 16 > MAX_SUBMISSION_DWORDS);
    let calls = |n| {
        (0..n)
            .flat_map(|_| ib(big, dwords, false))
            .collect::<Vec<_>>()
    };
    assert!(run(&m, Queue::Graphics, &calls(3)).is_ok());
    assert_eq!(reason(&m, Queue::Graphics, &calls(4)), Reason::Budget);
}

#[test]
fn work_grows_linearly_with_the_submission() {
    // Counts, not timings: commands, fetched buffers and data per size.
    let m = memory();
    for n in [16u32, 256, 4096] {
        let words: Vec<u32> = (0..n)
            .flat_map(|i| packet(op::SET_UCONFIG_REG, &[i % 0x4000, i]))
            .collect();
        let d = run(&m, Queue::Graphics, &words).unwrap();
        assert_eq!(d.commands.len(), n as usize);
        assert_eq!(d.data.len(), n as usize);
        assert_eq!(d.buffers.len(), 1);
    }
}
