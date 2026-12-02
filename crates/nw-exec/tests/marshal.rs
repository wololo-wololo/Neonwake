//! Argument and result marshalling (#67) over the model port: every case is a
//! real import call through quiesce, seal, service and resume (or abort).
//! Authored signatures and error codes only. See STARTUP_SERVICES.md.
use nw_exec::Error;
use nw_exec::coordinator::{
    AddressMode, Coordinator, ImportId, MemoryPort, ModelPort, PortKind, QuiescedEpoch, Reply,
    Request, ServiceAccess,
};
use nw_exec::services::{
    Arg, ArgError, Args, Fault, Len, MAX_BUFFER, MAX_COPY, Null, Ret, Signature, Value, Width,
    decode,
};
use nw_memory::{
    Backend, BackingId, ByteRange, Error as MemoryError, GuestVa, Mapping, Memory, Protection,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

const LONG: Duration = Duration::from_secs(10);
/// Two contiguous writable mappings of different backings, then a hole.
const A: u64 = 0x10000;
const B: u64 = 0x11000;
const HOLE: u64 = 0x12000;
const RO: u64 = 0x20000;
const NONE: u64 = 0x30000;
const STACK: u64 = B + 0x800;
const PAGE: usize = 4096;

/// Guest error codes chosen by the authored test provider.
const EFAULT: u64 = -14i64 as u64;
const E2BIG: u64 = -7i64 as u64;
const ETOOLONG: u64 = -36i64 as u64;
const RET: Ret = Ret::Int {
    width: Width::W32,
    signed: true,
};
fn code(fault: Fault) -> u64 {
    match fault.error {
        ArgError::Null | ArgError::Fault => EFAULT,
        ArgError::TooLarge => E2BIG,
        ArgError::Unterminated => ETOOLONG,
    }
}
fn ret(value: u64) -> Reply {
    RET.reply(value)
}

struct Space {
    memory: Memory,
    b: Mapping,
    a: Mapping,
}
fn space() -> Space {
    let memory = Memory::with_backend(1 << 20, Backend::Model);
    let mut maps = Vec::new();
    for (start, protection) in [
        (A, Protection::ReadWrite),
        (B, Protection::ReadWrite),
        (RO, Protection::Read),
        (NONE, Protection::None),
    ] {
        let backing = memory.allocate(PAGE).unwrap();
        let range = ByteRange::new(GuestVa(start), PAGE as u64).unwrap();
        maps.push(memory.map(range, backing, 0, protection).unwrap());
    }
    Space {
        memory,
        a: maps[0],
        b: maps[1],
    }
}
/// Writes guest bytes while no coordinator owns the space.
fn poke(memory: &Memory, at: u64, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    memory.write_exact(GuestVa(at), bytes).unwrap();
}
fn peek(memory: &Memory, at: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0; len];
    memory.read_exact(GuestVa(at), &mut out).unwrap();
    out
}
fn request(args: [u64; 6]) -> Request {
    Request {
        import: ImportId(1),
        args,
        rsp: GuestVa(STACK),
    }
}

