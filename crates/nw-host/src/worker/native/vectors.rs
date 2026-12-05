//! Windows-owned extensible context; no guessed YMM/XSTATE offsets.
use super::*;

impl Process {
    pub(super) fn vectors(
        &mut self,
        replace: Option<&[[u8; 32]; 16]>,
    ) -> io::Result<[[u8; 32]; 16]> {
        let event = self.event()?;
        if event.dwThreadId != self.primary {
            return Err(invalid());
        }
        let thread = self.threads.get(&self.primary).ok_or_else(invalid)?;
        let flags = CONTEXT_FLOATING_POINT_AMD64 | CONTEXT_XSTATE_AMD64;
        let mut len = 0;
        let mut context = std::ptr::null_mut();
        // SAFETY: documented null-buffer sizing query; output pointers refer to
        // initialized local storage and flags include extensible XSTATE.
        let result =
            unsafe { InitializeContext(std::ptr::null_mut(), flags, &mut context, &mut len) };
        let error = io::Error::last_os_error();
        if result != 0 || error.raw_os_error() != Some(122) || len == 0 || len > 65536 {
            return Err(error);
        }
        let mut buffer = vec![0u128; (len as usize).div_ceil(16)];
        // SAFETY: buffer owns at least the queried size, starts initialized and
        // remains allocated/stable until all context APIs and reads finish.
        if unsafe { InitializeContext(buffer.as_mut_ptr().cast(), flags, &mut context, &mut len) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        let begin = buffer.as_ptr() as usize;
        let end = begin + buffer.len() * 16;
        if context.is_null()
            || (context as usize) < begin
            || (context as usize)
                .checked_add(std::mem::size_of::<CONTEXT>())
                .is_none_or(|p| p > end)
        {
            return Err(invalid());
        }
        let avx = std::is_x86_feature_detected!("avx");
        // Legacy x87/SSE is selected independently by CONTEXT_FLOATING_POINT,
        // as in Microsoft's Working with XState Context example. Only AVX's
        // upper halves use the extensible feature presence mask.
        let mask = if avx { 4 } else { 0 };
        // SAFETY: InitializeContext returned an aligned extensible context in
        // buffer. Only supported AVX features are requested; the pending
        // event suspends the owned thread with GET_CONTEXT rights.
        if unsafe {
            SetXStateFeaturesMask(context, mask) == 0
                || GetThreadContext(thread.as_raw_handle(), context) == 0
        } {
            return Err(io::Error::last_os_error());
        }
        let mut present = 0;
        // SAFETY: same initialized context; present is writable mask storage.
        if unsafe { GetXStateFeaturesMask(context, &mut present) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut upper_len = 0;
        // SAFETY: context was initialized with XSTATE. LocateXStateFeature is
        // the OS authority for the location/length of feature 2 (AVX YMM_Hi128).
        let upper = if avx {
            // SAFETY: the initialized extensible context and writable length
            // remain live; feature 2 is the OS-defined AVX state area.
            unsafe { LocateXStateFeature(context, 2, &mut upper_len) }.cast::<u8>()
        } else {
            std::ptr::null_mut()
        };
        if avx
            && (upper.is_null()
                || upper_len < 256
                || (upper as usize) < begin
                || (upper as usize).checked_add(256).is_none_or(|p| p > end))
        {
            return Err(invalid());
        }
        // Check the two OS-described regions are disjoint before creating an
        // exclusive Rust borrow of legacy XMM storage alongside the raw AVX span.
        // SAFETY: context is an aligned initialized CONTEXT in buffer; addr_of
        // forms a field pointer without reading the union or creating a reference.
        let legacy_start =
            unsafe { std::ptr::addr_of!((*context).Anonymous.FltSave.XmmRegisters) } as usize;
        let legacy_end = legacy_start + 256;
        if avx && (upper as usize) < legacy_end && legacy_start < upper as usize + 256 {
            return Err(invalid());
        }
        let mut vectors = [[0; 32]; 16];
        // SAFETY: GetThreadContext selected floating state; FltSave is the x64
        // CONTEXT floating-state member. All fields are plain integer storage,
        // initialized by the zeroed allocation and the successful OS query.
        let legacy = unsafe { &mut (*context).Anonymous.FltSave.XmmRegisters };
        for (index, vector) in vectors.iter_mut().enumerate() {
            vector[..8].copy_from_slice(&legacy[index].Low.to_le_bytes());
            vector[8..16].copy_from_slice(&legacy[index].High.to_le_bytes());
            if avx && present & 4 != 0 {
                // SAFETY: located feature lies in the retained buffer; each
                // index selects one disjoint 16-byte YMM high half within 256.
                vector[16..].copy_from_slice(unsafe {
                    std::slice::from_raw_parts(upper.add(index * 16), 16)
                });
            }
            if let Some(replacement) = replace {
                legacy[index].Low =
                    u64::from_le_bytes(replacement[index][..8].try_into().expect("eight bytes"));
                legacy[index].High =
                    i64::from_le_bytes(replacement[index][8..16].try_into().expect("eight bytes"));
                if avx {
                    // SAFETY: same checked exclusive feature extent; source is
                    // separate caller-owned initialized bytes, with no overlap.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            replacement[index][16..].as_ptr(),
                            upper.add(index * 16),
                            16,
                        )
                    };
                } else if replacement[index][16..].iter().any(|b| *b != 0) {
                    return Err(io::Error::other("AVX state unavailable"));
                }
            }
        }
        if replace.is_some() {
            // SAFETY: only vector members changed in the fully queried FP state.
            // The context selects FP/XSTATE only, so GPRs/segments are untouched.
            // Written AVX state is marked present; legacy FP uses ContextFlags.
            if unsafe {
                SetXStateFeaturesMask(context, mask) == 0
                    || SetThreadContext(thread.as_raw_handle(), context) == 0
            } {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(vectors)
    }
}
