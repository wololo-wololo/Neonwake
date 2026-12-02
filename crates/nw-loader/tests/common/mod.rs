//! Self-authored sectionless ELF fixtures. No guest or console files are used.

pub const TEXT: u64 = 0x10000;
pub const DATA: u64 = 0x11000;
pub const CODE: [u8; 6] = [0xb8, 42, 0, 0, 0, 0xc3]; // mov eax, 42; ret (not executed).

pub fn put16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}
pub fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}
pub fn put64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}
pub fn ph(index: usize) -> usize {
    64 + index * 56
}
pub fn payload_start(count: usize) -> usize {
    (64 + count * 56).next_multiple_of(4096)
}

/// Each segment has 64 memory bytes; gaps use no backing. Only the first is RX.
pub fn fixture(count: usize) -> Vec<u8> {
    assert!((1..=128).contains(&count));
    let payload = payload_start(count);
    let mut bytes = vec![0; payload + (count - 1) * 4096 + 8];
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    put16(&mut bytes, 16, 2);
    put16(&mut bytes, 18, 62);
    put32(&mut bytes, 20, 1);
    put64(&mut bytes, 24, TEXT);
    put64(&mut bytes, 32, 64);
    put16(&mut bytes, 52, 64);
    put16(&mut bytes, 54, 56);
    put16(&mut bytes, 56, count as u16);
    for i in 0..count {
        let base = ph(i);
        let file = payload + i * 4096;
        put32(&mut bytes, base, 1);
        put32(&mut bytes, base + 4, if i == 0 { 5 } else { 6 });
        put64(&mut bytes, base + 8, file as u64);
        put64(&mut bytes, base + 16, TEXT + i as u64 * 4096);
        put64(&mut bytes, base + 32, if i == 0 { 6 } else { 8 });
        put64(&mut bytes, base + 40, 64);
        put64(&mut bytes, base + 48, 4096);
        if i == 0 {
            bytes[file..file + CODE.len()].copy_from_slice(&CODE);
        } else {
            bytes[file..file + 8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        }
    }
    bytes
}