/// What the guest's import call returned, and how the session ended.
#[derive(Debug, PartialEq)]
struct Outcome {
    guest: Result<Reply, Error>,
    failure: Option<Error>,
}
/// Runs one import call: the guest parks with `request`, the driver seals and
/// runs `provider` under service access, then responds and resumes, or
/// aborts on a host failure. The session is then closed so the test can read
/// guest memory directly.
fn serve<P: MemoryPort + 'static>(
    port: P,
    request: Request,
    provider: impl FnOnce(&mut ServiceAccess<'_, P>, &Request) -> Result<Reply, Error>,
) -> Outcome {
    let coordinator = Coordinator::start(port, AddressMode::CheckedTranslated).unwrap();
    let mut guest = coordinator.enter().unwrap();
    let worker = thread::spawn(move || {
        let result = guest.call(request);
        guest.exit();
        result
    });
    assert!(coordinator.wait_for_request(LONG).unwrap());
    let mut sealed = coordinator
        .seal(coordinator.quiesce(LONG).unwrap())
        .map_err(|e| e.1)
        .unwrap();
    let (id, call) = sealed.requests().next().unwrap();
    assert_eq!(call, request);
    match coordinator.service(&mut sealed, |access| provider(access, &call)) {
        Ok(reply) => {
            coordinator.respond(&mut sealed, id, reply).unwrap();
            coordinator.resume(sealed).map_err(|e| e.1).unwrap();
        }
        // A session the service access already ended rejects the seal.
        Err(error) => match coordinator.abort(sealed, error) {
            Ok(()) => {}
            Err((_, rejected)) => {
                assert_eq!(rejected, Error::Closed);
                assert!(coordinator.failure().is_some());
            }
        },
    }
    let guest = worker.join().unwrap();
    let failure = coordinator.failure();
    if failure.is_none() {
        let sealed = coordinator
            .seal(coordinator.quiesce(LONG).unwrap())
            .map_err(|e| e.1)
            .unwrap();
        coordinator.close(sealed).map_err(|e| e.1).unwrap();
    }
    Outcome { guest, failure }
}
fn model(space: &Space) -> ModelPort {
    ModelPort::new(space.memory.clone())
}
fn ok(guest: Reply) -> Outcome {
    Outcome {
        guest: Ok(guest),
        failure: None,
    }
}
/// Decodes `signature`, hands the arguments to `seen`, and answers success
/// with `0`, or the guest code of a fault.
fn decoded(
    space: &Space,
    signature: &Signature,
    request: Request,
    seen: impl FnOnce(&Args),
) -> (Outcome, Option<Fault>) {
    let mut fault = None;
    let outcome = serve(model(space), request, |access, call| {
        Ok(match decode(access, signature, call)? {
            Ok(args) => {
                seen(&args);
                ret(0)
            }
            Err(f) => {
                fault = Some(f);
                ret(code(f))
            }
        })
    });
    (outcome, fault)
}
fn sig(args: &'static [Arg]) -> Signature {
    Signature { args, ret: RET }
}
fn int(width: Width, signed: bool) -> Arg {
    Arg::Int { width, signed }
}

#[test]
fn integers_truncate_or_sign_extend_per_width_in_registers_and_stack_slots() {
    let widths = [Width::W8, Width::W16, Width::W32, Width::W64];
    let args: Vec<Arg> = (0..16).map(|i| int(widths[i % 4], i % 8 >= 4)).collect();
    let signature = sig(args.leak());
    // Every slot holds garbage above every narrow width.
    let raw = |i: usize| 0xa5a5_5a5a_f0f0_8080u64.rotate_left(i as u32 * 4) | 0x80;
    let space = space();
    for k in 0..10 {
        poke(
            &space.memory,
            STACK + 8 + 8 * k,
            &raw(6 + k as usize).to_le_bytes(),
        );
    }
    let registers = std::array::from_fn(raw);
    let mut values = Vec::new();
    let (outcome, fault) = decoded(&space, &signature, request(registers), |args| {
        values = (0..17).map(|i| args.value(i)).collect();
    });
    assert_eq!((outcome, fault), (ok(ret(0)), None));
    for (i, value) in values.iter().take(16).enumerate() {
        let (width, signed) = (widths[i % 4], i % 8 >= 4);
        let expected = if signed {
            Value::Signed(width.sign_extend(raw(i)))
        } else {
            Value::Unsigned(width.truncate(raw(i)))
        };
        assert_eq!(*value, Some(expected), "arg {i}");
    }
    // Spot values by hand: bit 7 is set in every slot.
    assert_eq!(values[0], Some(Value::Unsigned(raw(0) & 0xff)));
    assert_eq!(
        values[4],
        Some(Value::Signed(-128 | (raw(4) & 0x7f) as i64))
    );
    assert!(matches!(values[10], Some(Value::Unsigned(v)) if v == raw(10) & 0xffff_ffff));
    assert_eq!(values[16], None, "no value beyond the arity");
}

