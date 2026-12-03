use super::*;
use crate::container::{Container, sparse::Role, test_fixtures::*};

const FILE: u64 = 0x4000;
const VA: u64 = 0x9000;

fn descriptor(kind: Kind, offset: u64, size: usize) -> P {
    P {
        kind: if kind == Kind::Process {
            0x6100_0001
        } else {
            0x6100_0002
        },
        flags: 4,
        file: FILE + offset,
        va: VA + offset,
        size,
        mem: size as u64,
        align: 1,
    }
}
fn fixture(descriptors: &[P], initialized: usize, memory: u64) -> Vec<u8> {
    let mut programs = vec![load(FILE, VA, initialized, memory, 4)];
    programs.extend_from_slice(descriptors);
    input(&programs, Role::Main, 0)
}
fn payload(bytes: &mut [u8]) -> &mut [u8] {
    let at = get64(bytes, 32 + 32 + 8) as usize;
    let length = get64(bytes, 32 + 32 + 16) as usize;
    &mut bytes[at..at + length]
}
fn header(out: &mut [u8], size: u64) {
    put64(out, 0, size);
    put32(out, 8, 0xa1b2_c3d4);
    put32(out, 12, 0x7654_3210);
    put64(out, 16, 0xfedc_ba98_0123_4567);
}
fn inspect(bytes: &[u8]) -> Result<Parameters, Error> {
    Container::parse(bytes)
        .unwrap()
        .program_payloads()
        .unwrap()
        .inspect_parameters()
}

#[test]
fn raw_prefix_tail_and_extra_bytes_do_not_become_semantics() {
    let p = descriptor(Kind::Process, 3, 80);
    let mut bytes = fixture(&[p], 43, 83);
    header(&mut payload(&mut bytes)[3..], 40);
    put64(payload(&mut bytes), 27, u64::MAX); // Opaque, never followed.
    put64(payload(&mut bytes), 35, 0); // Could be a relocation destination.
    let original = bytes.clone();
    let result = inspect(&bytes).unwrap();
    assert_eq!(result.read_bytes(), 48);
    let record = &result.records()[0];
    assert_eq!(record.kind(), Kind::Process);
    assert_eq!(record.program_index(), 1);
    assert_eq!(record.address(), VA + 3);
    assert_eq!(record.file_range(), FILE + 3..FILE + 43);
    assert_eq!(record.extra_descriptor_bytes(), 40);
    assert_eq!(record.raw_magic(), 0xa1b2_c3d4);
    assert_eq!(record.raw_revision(), 0x7654_3210);
    assert_eq!(record.raw_sdk_version(), 0xfedc_ba98_0123_4567);
    assert_eq!(&record.raw_bytes()[24..32], &u64::MAX.to_le_bytes());
    assert_eq!(&record.raw_bytes()[32..], &[0; 8]);
    assert_eq!(format!("{record:?}"), "Parameter { .. }");
    assert_eq!(format!("{result:?}"), "Parameters { record_count: 1, .. }");
    assert_eq!(bytes, original);
}

#[test]
fn kinds_are_unique_before_reads_and_absence_is_not_fabricated() {
    let bytes = fixture(&[], 32, 32);
    assert!(inspect(&bytes).unwrap().records().is_empty());
    for kind in [Kind::Process, Kind::Module] {
        let p = descriptor(kind, 0, 24);
        assert_eq!(
            inspect(&fixture(&[p, p], 32, 32)).unwrap_err(),
            Error::Duplicate
        );
    }
    let descriptors = [
        descriptor(Kind::Module, 0, 24),
        descriptor(Kind::Process, 24, 24),
    ];
    let mut bytes = fixture(&descriptors, 48, 48);
    header(payload(&mut bytes), 24);
    header(&mut payload(&mut bytes)[24..], 24);
    let result = inspect(&bytes).unwrap();
    assert_eq!(
        result
            .records()
            .iter()
            .map(Parameter::kind)
            .collect::<Vec<_>>(),
        [Kind::Module, Kind::Process]
    );
    assert_eq!(result.read_bytes(), 64);
}

#[test]
fn prefix_extent_caps_and_uninitialized_tail_reject() {
    for short in 0..PREFIX_BYTES {
        let p = descriptor(Kind::Module, 0, short);
        assert_eq!(inspect(&fixture(&[p], 24, 24)).unwrap_err(), Error::Extent);
    }
    for declared in [0, 1, 8, 23, 33, u64::MAX, MAX_PARAMETER_BYTES as u64 + 1] {
        let mut bytes = fixture(&[descriptor(Kind::Process, 0, 32)], 32, 32);
        header(payload(&mut bytes), declared);
        assert_eq!(
            inspect(&bytes).unwrap_err(),
            if declared > MAX_PARAMETER_BYTES as u64 {
                Error::Limit
            } else {
                Error::Extent
            }
        );
    }
    // The complete declared envelope must be initialized, not just its size word.
    for initialized in 8..24 {
        let mut bytes = fixture(&[descriptor(Kind::Process, 0, 24)], initialized, 24);
        put64(payload(&mut bytes), 0, 24);
        assert_eq!(
            inspect(&bytes).unwrap_err(),
            Error::Source(dynamic::Error::Address)
        );
    }
    let mut p = descriptor(Kind::Process, 0, 32);
    p.mem = 24;
    let mut bytes = fixture(&[p], 32, 32);
    header(payload(&mut bytes), 32);
    assert_eq!(inspect(&bytes).unwrap_err(), Error::Extent);
}

#[test]
fn descriptor_coordinates_must_match_the_proven_load() {
    let mut p = descriptor(Kind::Process, 0, 24);
    p.file += 1;
    let mut bytes = fixture(&[p], 32, 32);
    header(payload(&mut bytes), 24);
    assert_eq!(inspect(&bytes).unwrap_err(), Error::Extent);
    p.file = FILE;
    p.va = u64::MAX - 7;
    let bytes = fixture(&[p], 32, 32);
    assert!(inspect(&bytes).is_err());
}

#[test]
fn counted_growth_and_complete_bytes_at_three_sizes() {
    for size in [24, 256, MAX_PARAMETER_BYTES] {
        let mut bytes = fixture(&[descriptor(Kind::Module, 0, size)], size, size as u64);
        for (i, byte) in payload(&mut bytes).iter_mut().enumerate() {
            *byte = (i.wrapping_mul(17) % 251) as u8;
        }
        header(payload(&mut bytes), size as u64);
        let expected = payload(&mut bytes).to_vec();
        let result = inspect(&bytes).unwrap();
        assert_eq!(result.read_bytes(), size + 8);
        assert_eq!(result.records()[0].raw_bytes(), expected);
        assert_eq!(result.records()[0].extra_descriptor_bytes(), 0);
    }
}

#[test]
fn dynamic_program_semantics_remain_unresolved() {
    let mut parameter = descriptor(Kind::Process, 32, 24);
    parameter.flags = 0;
    let dynamic = P {
        kind: 2,
        file: FILE,
        va: VA,
        size: 16,
        mem: 16,
        flags: 4,
        align: 1,
    };
    let mut bytes = fixture(&[dynamic, parameter], 64, 64);
    header(&mut payload(&mut bytes)[32..], 24);
    let view = Container::parse(&bytes)
        .unwrap()
        .program_payloads()
        .unwrap();
    let before = view.inspect_dynamic().unwrap().unresolved_programs();
    assert_eq!(before, 1);
    assert_eq!(view.inspect_parameters().unwrap().records().len(), 1);
    assert_eq!(
        view.inspect_dynamic().unwrap().unresolved_programs(),
        before
    );
}
