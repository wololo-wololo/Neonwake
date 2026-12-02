//! Executable memory. This module makes bytes executable but never runs them;
//! whoever transfers control into a [`Code`] proves that doing so is sound.
use crate::{count, failure, invalid, platform};
use std::{io, ptr::NonNull};

/// An owned, read-execute copy of a byte string.
pub struct Code {
    // Safety invariant: unless `closed`, `pointer` is the base of a live
    // allocation from `platform::allocate` that only this value owns.
    pointer: NonNull<u8>,
    closed: bool,
}

// SAFETY: `Send` needs every use of the moved value to be valid from another
// thread. `Code` owns a private allocation with no thread affinity: any
// thread of the process may free it, and no Rust reference into it exists.
unsafe impl Send for Code {}
// SAFETY: `Sync` needs `&Code` to be usable from several threads at once.
// Through `&Code`, safe code only reads the immutable `pointer` as an integer;
// the only frees (`close`, `Drop`) need ownership.
unsafe impl Sync for Code {}

impl Code {
    /// # Safety-usable invariant
    ///
    /// If this returns `Ok`, [`Self::address`] is the start of a live,
    /// read-execute-only copy of exactly `bytes`, with the instruction cache
    /// flushed. It stays live and unchanged until the value is closed or dropped.
    pub fn new(bytes: &[u8]) -> io::Result<Self> {
        if bytes.is_empty() || bytes.len() > isize::MAX as usize {
            return Err(invalid());
        }
        failure("code_allocate")?;
        let pointer = platform::allocate(bytes.len())?;
        // Establishes the field invariant: a fresh allocation owned only here.
        let code = Self {
            pointer,
            closed: false,
        };
        count(1, 0);
        failure("code_after_allocate")?;
        // SAFETY: `copy_nonoverlapping` needs a source valid for reads and a
        // destination valid for writes of `bytes.len()` bytes, not overlapping.
        // `bytes` is a live slice. The destination is the start of the
        // committed read-write allocation of `bytes.len()` bytes made above,
        // which nothing else can reach, so it cannot overlap `bytes`. `u8`
        // needs no alignment.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.as_ptr(), bytes.len()) };
        failure("code_protect")?;
        // SAFETY: `protect_executable` needs exactly a live allocation from
        // `allocate` that nothing accesses during the call. It is the one made
        // above with this size, and only this function can reach it. Nothing
        // writes it afterwards: safe code only gets its address. On failure,
        // `code` is dropped, which only frees it.
        unsafe { platform::protect_executable(pointer, bytes.len()) }?;
        Ok(code)
    }
    pub fn address(&self) -> usize {
        self.pointer.as_ptr() as usize
    }
    /// Frees the code and reports any failure. Either way, it is never freed
    /// again. The caller must have stopped running it first.
    pub fn close(mut self) -> io::Result<()> {
        self.closed = true;
        count(-1, 0);
        // SAFETY: `free` needs the owned live allocation, unused during and
        // after the call and never freed again. `closed` was false, so by the
        // field invariant this owns it. `close` consumes the only owner, so no
        // `&Code` remains to reach it, and setting `closed` stops `Drop` from
        // freeing it again, even if this fails.
        unsafe { platform::free(self.pointer) }?;
        failure("code_close")
    }
}

impl Drop for Code {
    fn drop(&mut self) {
        if !self.closed {
            count(-1, 0);
            // SAFETY: as in `close`: `closed` is false, so by the field
            // invariant this owns the live allocation, and `self` is being
            // dropped, so nothing reaches it afterwards.
            let _ = unsafe { platform::free(self.pointer) };
        }
    }
}