#[test]
fn results_extend_by_width_and_signedness() {
    let narrow = |width, signed| Ret::Int { width, signed };
    let rax = |r: Ret, v| match r.reply(v) {
        Reply::Return { rax, rdx } => {
            assert_eq!(rdx, 0);
            rax
        }
    };
    let garbage = 0xdead_beef_0000_0000;
    assert_eq!(rax(narrow(Width::W32, true), garbage | 0xffff_fff2), EFAULT);
    assert_eq!(
        rax(narrow(Width::W32, false), garbage | 0xffff_fff2),
        0xffff_fff2
    );
    assert_eq!(rax(narrow(Width::W8, true), 0x1ff), u64::MAX);
    assert_eq!(rax(narrow(Width::W8, false), 0x1ff), 0xff);
    assert_eq!(rax(narrow(Width::W64, true), garbage), garbage);
    assert_eq!(rax(Ret::Void, garbage), 0);
}

#[test]
fn unreadable_stack_slots_are_a_host_failure_never_a_guest_code() {
    let signature = sig(&[Arg::Int {
        width: Width::W64,
        signed: false,
    }; 8]);
    let space = space();
    for rsp in [HOLE - 16, HOLE - 8, NONE, u64::MAX - 8] {
        let request = Request {
            rsp: GuestVa(rsp),
            ..request([0; 6])
        };
        let (outcome, fault) = decoded(&space, &signature, request, |_| panic!("decoded"));
        assert_eq!(fault, None);
        assert_eq!(
            outcome,
            Outcome {
                guest: Err(Error::Closed),
                failure: Some(Error::Stack)
            },
            "rsp {rsp:#x}"
        );
    }
    // The last readable slots end exactly at the hole.
    poke(&space.memory, HOLE - 8, &9u64.to_le_bytes());
    let request = Request {
        rsp: GuestVa(HOLE - 24),
        ..request([0; 6])
    };
    let mut eighth = None;
    let (outcome, _) = decoded(&space, &signature, request, |args| {
        eighth = args.value(7);
    });
    assert_eq!(outcome, ok(ret(0)));
    assert_eq!(eighth, Some(Value::Unsigned(9)));
}

const STRING: Arg = Arg::Str {
    max: 64,
    null: Null::Rejected,
};
const OPTIONAL: Arg = Arg::Str {
    max: 4096,
    null: Null::Allowed,
};

/// Decodes `[STRING-like arg]` at `at` and returns the string or the fault.
fn string(space: &Space, arg: Arg, at: u64) -> Result<Option<Vec<u8>>, Fault> {
    let args: &'static [Arg] = vec![arg].leak();
    let mut seen = None;
    let (outcome, fault) = decoded(space, &sig(args), request([at, 0, 0, 0, 0, 0]), |args| {
        seen = Some(args.input(0).map(<[u8]>::to_vec));
    });
    match fault {
        Some(f) => {
            assert_eq!(outcome, ok(ret(code(f))));
            Err(f)
        }
        None => {
            assert_eq!(outcome, ok(ret(0)));
            Ok(seen.unwrap())
        }
    }
}
fn fault(arg: u8, error: ArgError) -> Fault {
    Fault { arg, error }
}

