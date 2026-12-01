use nw_gpu::{Error, MAX_STREAM_DWORDS, Packets, pm4, type3_header};

#[test]
fn fillers_and_single_word_nop_do_not_consume_the_next_packet() {
    let words = [0x8000_0000, 0xbfff_ffff, 0xffff_1000, 0xc001_1502, 7, 9];
    let packets = Packets::new(&words)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        packets.iter().map(|p| p.offset).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert_eq!(packets[3].payload, [7, 9]);
    assert_eq!(pm4::opcode(packets[3].header), pm4::op::DISPATCH_DIRECT);
}

#[test]
fn header_preserves_predicate_compute_custom_and_unknown_opcode() {
    let header = type3_header(2, 0xfe, 0x3f, true, true).unwrap();
    assert_eq!(header, 0xc000_feff);
    let words = [header, 42];
    let packet = Packets::new(&words).unwrap().next().unwrap().unwrap();
    assert_eq!(packet.header, header);
    assert_eq!(packet.payload, [42]);
    assert!(pm4::predicated(header));
    assert_eq!(pm4::custom(header), 0x3f);
    // Framing an unknown opcode does not execute or approve its semantics.
    assert_eq!(pm4::opcode(header), 0xfe);
}

#[test]
fn malformed_stream_stops_once_at_the_exact_offset() {
    let words = [pm4::FILLER, 0xc002_1500, 1];
    let mut packets = Packets::new(&words).unwrap();
    assert!(packets.next().unwrap().is_ok());
    assert_eq!(
        packets.next(),
        Some(Err(Error::Truncated {
            offset: 1,
            required: 4,
            remaining: 2
        }))
    );
    assert_eq!(packets.next(), None);
    assert_eq!(packets.next(), None);
    for packet_type in [0, 1] {
        // A type-0/1 word matching the short-NOP bit pattern is still rejected.
        let words = [(packet_type << 30) | 0x3fff_1000];
        assert_eq!(
            Packets::new(&words).unwrap().next(),
            Some(Err(Error::UnsupportedType {
                offset: 0,
                packet_type
            }))
        );
    }
}

#[test]
fn builder_rejects_truncation_and_ambiguous_nop_length() {
    for (length, op, custom) in [
        (0, 0x10, 0),
        (1, 0x15, 0),
        (pm4::MAX_LENGTH + 1, 0x15, 0),
        (2, 0x100, 0),
        (2, 0x10, 64),
        (pm4::MAX_LENGTH, 0x10, 0),
    ] {
        assert_eq!(
            type3_header(length, op, custom, false, false),
            Err(Error::InvalidHeaderFields)
        );
    }
    assert_eq!(
        type3_header(1, pm4::op::NOP, 0, false, false),
        Ok(0xffff_1000)
    );
    assert!(matches!(Packets::new(&[]), Err(Error::Empty)));
    assert!(matches!(
        Packets::new(&vec![0; MAX_STREAM_DWORDS + 1]),
        Err(Error::TooLarge)
    ));
}

#[test]
fn every_count_value_is_bounded_and_round_trips() {
    for count in 0..=0x3fff {
        let header = 0xc000_1500 | (count << 16);
        let mut words = vec![0; count as usize + 2];
        words[0] = header;
        let packet = Packets::new(&words).unwrap().next().unwrap().unwrap();
        assert_eq!(packet.payload.len(), count as usize + 1);
        assert_eq!(
            type3_header(count + 2, pm4::op::DISPATCH_DIRECT, 0, false, false),
            Ok(header)
        );
        words.pop();
        assert!(matches!(
            Packets::new(&words).unwrap().next(),
            Some(Err(Error::Truncated { .. }))
        ));
    }
}
