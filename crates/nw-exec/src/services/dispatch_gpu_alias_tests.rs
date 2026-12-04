use super::*;
use nw_gpu::builder::MAX_NOP_DWORDS;

#[test]
fn nop_builders_refuse_self_aliased_output_and_allow_adjacent_backing_ranges() {
    const BASE: u64 = 0x40_0000_0000;
    const CHUNK: u64 = MAX_NOP_DWORDS as u64 * 4;
    const DWORDS: u64 = MAX_NOP_DWORDS as u64 + 1;
    const SENTINEL: [u8; 8] = [0x6a; 8];
    for service in [Service::GpuCommandNop, Service::GpuCommandSetNop] {
        for aliases in [true, false] {
            let memory = memory();
            let backing = memory.allocate((2 * CHUNK) as usize).unwrap();
            for (at, offset) in [(BASE, 0), (BASE + CHUNK, if aliases { 0 } else { CHUNK })] {
                memory
                    .map(
                        ByteRange::new(GuestVa(at), CHUNK).unwrap(),
                        backing,
                        offset,
                        Protection::ReadWrite,
                    )
                    .unwrap();
                memory.write_exact(GuestVa(at), &SENTINEL).unwrap();
            }
            let before = object(BASE, BASE, BASE + 2 * CHUNK, 0);
            memory.write_exact(GuestVa(CB), &before).unwrap();
            let mut session = Session::new(&memory);
            let worker = session.spawn(move |g| {
                let at = if service == Service::GpuCommandNop {
                    CB
                } else {
                    BASE
                };
                let answer = g.call(service, &[at, DWORDS])?;
                let head = |g: &mut Guest, at| {
                    let header = u32::from_le_bytes(g.read(at, 4).try_into().unwrap());
                    nw_gpu::pm4::packet_size(header)
                };
                Ok::<_, Error>((
                    answer,
                    head(g, BASE),
                    head(g, BASE + CHUNK),
                    g.read(CB, COMMAND_BUFFER_LEN as usize),
                ))
            });
            let run = session.run(|| worker.is_finished());
            let answer = worker.join().unwrap();
            if aliases {
                assert_eq!(run, Err(Error::UnsupportedProfile), "{service:?}");
                assert_eq!(answer, Err(Error::Closed));
                for at in [BASE, BASE + CHUNK] {
                    let mut head = [0; 8];
                    memory.read_exact(GuestVa(at), &mut head).unwrap();
                    assert_eq!(head, SENTINEL, "refusal must precede the first write");
                }
                let mut after = [0; COMMAND_BUFFER_LEN as usize];
                memory.read_exact(GuestVa(CB), &mut after).unwrap();
                assert_eq!(after, before, "refusal must preserve the cursor");
            } else {
                assert_eq!(run, Ok(()));
                let (answer, first, last, after) = answer.unwrap();
                assert_eq!(answer, BASE as i64);
                assert_eq!((first, last), (MAX_NOP_DWORDS, 1));
                let cursor = if service == Service::GpuCommandNop {
                    BASE + DWORDS * 4
                } else {
                    BASE
                };
                assert_eq!(after, object(BASE, cursor, BASE + 2 * CHUNK, 0));
                session.finish();
            }
        }
    }
}