#[test]
fn strings_are_terminated_bounded_and_checked() {
    let space = space();
    let m = &space.memory;
    poke(m, A, b"hello\0");
    assert_eq!(string(&space, STRING, A), Ok(Some(b"hello".to_vec())));
    poke(m, A + 0x100, b"\0");
    assert_eq!(string(&space, STRING, A + 0x100), Ok(Some(Vec::new())));
    // Null: rejected is a guest fault, allowed is no string.
    assert_eq!(string(&space, STRING, 0), Err(fault(0, ArgError::Null)));
    assert_eq!(string(&space, OPTIONAL, 0), Ok(None));
    // 63 bytes and a NUL fit a 64-byte maximum; 64 bytes do not, even though
    // a NUL follows just past the maximum: never a truncated prefix.
    poke(m, A + 0x200, &[b'x'; 63]);
    poke(m, A + 0x200 + 63, b"\0");
    assert_eq!(string(&space, STRING, A + 0x200), Ok(Some(vec![b'x'; 63])));
    poke(m, A + 0x300, &[b'y'; 64]);
    poke(m, A + 0x300 + 64, b"\0");
    assert_eq!(
        string(&space, STRING, A + 0x300),
        Err(fault(0, ArgError::Unterminated))
    );
    // A string that crosses into the next mapping is contiguous guest memory.
    poke(m, B - 10, &[b'z'; 10]);
    poke(m, B, b"tail\0");
    let crossing = [&[b'z'; 10][..], b"tail"].concat();
    assert_eq!(string(&space, OPTIONAL, B - 10), Ok(Some(crossing)));
    // A string terminated just before a hole succeeds although its first
    // chunk would cross into the hole; one that runs into the hole faults.
    poke(m, HOLE - 300, &[b'w'; 299]);
    poke(m, HOLE - 1, b"\0");
    assert_eq!(
        string(&space, OPTIONAL, HOLE - 300),
        Ok(Some(vec![b'w'; 299]))
    );
    assert_eq!(string(&space, OPTIONAL, HOLE - 1), Ok(Some(Vec::new())));
    poke(m, HOLE - 1, b"w");
    assert_eq!(
        string(&space, OPTIONAL, HOLE - 300),
        Err(fault(0, ArgError::Fault))
    );
    // Read permission: a read-only mapping is fine, an inaccessible one is not.
    assert_eq!(string(&space, STRING, RO), Ok(Some(Vec::new())));
    assert_eq!(string(&space, STRING, NONE), Err(fault(0, ArgError::Fault)));
    // Unmapped and wrapping addresses.
    assert_eq!(string(&space, STRING, HOLE), Err(fault(0, ArgError::Fault)));
    assert_eq!(
        string(&space, STRING, u64::MAX - 2),
        Err(fault(0, ArgError::Fault))
    );
}

/// A model port that counts service reads (bytes) and checks, and can make
/// every check fail with a host error.
struct Probe {
    port: ModelPort,
    read: Arc<AtomicUsize>,
    checks: Arc<AtomicUsize>,
    check_error: Option<Error>,
}
impl Probe {
    fn new(space: &Space, check_error: Option<Error>) -> Self {
        Self {
            port: model(space),
            read: Arc::default(),
            checks: Arc::default(),
            check_error,
        }
    }
}
impl MemoryPort for Probe {
    fn kind(&self) -> PortKind {
        self.port.kind()
    }
    fn prepare_address_space(&mut self, mode: AddressMode) -> Result<u64, Error> {
        self.port.prepare_address_space(mode)
    }
    fn begin_cpu_epoch(&mut self, space: u64) -> Result<u64, Error> {
        self.port.begin_cpu_epoch(space)
    }
    fn read(&mut self, epoch: u64, address: GuestVa, out: &mut [u8]) -> Result<(), Error> {
        self.read.fetch_add(out.len(), Ordering::Relaxed);
        self.port.read(epoch, address, out)
    }
    fn write(&mut self, epoch: u64, address: GuestVa, bytes: &[u8]) -> Result<(), Error> {
        self.port.write(epoch, address, bytes)
    }
    fn check(&self, epoch: u64, address: GuestVa, len: usize, write: bool) -> Result<(), Error> {
        self.checks.fetch_add(1, Ordering::Relaxed);
        match self.check_error {
            Some(error) => Err(error),
            None => self.port.check(epoch, address, len, write),
        }
    }
    fn seal_cpu_epoch(&mut self, quiesced: &QuiescedEpoch) -> Result<Vec<(BackingId, u64)>, Error> {
        self.port.seal_cpu_epoch(quiesced)
    }
    fn lend_service_access(&mut self, epoch: u64) -> Result<(), Error> {
        self.port.lend_service_access(epoch)
    }
    fn release_service_access(&mut self, epoch: u64) -> Result<(), Error> {
        self.port.release_service_access(epoch)
    }
    fn resume_cpu_epoch(&mut self, epoch: u64) -> Result<u64, Error> {
        self.port.resume_cpu_epoch(epoch)
    }
    fn close(&mut self, epoch: u64) -> Result<(), Error> {
        self.port.close(epoch)
    }
}

