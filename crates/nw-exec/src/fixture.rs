//! Self-authored public fixture builder, not a game/container reader.
#![forbid(unsafe_code)]
use crate::{Error, Function, SERVICE};
use nw_loader::{Image, Import, LoadedProgram, load_program_with_imports};
use nw_memory::{Backend, GuestVa};

pub const TEXT: u64 = 0x10000;
pub const GOT: u64 = 0x200000;
/// A second import slot bound to the same service, so a plan can call
/// through two distinct slots (two `ImportId`s).
pub const GOT2: u64 = GOT + 8;
pub const DATA: u64 = 0x300000;
fn p16(b: &mut [u8], p: usize, v: u16) {
    b[p..p + 2].copy_from_slice(&v.to_le_bytes());
}
fn p32(b: &mut [u8], p: usize, v: u32) {
    b[p..p + 4].copy_from_slice(&v.to_le_bytes());
}
fn p64(b: &mut [u8], p: usize, v: u64) {
    b[p..p + 8].copy_from_slice(&v.to_le_bytes());
}

/// A checked fixture builder with one real named import and separate data/GOT
/// backings. It never accepts a path or reads private inputs.
pub fn load(functions: &[Vec<u8>]) -> Result<(LoadedProgram, Vec<Function>), Error> {
    if functions.is_empty()
        || functions.len() > crate::MAX_FUNCTIONS
        || functions.iter().any(|f| f.is_empty() || f.len() > 4096)
    {
        return Err(Error::Limit);
    }
    let text_len = (functions.len() - 1) * 4096 + functions.last().ok_or(Error::Limit)?.len();
    let datafile = (4096 + text_len).next_multiple_of(4096);
    let writable = datafile + 4096;
    let mut b = vec![0; writable + 8];
    b[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    p16(&mut b, 16, 3);
    p16(&mut b, 18, 62);
    p32(&mut b, 20, 1);
    p64(&mut b, 24, TEXT);
    p64(&mut b, 32, 64);
    p16(&mut b, 52, 64);
    p16(&mut b, 54, 56);
    p16(&mut b, 56, 4);
    for (i, (flags, file, va, size, mem)) in [
        (5, 4096, TEXT, text_len, text_len),
        (6, datafile, GOT, 0x400, 0x400),
        (6, writable, DATA, 8, 64),
    ]
    .into_iter()
    .enumerate()
    {
        let p = 64 + i * 56;
        p32(&mut b, p, 1);
        p32(&mut b, p + 4, flags);
        p64(&mut b, p + 8, file as u64);
        p64(&mut b, p + 16, va);
        p64(&mut b, p + 32, size as u64);
        p64(&mut b, p + 40, mem as u64);
        p64(&mut b, p + 48, 4096);
    }
    let p = 64 + 3 * 56;
    p32(&mut b, p, 2);
    p64(&mut b, p + 8, (datafile + 0x100) as u64);
    p64(&mut b, p + 16, GOT + 0x100);
    p64(&mut b, p + 32, 144);
    p64(&mut b, p + 40, 144);
    for (i, (key, value)) in [
        (4, GOT + 0x200),
        (5, GOT + 0x240),
        (6, GOT + 0x280),
        (10, 9),
        (11, 24),
        (7, GOT + 0x300),
        (8, 48),
        (9, 24),
        (0, 0),
    ]
    .into_iter()
    .enumerate()
    {
        p64(&mut b, datafile + 0x100 + i * 16, key);
        p64(&mut b, datafile + 0x108 + i * 16, value);
    }
    p32(&mut b, datafile + 0x200, 1);
    p32(&mut b, datafile + 0x204, 2);
    b[datafile + 0x240..datafile + 0x249].copy_from_slice(b"\0service\0");
    p32(&mut b, datafile + 0x298, 1);
    b[datafile + 0x29c] = 0x12;
    p64(&mut b, datafile + 0x300, GOT);
    p64(&mut b, datafile + 0x308, (1u64 << 32) | 6);
    p64(&mut b, datafile + 0x318, GOT2);
    p64(&mut b, datafile + 0x320, (1u64 << 32) | 6);
    let mut declarations = Vec::new();
    for (i, code) in functions.iter().enumerate() {
        let offset = 4096 + i * 4096;
        b[offset..offset + code.len()].copy_from_slice(code);
        declarations.push(Function {
            address: GuestVa(TEXT + i as u64 * 4096),
            bytes: code.len(),
        });
    }
    let image = Image::parse_relocatable(&b, 0).map_err(|_| Error::Range)?;
    let program = load_program_with_imports(
        vec![image],
        &[Import {
            name: b"service",
            address: SERVICE,
        }],
        Backend::Host,
        4 << 20,
    )
    .map_err(|_| Error::Range)?;
    Ok((program, declarations))
}

pub fn service_function(address: u64) -> Vec<u8> {
    let mut code = vec![0x48, 0x83, 0xec, 8, 0xff, 0x15];
    code.extend_from_slice(&((GOT as i64 - address as i64 - 10) as i32).to_le_bytes());
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 8, 0xc3]);
    code
}
pub fn callback() -> Vec<u8> {
    vec![0x48, 0x89, 0xf8, 0x48, 0x83, 0xc0, 7, 0xc3]
}
pub fn sum_arguments() -> Vec<u8> {
    vec![
        0x48, 0x89, 0xf8, 0x48, 0x01, 0xf0, 0x48, 0x01, 0xd0, 0x48, 0x01, 0xc8, 0x4c, 0x01, 0xc0,
        0x4c, 0x01, 0xc8, 0xc3,
    ]
}
pub fn clobber() -> Vec<u8> {
    let mut code = vec![0xbf, 0, 0, 0, 0, 0xbe, 0, 0, 0, 0];
    for reg in 6..16 {
        if reg < 8 {
            code.extend_from_slice(&[0x66, 0x0f, 0xef, 0xc0 + reg * 9]);
        } else {
            code.extend_from_slice(&[0x66, 0x45, 0x0f, 0xef, 0xc0 + (reg - 8) * 9]);
        }
    }
    code.extend_from_slice(&[0xb8, 42, 0, 0, 0, 0xc3]);
    code
}
pub fn redzone() -> Vec<u8> {
    vec![
        0xb8, 42, 0, 0, 0, 0x48, 0x89, 0x44, 0x24, 0x80, 0xb8, 0, 0, 0, 0, 0x48, 0x8b, 0x44, 0x24,
        0x80, 0xc3,
    ]
}

