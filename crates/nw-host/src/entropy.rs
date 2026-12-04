//! Operating-system random bytes for explicit initial values, such as a guest
//! stack-protector guard (docs/RUNTIME_DATA_IMPORTS.md). Callers record that
//! this source was used; nothing here is deterministic or silently selected.
use std::io;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};

/// Fill `out` from the system-preferred cryptographic generator. O(n).
pub fn fill(out: &mut [u8]) -> io::Result<()> {
    for chunk in out.chunks_mut(u32::MAX as usize) {
        // SAFETY: `chunk` is a live, writable, exclusively borrowed buffer of
        // exactly `chunk.len()` bytes, which fits in u32 by the chunk size. A
        // null algorithm handle is required with BCRYPT_USE_SYSTEM_PREFERRED_RNG.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            return Err(io::Error::other("system random generator failed"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn fills_requested_bytes_and_two_draws_differ() {
        let (mut a, mut b) = ([0u8; 64], [0u8; 64]);
        super::fill(&mut a).unwrap();
        super::fill(&mut b).unwrap();
        // 2^-512 chance of a false failure.
        assert_ne!(a, b);
        super::fill(&mut []).unwrap();
    }
}