#[test]
fn string_copies_grow_with_the_length_not_the_maximum() {
    let space = space();
    let signature = sig(&[OPTIONAL]);
    for len in [0usize, 10, 100, 1000, 4095] {
        let at = A + 1;
        poke(&space.memory, at, &vec![b's'; len]);
        poke(&space.memory, at + len as u64, b"\0");
        let port = Probe::new(&space, None);
        let (read, checks) = (port.read.clone(), port.checks.clone());
        let mut seen = 0;
        let outcome = serve(port, request([at, 0, 0, 0, 0, 0]), |access, call| {
            let args = decode(access, &signature, call)?.unwrap();
            seen = args.input(0).unwrap().len();
            Ok(ret(0))
        });
        assert_eq!((outcome, seen), (ok(ret(0)), len));
        let (read, checks) = (read.load(Ordering::Relaxed), checks.load(Ordering::Relaxed));
        assert!(
            read <= (2 * (len + 1) + 64).min(4096),
            "{read} bytes for {len}"
        );
        // One check per doubling chunk: logarithmic in the length.
        assert!(checks <= 8, "{checks} checks for {len}");
    }
}

#[test]
fn host_check_failures_are_never_guest_faults() {
    let space = space();
    for error in [
        Error::Memory(MemoryError::Busy),
        Error::Memory(MemoryError::Poisoned),
        Error::StaleCapability,
        Error::Host,
    ] {
        for (signature, args) in [
            (sig(&[STRING]), [A, 0, 0, 0, 0, 0]),
            (sig(SIZED), [A, 8, B, 8, 0, 0]),
            (sig(&[OPTIONAL; 7]), [0; 6]),
        ] {
            let mut decoded = None;
            let outcome = serve(
                Probe::new(&space, Some(error)),
                request(args),
                |access, call| {
                    let result = decode(access, &signature, call);
                    decoded = Some(result.as_ref().map(|_| ()).map_err(|e| *e));
                    result?.unwrap();
                    Ok(ret(0))
                },
            );
            // Stack slots included: a host check failure is passed through.
            assert_eq!(decoded, Some(Err(error)));
            assert_eq!(
                outcome,
                Outcome {
                    guest: Err(Error::Closed),
                    failure: Some(error)
                },
                "{error:?}"
            );
        }
    }
}

/// `[In{len: arg 1}, U32 length, Out{len: arg 3}, U64 length]`.
const SIZED: &[Arg] = &[
    Arg::In {
        len: Len::Arg(1),
        null: Null::Rejected,
    },
    Arg::Int {
        width: Width::W32,
        signed: false,
    },
    Arg::Out {
        len: Len::Arg(3),
        null: Null::Allowed,
    },
    Arg::Int {
        width: Width::W64,
        signed: false,
    },
];
/// Decodes SIZED and returns the input bytes and output length.
fn sized(space: &Space, args: [u64; 4]) -> Result<(Vec<u8>, usize), Fault> {
    let mut seen = None;
    let (outcome, fault) = decoded(
        space,
        &sig(SIZED),
        request([args[0], args[1], args[2], args[3], 0, 0]),
        |a| seen = Some((a.input(0).unwrap().to_vec(), a.output_len(2).unwrap())),
    );
    match fault {
        Some(f) => {
            assert_eq!(outcome, ok(ret(code(f))));
            Err(f)
        }
        None => Ok(seen.unwrap()),
    }
}