/// Static TLS load at TP-64; the virtual thread pointer follows a 64-byte block.
pub fn tls_load() -> Vec<u8> {
    vec![0x64, 0x48, 0x8b, 0x04, 0x25, 0xc0, 0xff, 0xff, 0xff, 0xc3]
}
pub fn tls_after_service(address: u64) -> Vec<u8> {
    let mut code = service_function(address);
    code.pop();
    code.extend(tls_load());
    code
}
pub fn tls_preserves_arguments() -> Vec<u8> {
    let mut code = tls_load();
    code.pop();
    code.extend_from_slice(&[0x48, 0x01, 0xf8]);
    code.extend_from_slice(&sum_arguments()[3..]);
    code
}
pub fn tls_preserves_flags() -> Vec<u8> {
    let mut code = vec![0xb8, 0xff, 0xff, 0xff, 0xff, 0x05, 1, 0, 0, 0];
    let mut tls = tls_load();
    tls.pop();
    code.extend(tls);
    code.extend_from_slice(&[0x48, 0x83, 0xd0, 0, 0xc3]);
    code
}

/// Returns 3 * RDI for RDI >= 1: `mov eax, 0; L: add rax, 3; dec rdi; jnz L`,
/// at stack depth 8 if `stack`, with a rel32 back-edge if `near`.
pub fn counted_loop(stack: bool, near: bool) -> Vec<u8> {
    let mut code = vec![0xb8, 0, 0, 0, 0];
    if stack {
        code.extend_from_slice(&[0x48, 0x83, 0xec, 8]);
    }
    let target = code.len();
    code.extend_from_slice(&[0x48, 0x83, 0xc0, 3, 0x48, 0xff, 0xcf]);
    back_edge(&mut code, target, near);
    if stack {
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 8]);
    }
    code.push(0xc3);
    code
}
/// Returns 3 * RDI for RDI >= 1 like [`counted_loop`], with an unconditional
/// back-edge and a forward exit: `mov eax, 0; L: add rax, 3; dec rdi; jz E;
/// jmp L; E: ret`, at stack depth 8 if `stack`, all branches rel32 if `near`.
pub fn jmp_counted_loop(stack: bool, near: bool) -> Vec<u8> {
    let mut code = vec![0xb8, 0, 0, 0, 0];
    if stack {
        code.extend_from_slice(&[0x48, 0x83, 0xec, 8]);
    }
    let target = code.len();
    code.extend_from_slice(&[0x48, 0x83, 0xc0, 3, 0x48, 0xff, 0xcf]);
    // jz over the JMP that follows: 2 bytes (rel8) or 5 (rel32).
    if near {
        code.extend_from_slice(&[0x0f, 0x84, 5, 0, 0, 0]);
    } else {
        code.extend_from_slice(&[0x74, 2]);
    }
    branch_to(&mut code, target, near, None);
    if stack {
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 8]);
    }
    code.push(0xc3);
    code
}
/// The back-edge a [`spin`] loop ends with (#63).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Edge {
    /// `L: dec rdi; jnz L`.
    Jnz,
    /// `L: dec rdi; jmp L`.
    Jmp,
    /// `dec rdi; L: jnz L`: a conditional self-loop.
    SelfJnz,
    /// `L: jmp L`: an unconditional self-loop.
    SelfJmp,
}
/// Every [`Edge`].
pub const EDGES: [Edge; 4] = [Edge::Jnz, Edge::Jmp, Edge::SelfJnz, Edge::SelfJmp];
/// A loop that ends only at a safepoint stop: with RDI = 0, `edge` runs 2^64
/// iterations (`Jnz`) or forever. At stack depth 8 if `stack`. If `entered`,
/// it first calls the service with RDI = 0 (a TLS read) so a driver can see
/// it start; `address` is where the function is loaded.
pub fn spin(address: u64, stack: bool, entered: bool, edge: Edge) -> Vec<u8> {
    let mut code = Vec::new();
    if stack || entered {
        code.extend_from_slice(&[0x48, 0x83, 0xec, 8]);
    }
    if entered {
        code.extend_from_slice(&[0xbf, 0, 0, 0, 0]);
        call_service(&mut code, address);
        code.extend_from_slice(&[0xbf, 0, 0, 0, 0]);
    }
    if entered && !stack {
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 8]);
    }
    if edge == Edge::SelfJnz {
        code.extend_from_slice(&[0x48, 0xff, 0xcf]);
    }
    let target = code.len();
    if matches!(edge, Edge::Jnz | Edge::Jmp) {
        code.extend_from_slice(&[0x48, 0xff, 0xcf]);
    }
    let condition = matches!(edge, Edge::Jnz | Edge::SelfJnz).then_some(5);
    branch_to(&mut code, target, false, condition);
    if stack {
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 8]);
    }
    code.push(0xc3);
    code
}
/// Sets CF, loops three times with DEC (which keeps CF), then returns
/// `0 + 41 + CF`: 42 only if RAX and the flags survive every poll.
pub fn poll_preserves_flags() -> Vec<u8> {
    vec![
        0xb8, 0xff, 0xff, 0xff, 0xff, 0x05, 1, 0, 0, 0, 0xba, 3, 0, 0, 0, 0xff, 0xca, 0x75, 0xfc,
        0x48, 0x83, 0xd0, 41, 0xc3,
    ]
}
/// Loops three times on EAX, then returns 21 plus the sum of the six SysV
/// arguments: 42 for arguments 1 to 6 only if every poll preserved them.
pub fn poll_preserves_arguments() -> Vec<u8> {
    let mut code = vec![0xb8, 3, 0, 0, 0, 0xff, 0xc8, 0x75, 0xfc];
    code.extend_from_slice(&sum_arguments()[..18]);
    code.extend_from_slice(&[0x48, 0x83, 0xc0, 21, 0xc3]);
    code
}
/// Like [`poll_preserves_flags`], with two polled `JMP` back-edges and a
/// polled conditional self-loop that is not taken: `mov eax, -1; add eax, 1;
/// mov edx, 3; L: dec edx; jz E; jmp L; E: jnz E; adc rax, 41; ret`.
pub fn jmp_poll_preserves_flags() -> Vec<u8> {
    vec![
        0xb8, 0xff, 0xff, 0xff, 0xff, 0x05, 1, 0, 0, 0, 0xba, 3, 0, 0, 0, 0xff, 0xca, 0x74, 2,
        0xeb, 0xfa, 0x75, 0xfe, 0x48, 0x83, 0xd0, 41, 0xc3,
    ]
}
/// Like [`poll_preserves_arguments`], with the three polls of
/// [`jmp_poll_preserves_flags`]: `mov eax, 3; L: dec eax; jz E; jmp L;
/// E: jnz E`, then 21 plus the sum of the six SysV arguments.
pub fn jmp_poll_preserves_arguments() -> Vec<u8> {
    let mut code = vec![
        0xb8, 3, 0, 0, 0, 0xff, 0xc8, 0x74, 2, 0xeb, 0xfa, 0x75, 0xfe,
    ];
    code.extend_from_slice(&sum_arguments()[..18]);
    code.extend_from_slice(&[0x48, 0x83, 0xc0, 21, 0xc3]);
    code
}
/// Returns 9: `mov eax, 0; mov edi, 2; L: add rax, 3; dec edi; js E;
/// jmp L; E: ret`. Its second `JMP` back-edge runs with ZF set, so a `JMP`
/// translated as any `Jcc` on ZF returns another value.
pub fn jmp_with_zf_set() -> Vec<u8> {
    vec![
        0xb8, 0, 0, 0, 0, 0xbf, 2, 0, 0, 0, 0x48, 0x83, 0xc0, 3, 0xff, 0xcf, 0x78, 2, 0xeb, 0xf6,
        0xc3,
    ]
}
/// Returns 0: `mov eax, 1; dec eax; jmp E; mov eax, 7; E: ret`, a forward
/// `JMP` taken with ZF set.
pub fn forward_jmp_with_zf_set() -> Vec<u8> {
    vec![
        0xb8, 1, 0, 0, 0, 0xff, 0xc8, 0xeb, 5, 0xb8, 7, 0, 0, 0, 0xc3,
    ]
}
/// Appends `jnz` from the end of `code` back to offset `target`.
fn back_edge(code: &mut Vec<u8>, target: usize, near: bool) {
    branch_to(code, target, near, Some(5));
}
/// Appends a branch from the end of `code` to offset `target`: `Jcc` with
/// `condition`, or `JMP` if `None`; rel32 if `near`, else rel8.
fn branch_to(code: &mut Vec<u8>, target: usize, near: bool, condition: Option<u8>) {
    let opcode: &[u8] = match (condition, near) {
        (Some(condition), true) => &[0x0f, 0x80 | condition],
        (Some(condition), false) => &[0x70 | condition],
        (None, true) => &[0xe9],
        (None, false) => &[0xeb],
    };
    let length = opcode.len() + if near { 4 } else { 1 };
    let displacement = target as i64 - (code.len() + length) as i64;
    code.extend_from_slice(opcode);
    if near {
        code.extend_from_slice(&(displacement as i32).to_le_bytes());
    } else {
        code.push(displacement as i8 as u8);
    }
}
/// Appends `call [rip+GOT slot]` for a function loaded at `address`.
fn call_service(code: &mut Vec<u8>, address: u64) {
    call_slot(code, address, GOT);
}
/// Appends `call [rip+slot]` for a function loaded at `address`.
fn call_slot(code: &mut Vec<u8>, address: u64, slot: u64) {
    code.extend_from_slice(&[0xff, 0x15]);
    let next = address as i64 + code.len() as i64 + 4;
    code.extend_from_slice(&((slot as i64 - next) as i32).to_le_bytes());
}
/// Offset of the instruction after the import call in [`import_frame`]: the
/// guest return address is the function's address plus this.
pub const IMPORT_FRAME_RETURN: u64 = 20;
/// The seventh argument [`import_frame`] passes on the stack.
pub const SEVENTH: u64 = 0x7ead_beef;
/// Like [`import_frame`] through `GOT`, but returns the guest's own stack
/// argument slot as it reads it after the import (`add rsp, 8; mov rax,
/// [rsp-8]; ret`): `SEVENTH` unless something wrote the guest's frame.
pub fn import_keeps_slot(address: u64) -> Vec<u8> {
    let mut code = import_frame(address, GOT);
    code.truncate(IMPORT_FRAME_RETURN as usize);
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 8, 0x48, 0x8b, 0x44, 0x24, 0xf8, 0xc3]);
    code
}
/// `mov eax, SEVENTH; mov [rsp-8], rax; sub rsp, 8; call [rip+slot];
/// add rax, rdx; add rsp, 8; ret`: one import with the caller's six argument
/// registers and a seventh, stack, argument; returns the result's RAX + RDX.
pub fn import_frame(address: u64, slot: u64) -> Vec<u8> {
    let mut code = vec![0xb8];
    code.extend_from_slice(&(SEVENTH as u32).to_le_bytes());
    code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0xf8, 0x48, 0x83, 0xec, 8]);
    call_slot(&mut code, address, slot);
    code.extend_from_slice(&[0x48, 0x01, 0xd0, 0x48, 0x83, 0xc4, 8, 0xc3]);
    code
}
/// Calls the service with the caller's arguments, then spins at depth 8 like
/// [`spin`]: only a stop or the poll after the call can end it.
pub fn service_then_spin(address: u64) -> Vec<u8> {
    let mut code = vec![0x48, 0x83, 0xec, 8];
    call_service(&mut code, address);
    code.extend_from_slice(&[0xbf, 0, 0, 0, 0, 0x48, 0xff, 0xcf]);
    let target = code.len() - 3;
    back_edge(&mut code, target, false);
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 8, 0xc3]);
    code
}
/// Calls the service with the caller's arguments (for example a callback),
/// then calls it again with RDI = 0 (a TLS read): the second call shows
/// whether guest code ran after the first one returned.
pub fn service_twice(address: u64) -> Vec<u8> {
    let mut code = vec![0x48, 0x83, 0xec, 8];
    call_service(&mut code, address);
    code.extend_from_slice(&[0xbf, 0, 0, 0, 0]);
    call_service(&mut code, address);
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 8, 0xc3]);
    code
}
/// One polled loop iteration (a safepoint where a participant can be held),
/// then a TLS load, then a service call: a write of 2 to [DATA], or, with
/// `callback`, a request to call that function. If the TLS load fails, the
/// call must have no effect.
pub fn tls_then_write(address: u64, callback: Option<u64>) -> Vec<u8> {
    let mut code = vec![0xbf, 1, 0, 0, 0, 0x48, 0xff, 0xcf];
    back_edge(&mut code, 5, false);
    code.extend_from_slice(&tls_load()[..9]);
    code.extend_from_slice(&[0x48, 0x83, 0xec, 8]);
    let (operation, x, y) = match callback {
        Some(callback) => (2, 0, callback as u32),
        None => (3, DATA as u32, 2),
    };
    code.extend_from_slice(&[0xbf, operation, 0, 0, 0, 0xbe]);
    code.extend_from_slice(&x.to_le_bytes());
    code.push(0xba);
    code.extend_from_slice(&y.to_le_bytes());
    call_service(&mut code, address);
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 8, 0xc3]);
    code
}
/// A callback that writes 2 to [DATA] through the service.
pub fn write_data(address: u64) -> Vec<u8> {
    let mut code = vec![0x48, 0x83, 0xec, 8, 0xbf, 3, 0, 0, 0, 0xbe];
    code.extend_from_slice(&(DATA as u32).to_le_bytes());
    code.extend_from_slice(&[0xba, 2, 0, 0, 0]);
    call_service(&mut code, address);
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 8, 0xc3]);
    code
}
/// `mov rax, fs:[-8]`: the TLS word just below the thread pointer.
const TLS_WORD: [u8; 9] = [0x64, 0x48, 0x8b, 0x04, 0x25, 0xf8, 0xff, 0xff, 0xff];
/// [`import_loop`], then `mov rax, fs:[-8]` before returning: a guest thread
/// returns the word just below its thread pointer once an import returns
/// `u64::MAX`.
pub fn tls_import_loop(address: u64) -> Vec<u8> {
    let mut code = import_loop(address);
    let epilogue = code.split_off(code.len() - 5);
    code.extend_from_slice(&TLS_WORD);
    code.extend(epilogue);
    code
}
/// `mov rax, fs:[-8]; ret`.
pub fn tls_word() -> Vec<u8> {
    [&TLS_WORD[..], &[0xc3]].concat()
}
/// `L: mov rax, fs:[-8]; dec rdi; jnz L; ret`: RDI (>= 1) TLS loads.
pub fn tls_loop() -> Vec<u8> {
    let mut code = TLS_WORD.to_vec();
    code.extend_from_slice(&[0x48, 0xff, 0xcf]);
    back_edge(&mut code, 0, false);
    code.push(0xc3);
    code
}
/// `L: mov rax, fs:[-8]; add rax, 0; jz L; ret`: spins until the TLS word
/// below the thread pointer is nonzero and returns it.
pub fn tls_spin() -> Vec<u8> {
    let mut code = TLS_WORD.to_vec();
    code.extend_from_slice(&[0x48, 0x83, 0xc0, 0]);
    let displacement = -((code.len() + 2) as i64);
    code.extend_from_slice(&[0x74, displacement as i8 as u8]);
    code.push(0xc3);
    code
}
/// `mov rax, fs:[-16]; mov rdi, rax; mov rax, fs:[-8]; add rax, rdi; ret`:
/// the sum of the two TLS words below the thread pointer.
pub fn tls_pair() -> Vec<u8> {
    let mut code = vec![0x64, 0x48, 0x8b, 0x04, 0x25, 0xf0, 0xff, 0xff, 0xff];
    code.extend_from_slice(&[0x48, 0x89, 0xc7]);
    code.extend_from_slice(&TLS_WORD);
    code.extend_from_slice(&[0x48, 0x01, 0xf8, 0xc3]);
    code
}
/// At depth 8: `L: (mov rax, fs:[-8]; mov rdi, rax; call service) twice;
/// add rax, 1; jnz L`: each import receives the TLS word read just before
/// it (the second one right after the first import returns, with no poll
/// between), until the second import of a pair returns `u64::MAX`.
pub fn tls_echo_loop(address: u64) -> Vec<u8> {
    let mut code = vec![0x48, 0x83, 0xec, 8];
    let target = code.len();
    for _ in 0..2 {
        code.extend_from_slice(&TLS_WORD);
        code.extend_from_slice(&[0x48, 0x89, 0xc7]);
        call_service(&mut code, address);
    }
    code.extend_from_slice(&[0x48, 0x83, 0xc0, 1]);
    back_edge(&mut code, target, false);
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 8, 0xc3]);
    code
}
/// `L: mov edi, 1; mov esi, 1; call service; add rax, 1; jnz L` at depth 8:
/// it loops until an import returns `u64::MAX`. With the fixture service
/// (operation 1 adds 1 to the TLS word and returns it) and a TLS template of
/// `u64::MAX - n` it makes exactly `n` imports.
pub fn import_loop(address: u64) -> Vec<u8> {
    let mut code = vec![0x48, 0x83, 0xec, 8];
    let target = code.len();
    code.extend_from_slice(&[0xbf, 1, 0, 0, 0, 0xbe, 1, 0, 0, 0]);
    call_service(&mut code, address);
    code.extend_from_slice(&[0x48, 0x83, 0xc0, 1]);
    back_edge(&mut code, target, false);
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 8, 0xc3]);
    code
}
