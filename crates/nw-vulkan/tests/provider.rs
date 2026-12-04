//! GPU submission and display provider backends end to end (#141): command
//! ingestion from canonical memory, buffer registration, completion and
//! flips, with invalid and stale resources. Validation layer required.

use nw_gpu::authoring::*;
use nw_gpu::decode::{Queue, Reason};
use nw_memory::{ByteRange, GuestVa, Memory, Protection};
use nw_shader::testing::{asm::*, buffer_descriptor};
use nw_vulkan::provider::{Attributes, Error, PixelFormat, Provider};
use nw_vulkan::schedule::Scheduler;

const CODE: u64 = 0x20_0000_0000;
const COMMANDS: u64 = 0x20_0001_0000;
const FRAME: u64 = 0x20_0010_0000;
const SOURCE: u64 = 0x20_0020_0000;
const FLAG: u64 = 0x20_0030_0000;
/// A 16x8 RGBA8 buffer: 128 pixels, one per thread of two 64-thread groups.
const PIXELS: u32 = 128;
const ATTRIBUTES: Attributes = Attributes {
    width: 16,
    height: 8,
    pitch: 16,
    format: PixelFormat::Rgba8,
};

/// `frame[i] = source[i] + s8`, groups of 64, workgroup ID X in s9.
fn program() -> Vec<u32> {
    let mut code = vop3(0x143, 0, 9, inline_u32(64), vgpr(0));
    code.extend(mubuf(
        OP_BUFFER_LOAD_DWORD,
        1,
        0,
        0,
        inline_u32(0),
        0,
        true,
        false,
        false,
    ));
    code.push(sopp(0x0C, 0));
    code.push(vop2(0x25, 1, 8, 1));
    code.extend(mubuf(
        OP_BUFFER_STORE_DWORD,
        1,
        0,
        1,
        inline_u32(0),
        0,
        true,
        false,
        false,
    ));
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

fn memory() -> Memory {
    let m = Memory::new(8 << 20);
    for (base, size) in [
        (CODE, 4096),
        (COMMANDS, 4096),
        (FRAME, 4096),
        (SOURCE, 4096),
        (FLAG, 4096),
    ] {
        let b = m.allocate(size).unwrap();
        m.map(
            ByteRange::new(GuestVa(base), size as u64).unwrap(),
            b,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
    }
    m.write_exact(GuestVa(CODE), &bytes(&program())).unwrap();
    // Enough source for the widest format's frame.
    let source: Vec<u32> = (0..2 * PIXELS).map(|i| 0xFF00_0000 | i).collect();
    m.write_exact(GuestVa(SOURCE), &bytes(&source)).unwrap();
    m
}

/// The frame's commands: shade the frame buffer from the source with
/// `addend`, then release a flag with an interrupt.
fn commands(addend: u32, flag: u32) -> Vec<u32> {
    shade(PIXELS, addend, flag)
}

/// Commands that shade `words` (a multiple of 64) dwords of the frame from
/// the source with `addend`, then release a flag with an interrupt.
fn shade(words: u32, addend: u32, flag: u32) -> Vec<u32> {
    let v = |base| buffer_descriptor(base, 4, words, 0x1101_6FAC);
    [
        compute_program(CODE, [64, 1, 1], 0, rsrc2(9, [true, false, false], 1, 0)),
        user_data(&[&v(SOURCE)[..], &v(FRAME)[..], &[addend]].concat()),
        dispatch([words / 64, 1, 1], false),
        release(FLAG, flag),
    ]
    .concat()
}

fn providers(m: &Memory) -> Vec<Provider> {
    let n = nw_vulkan::discover().unwrap().len();
    let found: Vec<_> = (0..n)
        .filter_map(|i| Scheduler::new(m.clone(), i, 8, 64 << 20).ok())
        .map(Provider::new)
        .collect();
    assert!(!found.is_empty());
    found
}

fn submit(p: &mut Provider, m: &Memory, words: &[u32]) -> Result<u64, Error> {
    m.write_exact(GuestVa(COMMANDS), &bytes(words)).unwrap();
    p.submit(Queue::Compute, GuestVa(COMMANDS), words.len() as u32)
        .map(|(id, _)| id)
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn submissions_render_registered_buffers_that_flip_in_order() {
    let m = memory();
    for mut p in providers(&m) {
        let display = p.open_display().unwrap();
        p.register_buffer(display, 0, GuestVa(FRAME), ATTRIBUTES)
            .unwrap();
        assert_eq!(p.attributes(display, 0), Ok(ATTRIBUTES));
        let mut versions = Vec::new();
        for (frame, addend) in [(1u32, 10u32), (2, 20)] {
            let id = submit(&mut p, &m, &commands(addend, frame)).unwrap();
            assert!(p.completed(id));
            assert!(!p.completed(id + 1), "a submission never made");
            // Ingested commands ran: the frame holds this submission's pixels.
            let expected: Vec<u32> = (0..PIXELS).map(|i| (0xFF00_0000 | i) + addend).collect();
            assert_eq!(read(&m, FRAME, PIXELS as usize), expected);
            assert_eq!(read(&m, FLAG, 1), [frame]);
            let flip = p.flip(display, 0, u64::from(frame) << 32 | 7).unwrap();
            assert_eq!(flip.after, id, "after the submission that rendered it");
            assert_eq!(flip.argument, u64::from(frame) << 32 | 7);
            let shown = flip.shown.unwrap();
            assert_eq!(shown.index, 0);
            versions.push(shown.version);
        }
        assert!(
            versions[1] > versions[0],
            "the second flip shows newer bytes"
        );
        let (count, last) = p.flip_status(display).unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            last.and_then(|f| f.shown).map(|s| s.version),
            Some(versions[1])
        );
        // A blank flip shows no buffer and counts as a flip.
        let blank = p.blank(display, 9).unwrap();
        assert_eq!((blank.shown, blank.argument, blank.after), (None, 9, 2));
        assert_eq!(p.flip_status(display).unwrap(), (3, Some(blank)));
        assert!(p.scheduler().validation_messages().is_empty());
        p.scheduler().finish().unwrap();
    }
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn invalid_and_stale_resources_are_refused() {
    let m = memory();
    for mut p in providers(&m) {
        let display = p.open_display().unwrap();
        // Handles and indices.
        assert_eq!(p.flip(display + 1, 0, 0), Err(Error::InvalidDisplay));
        assert_eq!(p.flip(0, 0, 0), Err(Error::InvalidDisplay));
        assert_eq!(p.flip(display, 0, 0), Err(Error::InvalidBuffer));
        assert_eq!(
            p.register_buffer(display, 99, GuestVa(FRAME), ATTRIBUTES),
            Err(Error::InvalidBuffer)
        );
        // Attributes and ranges.
        let mut bad = ATTRIBUTES;
        bad.pitch = 15;
        assert_eq!(
            p.register_buffer(display, 0, GuestVa(FRAME), bad),
            Err(Error::InvalidAttributes)
        );
        let mut large = ATTRIBUTES;
        large.height = 65; // The 4 KiB mapping holds 64 rows of 64 bytes.
        assert!(matches!(
            p.register_buffer(display, 0, GuestVa(FRAME), large),
            Err(Error::InvalidRange(_))
        ));
        assert!(matches!(
            p.register_buffer(display, 0, GuestVa(0x30_0000_0000), ATTRIBUTES),
            Err(Error::InvalidRange(_))
        ));
        p.register_buffer(display, 0, GuestVa(FRAME), ATTRIBUTES)
            .unwrap();
        assert_eq!(
            p.register_buffer(display, 0, GuestVa(FRAME), ATTRIBUTES),
            Err(Error::BufferInUse)
        );
        // Malformed commands are refused at ingestion with their reason.
        let truncated = [packet(nw_gpu::pm4::op::DISPATCH_DIRECT, &[1, 1])].concat();
        match submit(&mut p, &m, &truncated) {
            Err(Error::Decode(e)) => assert!(matches!(e.reason, Reason::Malformed { .. })),
            other => panic!("{other:?}"),
        }
        // Stale: the buffer's mapping is replaced after registration.
        m.unmap(
            m.resolve(ByteRange::new(GuestVa(FRAME), 4).unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(p.flip(display, 0, 0), Err(Error::StaleBuffer));
        let b = m.allocate(4096).unwrap();
        m.map(
            ByteRange::new(GuestVa(FRAME), 4096).unwrap(),
            b,
            0,
            Protection::ReadWrite,
        )
        .unwrap();
        assert_eq!(p.flip(display, 0, 0), Err(Error::StaleBuffer), "remapped");
        // Re-registering the new mapping makes it flippable again.
        p.unregister_buffer(display, 0).unwrap();
        assert_eq!(p.unregister_buffer(display, 0), Err(Error::InvalidBuffer));
        p.register_buffer(display, 0, GuestVa(FRAME), ATTRIBUTES)
            .unwrap();
        submit(&mut p, &m, &commands(1, 1)).unwrap();
        p.flip(display, 0, 0).unwrap();
        // A CPU writer's lease makes the buffer busy, not stale.
        let writer = m
            .try_lease(
                m.resolve(ByteRange::new(GuestVa(FRAME), 4).unwrap())
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(
            p.flip(display, 0, 0),
            Err(Error::InvalidRange(nw_memory::Error::Busy))
        );
        drop(writer);
        p.flip(display, 0, 0).unwrap();
        // A closed display's handle is invalid.
        p.close_display(display).unwrap();
        assert_eq!(p.flip(display, 0, 0), Err(Error::InvalidDisplay));
        assert_eq!(p.blank(display, 0), Err(Error::InvalidDisplay));
        assert!(!p.is_open(display));
        assert_eq!(p.close_display(display), Err(Error::InvalidDisplay));
        for _ in 0..nw_vulkan::provider::MAX_DISPLAYS {
            p.open_display().unwrap();
        }
        assert_eq!(p.open_display(), Err(Error::Capacity));
        assert!(p.scheduler().validation_messages().is_empty());
        p.scheduler().finish().unwrap();
    }
}

#[test]
#[ignore = "requires Vulkan and synchronization validation"]
fn every_format_registers_at_its_own_size_renders_flips_and_reads_back() {
    let m = memory();
    for mut p in providers(&m) {
        let display = p.open_display().unwrap();
        let mut last = None;
        // Bytes per pixel from each documented layout, not from the provider.
        let formats = [
            (PixelFormat::Rgba8, 4),
            (PixelFormat::Bgra8, 4),
            (PixelFormat::Rgb10A2, 4),
            (PixelFormat::Rgba16f, 8),
        ];
        assert_eq!(formats.map(|(f, _)| f), PixelFormat::ALL);
        for (index, (format, per_pixel)) in (0u32..).zip(formats) {
            assert!(p.supports(format), "{format:?}");
            let attributes = Attributes {
                format,
                ..ATTRIBUTES
            };
            // The 4 KiB mapping holds exactly `rows` rows of 16 pixels of this
            // format, and not one more.
            let rows = 4096 / (16 * per_pixel);
            let fits = Attributes {
                height: rows,
                ..attributes
            };
            assert_eq!(
                p.register_buffer(display, 8 + index, GuestVa(FRAME), fits),
                Ok(()),
                "{format:?}"
            );
            let over = Attributes {
                height: rows + 1,
                ..attributes
            };
            assert!(
                matches!(
                    p.register_buffer(display, 12 + index, GuestVa(FRAME), over),
                    Err(Error::InvalidRange(_))
                ),
                "{format:?}"
            );
            p.register_buffer(display, index, GuestVa(FRAME), attributes)
                .unwrap();
            assert_eq!(p.attributes(display, index), Ok(attributes));
            // Render the whole 16x8 buffer, `per_pixel` bytes a pixel.
            let words = PIXELS * per_pixel / 4;
            let addend = 100 + index;
            let id = submit(&mut p, &m, &shade(words, addend, index + 1)).unwrap();
            let expected: Vec<u32> = (0..words).map(|i| (0xFF00_0000 | i) + addend).collect();
            assert_eq!(read(&m, FRAME, words as usize), expected, "{format:?}");
            assert_eq!(read(&m, FLAG, 1), [index + 1]);
            let flip = p.flip(display, index, u64::from(index)).unwrap();
            assert_eq!(flip.after, id);
            let shown = flip.shown.unwrap();
            assert_eq!(shown.index, index);
            assert!(last < Some(shown.version), "{format:?} shows newer bytes");
            last = Some(shown.version);
            assert_eq!(p.flip_status(display).unwrap().1, Some(flip));
        }
        assert!(p.scheduler().validation_messages().is_empty());
        p.scheduler().finish().unwrap();
    }
}