#[test]
fn length_relations_are_capped_and_checked_before_use() {
    let space = space();
    let pattern: Vec<u8> = (0..32).collect();
    poke(&space.memory, A, &pattern);
    assert_eq!(
        sized(&space, [A, 16, B, 8]),
        Ok((pattern[..16].to_vec(), 8))
    );
    // The length argument is a U32: garbage above bit 31 is discarded.
    assert_eq!(
        sized(&space, [A, 0xffff_ffff_0000_0020, B, 0]),
        Ok((pattern.clone(), 0))
    );
    // Zero length touches no memory, even at an unmapped address; a null
    // output that may be null has length 0 whatever its length argument.
    assert_eq!(sized(&space, [HOLE, 0, HOLE, 0]), Ok((Vec::new(), 0)));
    assert_eq!(
        sized(&space, [A, 4, 0, 4096]),
        Ok((pattern[..4].to_vec(), 0))
    );
    // Null is still rejected at zero length.
    assert_eq!(sized(&space, [0, 0, B, 0]), Err(fault(0, ArgError::Null)));
    // Caps come before memory: the input is too large before it is checked.
    let over = u64::from(MAX_BUFFER) + 1;
    assert_eq!(
        sized(&space, [HOLE, over, B, 0]),
        Err(fault(0, ArgError::TooLarge))
    );
    assert_eq!(
        sized(&space, [A, 0, B, over]),
        Err(fault(2, ArgError::TooLarge))
    );
    // A full 64-bit length is rejected before any size arithmetic.
    assert_eq!(
        sized(&space, [A, 4, B, u64::MAX]),
        Err(fault(2, ArgError::TooLarge))
    );
    // Each is within MAX_BUFFER, but together they exceed MAX_COPY.
    let half = u64::from(MAX_COPY / 2);
    assert_eq!(
        sized(&space, [HOLE, half, HOLE, half + 1]),
        Err(fault(2, ArgError::TooLarge))
    );
    assert_eq!(
        sized(&space, [A, half, HOLE, half]),
        Err(fault(0, ArgError::Fault))
    );
    // Ranges: crossing into the hole, wrapping, and permissions.
    assert_eq!(
        sized(&space, [A, 8, HOLE - 4, 8]),
        Err(fault(2, ArgError::Fault))
    );
    assert_eq!(
        sized(&space, [B - 4, 4096 + 8, B, 0]),
        Err(fault(0, ArgError::Fault))
    );
    assert_eq!(
        sized(&space, [u64::MAX - 3, 8, B, 0]),
        Err(fault(0, ArgError::Fault))
    );
    assert_eq!(
        sized(&space, [A, 8, u64::MAX - 3, 8]),
        Err(fault(2, ArgError::Fault))
    );
    assert_eq!(sized(&space, [RO, 8, A, 8]), Ok((vec![0; 8], 8)));
    assert_eq!(
        sized(&space, [NONE, 8, A, 8]),
        Err(fault(0, ArgError::Fault))
    );
    assert_eq!(sized(&space, [A, 8, RO, 8]), Err(fault(2, ArgError::Fault)));
    // A range spanning both writable mappings is one contiguous output.
    assert_eq!(sized(&space, [A, 0, B - 4, 8]), Ok((Vec::new(), 8)));
}

/// `[Out 8 bytes, Out 8 bytes, In 8 bytes]`.
const TWO_OUT: &[Arg] = &[
    Arg::Out {
        len: Len::Fixed(8),
        null: Null::Rejected,
    },
    Arg::Out {
        len: Len::Fixed(8),
        null: Null::Rejected,
    },
    Arg::In {
        len: Len::Fixed(8),
        null: Null::Rejected,
    },
];
/// A provider that copies the input to both outputs, plus one and plus two.
fn copy_twice<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    args: &Args,
) -> Result<Reply, Error> {
    let mut word = [0; 8];
    word.copy_from_slice(args.input(2).unwrap());
    let x = u64::from_le_bytes(word);
    let (one, two) = ((x + 1).to_le_bytes(), (x + 2).to_le_bytes());
    Ok(match args.write(access, &[&one, &two])? {
        Ok(()) => ret(0),
        Err(f) => ret(code(f)),
    })
}

#[test]
fn outputs_are_written_all_or_nothing() {
    let space = space();
    let m = &space.memory;
    poke(m, A + 0x10, &40u64.to_le_bytes());
    let mark = [0xee; 8];
    for at in [A, B] {
        poke(&space.memory, at, &mark);
    }
    let run = |first, second| {
        serve(
            model(&space),
            request([first, second, A + 0x10, 0, 0, 0]),
            |access, call| match decode(access, &sig(TWO_OUT), call)? {
                Ok(args) => copy_twice(access, &args),
                Err(f) => Ok(ret(code(f))),
            },
        )
    };
    // Success writes every output: a provider that answered success without
    // writing would leave the marks.
    assert_eq!(run(A, B), ok(ret(0)));
    assert_eq!(peek(m, A, 8), 41u64.to_le_bytes());
    assert_eq!(peek(m, B, 8), 42u64.to_le_bytes());
    // An invalid second output: guest code, and the first is not written.
    for second in [RO, NONE, HOLE, HOLE - 4, 0] {
        poke(m, A, &mark);
        assert_eq!(run(A, second), ok(ret(EFAULT)), "{second:#x}");
        assert_eq!(peek(m, A, 8), mark, "{second:#x}");
    }
}

#[test]
fn outputs_are_rechecked_before_the_first_write() {
    // Decoded while both destinations were writable; written back in a later
    // session where the second one is read-only, as a write-back after a wait
    // revalidates. Nothing is written and the guest gets the fault code.
    let first = space();
    poke(&first.memory, A + 0x10, &1u64.to_le_bytes());
    let mut kept = None;
    let outcome = serve(
        model(&first),
        request([A, B, A + 0x10, 0, 0, 0]),
        |access, call| {
            kept = Some(decode(access, &sig(TWO_OUT), call)?.unwrap());
            Ok(ret(0))
        },
    );
    assert_eq!(outcome, ok(ret(0)));
    let args = kept.unwrap();
    let later = Memory::with_backend(1 << 20, Backend::Model);
    for (start, protection) in [(A, Protection::ReadWrite), (B, Protection::Read)] {
        let backing = later.allocate(PAGE).unwrap();
        let range = ByteRange::new(GuestVa(start), PAGE as u64).unwrap();
        later.map(range, backing, 0, protection).unwrap();
    }
    let outcome = serve(
        ModelPort::new(later.clone()),
        request([0; 6]),
        |access, _| copy_twice(access, &args),
    );
    assert_eq!(outcome, ok(ret(EFAULT)));
    assert_eq!(peek(&later, A, 8), [0; 8]);
    assert_eq!(peek(&later, B, 8), [0; 8]);
}

#[test]
fn a_provider_output_shape_mismatch_is_a_host_failure() {
    let space = space();
    let shapes: [&[&[u8]]; 4] = [
        &[],
        &[&[0; 8]],
        &[&[0; 8], &[0; 4]],
        &[&[0; 8], &[0; 8], &[0; 8]],
    ];
    for outputs in shapes {
        poke(&space.memory, A, &[0xee; 8]);
        let outcome = serve(
            model(&space),
            request([A, B, A, 0, 0, 0]),
            |access, call| {
                let args = decode(access, &sig(TWO_OUT), call)?.unwrap();
                args.write(access, outputs)?.unwrap();
                Ok(ret(0))
            },
        );
        assert_eq!(
            outcome,
            Outcome {
                guest: Err(Error::Closed),
                failure: Some(Error::Host)
            }
        );
        assert_eq!(peek(&space.memory, A, 8), [0xee; 8], "nothing written");
    }
}

#[test]
fn host_copy_failures_abort_and_never_become_guest_codes() {
    // An input whose backing another owner holds: the range check passes,
    // the copy is Busy, and that is a host failure, not EFAULT.
    let space = space();
    let mut decoded_fault = None;
    let outcome = serve(
        model(&space),
        request([A, B, A, 0, 0, 0]),
        |access, call| {
            let lease = space.memory.try_lease(space.a).unwrap();
            let result = decode(access, &sig(TWO_OUT), call);
            drop(lease);
            decoded_fault = Some(
                result
                    .as_ref()
                    .map(|r| r.as_ref().err().copied())
                    .map_err(|e| *e),
            );
            result?.unwrap();
            Ok(ret(0))
        },
    );
    assert_eq!(decoded_fault, Some(Err(Error::Memory(MemoryError::Busy))));
    assert_eq!(
        outcome,
        Outcome {
            guest: Err(Error::Closed),
            failure: Some(Error::Memory(MemoryError::Busy))
        }
    );
    // Both outputs checked; the first write lands and the second copy is
    // Busy: a partial result, so the session ends with a host failure even
    // if the provider tried to answer the guest.
    let space = self::space();
    poke(&space.memory, A + 0x10, &5u64.to_le_bytes());
    let mut write = None;
    let outcome = serve(
        model(&space),
        request([A, B, A + 0x10, 0, 0, 0]),
        |access, call| {
            let args = decode(access, &sig(TWO_OUT), call)?.unwrap();
            let lease = space.memory.try_lease_read(space.b).unwrap();
            write = Some(args.write(access, &[&[1; 8], &[2; 8]]));
            drop(lease);
            Ok(ret(EFAULT))
        },
    );
    assert_eq!(write, Some(Err(Error::Memory(MemoryError::Busy))));
    assert_eq!(
        outcome,
        Outcome {
            guest: Err(Error::Closed),
            failure: Some(Error::Host)
        }
    );
}

#[test]
fn faults_are_reported_in_argument_order_after_nulls_and_caps() {
    // [Str, In{len: arg 2}, U16 length, Out 8]
    const MIXED: &[Arg] = &[
        Arg::Str {
            max: 16,
            null: Null::Rejected,
        },
        Arg::In {
            len: Len::Arg(2),
            null: Null::Rejected,
        },
        Arg::Int {
            width: Width::W16,
            signed: false,
        },
        Arg::Out {
            len: Len::Fixed(8),
            null: Null::Rejected,
        },
    ];
    let space = space();
    let run = |args: [u64; 4]| {
        decoded(
            &space,
            &sig(MIXED),
            request([args[0], args[1], args[2], args[3], 0, 0]),
            |_| {},
        )
        .1
    };
    poke(&space.memory, A, b"ok\0");
    assert_eq!(run([A, A, 4, B]), None);
    // A null later argument wins over an earlier memory fault.
    assert_eq!(run([HOLE, A, 4, 0]), Some(fault(3, ArgError::Null)));
    assert_eq!(run([HOLE, HOLE, 4, RO]), Some(fault(0, ArgError::Fault)));
    assert_eq!(run([A, HOLE, 4, RO]), Some(fault(1, ArgError::Fault)));
    assert_eq!(run([A, A, 4, RO]), Some(fault(3, ArgError::Fault)));
    // U16 length: 0x1_0004 truncates to 4.
    assert_eq!(run([A, A, 0x1_0004, B]), None);
}
