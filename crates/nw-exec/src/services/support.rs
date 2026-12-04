//! Support providers (#139): the C runtime's byte-string primitives, the
//! C++ pure-virtual handler, random bytes and real-time clock conversions.
//!
//! Every provider reads and writes canonical guest memory through the sealed
//! epoch's [`ServiceAccess`], so its effects are ordinary guest writes with
//! the same ownership and versioning as any other service. Semantics and
//! sources are in docs/SUPPORT_IMPORTS.md; the classification that selected
//! these imports is in docs/SUPPORT_IMPORTS_PLAN.md.
//!
//! The string primitives behave as ISO C (C11 7.24, 7.22.1.4) in the "C"
//! locale. A guest pointer that a native implementation would dereference
//! and that cannot be accessed ends the session with the memory error, as a
//! native fault would; the provider never answers it with a code. Reads walk
//! forward in page-bounded chunks, and a chunk that cannot be read whole is
//! retried byte by byte, so no byte past the one a native scan would stop at
//! decides the outcome. Every provider that writes first finishes all of its
//! reads, then checks its whole destination, then writes, so an inaccessible
//! pointer never leaves a partial result. A failure after the first write
//! (for example contention the check cannot exclude) ends the session as a
//! host failure instead. Inputs the standard leaves undefined and whose
//! console behaviour is not verified (an unsupported `strtoul` base) stop the
//! session with [`Error::UnsupportedProfile`] instead of a guessed answer.
use super::{Args, Service, dispatch::int};
use crate::{
    Error,
    coordinator::{MemoryPort, ServiceAccess},
};
use nw_kernel::{Error as ClockError, GuestClock, clock::Domain};
use nw_memory::{ByteRange, GuestVa};

/// Read chunks never cross a boundary of this alignment. It is the smallest
/// page the guest address space maps, so a chunk lies in one page.
const PAGE: u64 = 4096;
/// Bytes copied per chunk by `MemCopy` and `MemFill`.
const CHUNK: usize = 64 << 10;
/// The longest `StrFind` needle, in bytes without its terminator. The
/// matcher keeps one table entry per needle byte; a longer needle stops the
/// session instead of growing host memory with guest input.
pub const MAX_NEEDLE: u64 = 64 << 10;
/// FreeBSD `ERANGE`: a `strtoul` result that does not fit.
pub const ERANGE: u32 = 34;

/// Overflowing guest address arithmetic: a native access would fault.
fn wrapped() -> Error {
    Error::Memory(nw_memory::Error::Overflow)
}
fn offset(at: u64, by: u64) -> Result<u64, Error> {
    at.checked_add(by).ok_or_else(wrapped)
}

/// Guest bytes read forward from an address, a page-bounded chunk at a time.
struct Reader {
    next: u64,
    pos: usize,
    len: usize,
    buf: Box<[u8; PAGE as usize]>,
}
impl Reader {
    fn new(at: u64) -> Self {
        Self {
            next: at,
            pos: 0,
            len: 0,
            buf: Box::new([0; PAGE as usize]),
        }
    }
    /// The next byte. A chunk ends at the page boundary; one that cannot be
    /// read whole is read one byte at a time, so the error is the first
    /// inaccessible byte's own. O(1) amortized: one guest read per chunk, or
    /// two accesses per byte on the fallback path.
    fn byte<P: MemoryPort>(&mut self, access: &mut ServiceAccess<'_, P>) -> Result<u8, Error> {
        if self.pos == self.len {
            let at = self.next;
            let room = (PAGE - at % PAGE) as usize;
            self.len = match access.read(GuestVa(at), &mut self.buf[..room]) {
                Ok(()) => room,
                Err(_) => {
                    access.read(GuestVa(at), &mut self.buf[..1])?;
                    1
                }
            };
            self.pos = 0;
            self.next = offset(at, self.len as u64)?;
        }
        self.pos += 1;
        Ok(self.buf[self.pos - 1])
    }
}

/// The length of the string at `at`, stopping after `limit` bytes if no NUL
/// comes first. O(n) for n bytes scanned.
fn length<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    at: u64,
    limit: u64,
) -> Result<u64, Error> {
    let mut reader = Reader::new(at);
    let mut n = 0;
    while n < limit && reader.byte(access)? != 0 {
        n += 1;
    }
    Ok(n)
}

/// Copies `len` bytes whose source was already read (or checked) and whose
/// destination was already checked, in chunks, in the direction that is
/// correct for overlapping ranges. One chunk snapshots its whole source.
/// Larger copies first prove a safe direction across canonical aliases.
/// O(len) byte work and O(min(len, CHUNK)) payload memory, plus the
/// bounded mapping metadata walk for larger copies.
fn copy<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    dst: u64,
    src: u64,
    len: u64,
) -> Result<(), Error> {
    if len == 0 {
        return Ok(());
    }
    let backward = len > CHUNK as u64
        && access.copy_backwards(
            ByteRange::new(GuestVa(src), len)?,
            ByteRange::new(GuestVa(dst), len)?,
        )?;
    let mut buf = vec![0; len.min(CHUNK as u64) as usize];
    let mut done = 0;
    while done < len {
        let n = (len - done).min(CHUNK as u64);
        let at = if backward { len - done - n } else { done };
        let chunk = &mut buf[..n as usize];
        access.read(GuestVa(src + at), chunk)?;
        access.write(GuestVa(dst + at), chunk)?;
        done += n;
    }
    Ok(())
}

/// Writes `len` copies of `byte` at the checked destination `dst`.
fn fill<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    dst: u64,
    byte: u8,
    len: u64,
) -> Result<(), Error> {
    if len == 0 {
        return Ok(());
    }
    let buf = vec![byte; len.min(CHUNK as u64) as usize];
    let mut done = 0;
    while done < len {
        let n = (len - done).min(CHUNK as u64);
        access.write(GuestVa(dst + done), &buf[..n as usize])?;
        done += n;
    }
    Ok(())
}

/// Checks that `[at, at + len)` may be read (or written) as one access.
fn check<P: MemoryPort>(
    access: &ServiceAccess<'_, P>,
    at: u64,
    len: u64,
    write: bool,
) -> Result<(), Error> {
    if len == 0 {
        return Ok(());
    }
    offset(at, len)?;
    let len = usize::try_from(len).map_err(|_| wrapped())?;
    access.check(GuestVa(at), len, write)
}

/// `strcmp`/`strncmp`: compares at most `limit` bytes as `unsigned char`.
/// The result is the difference of the first differing bytes (0 when equal),
/// which has the sign ISO C requires. O(n) for n bytes compared.
fn compare<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    a: u64,
    b: u64,
    limit: u64,
) -> Result<i32, Error> {
    let (mut ra, mut rb) = (Reader::new(a), Reader::new(b));
    let mut n = 0;
    while n < limit {
        let (x, y) = (ra.byte(access)?, rb.byte(access)?);
        if x != y || x == 0 {
            return Ok(i32::from(x) - i32::from(y));
        }
        n += 1;
    }
    Ok(0)
}

/// `strstr`: the address of the first occurrence of the needle in the
/// haystack, the haystack for an empty needle, or 0. Knuth-Morris-Pratt over
/// the streamed haystack: O(h + m) time and O(m) memory for a haystack of h
/// bytes and a needle of m <= MAX_NEEDLE bytes (the pattern plus one `usize`
/// per byte, at most 576 KiB), so no input is quadratic.
fn find<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    haystack: u64,
    needle: u64,
) -> Result<u64, Error> {
    let m = length(access, needle, MAX_NEEDLE + 1)?;
    if m > MAX_NEEDLE {
        return Err(Error::UnsupportedProfile);
    }
    if m == 0 {
        return Ok(haystack);
    }
    let mut pattern = vec![0; m as usize];
    access.read(GuestVa(needle), &mut pattern)?;
    // fail[i]: the length of the longest proper border of pattern[..=i].
    let mut fail = vec![0usize; pattern.len()];
    let mut k = 0;
    for i in 1..pattern.len() {
        while k > 0 && pattern[i] != pattern[k] {
            k = fail[k - 1];
        }
        if pattern[i] == pattern[k] {
            k += 1;
        }
        fail[i] = k;
    }
    let mut reader = Reader::new(haystack);
    let (mut at, mut k) = (0u64, 0usize);
    loop {
        let c = reader.byte(access)?;
        if c == 0 {
            return Ok(0);
        }
        while k > 0 && c != pattern[k] {
            k = fail[k - 1];
        }
        if c == pattern[k] {
            k += 1;
        }
        at += 1;
        if k == pattern.len() {
            return offset(haystack, at - m);
        }
    }
}

/// The value of an ASCII digit or letter in bases up to 36.
fn digit(c: u8) -> Option<u64> {
    match c {
        b'0'..=b'9' => Some(u64::from(c - b'0')),
        b'a'..=b'z' => Some(u64::from(c - b'a') + 10),
        b'A'..=b'Z' => Some(u64::from(c - b'A') + 10),
        _ => None,
    }
}

/// What `strtoul` parsed: the value, the bytes consumed (0 when nothing was
/// converted) and whether the magnitude overflowed.
struct Parsed {
    value: u64,
    used: u64,
    overflow: bool,
}

/// ISO C `strtoul` in the "C" locale, read from guest memory. Only the
/// subject sequence and the byte after it are read. O(n) for n bytes.
fn parse_unsigned<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    at: u64,
    base: i64,
) -> Result<Parsed, Error> {
    // Unsupported bases have no verified console result.
    if base != 0 && !(2..=36).contains(&base) {
        return Err(Error::UnsupportedProfile);
    }
    let mut reader = Reader::new(at);
    let mut c = reader.byte(access)?;
    let mut pos = 0u64;
    // C-locale isspace: space, \t, \n, \v, \f, \r.
    while matches!(c, b' ' | b'\t'..=b'\r') {
        c = reader.byte(access)?;
        pos += 1;
    }
    let negative = c == b'-';
    if c == b'+' || c == b'-' {
        c = reader.byte(access)?;
        pos += 1;
    }
    let mut base = base as u64;
    // A "0x" prefix counts only when a hex digit follows it; otherwise the
    // subject sequence is the "0" alone.
    let mut zero = None;
    if (base == 0 || base == 16) && c == b'0' {
        let next = reader.byte(access)?;
        if next == b'x' || next == b'X' {
            let after = reader.byte(access)?;
            if digit(after).is_some_and(|d| d < 16) {
                base = 16;
                c = after;
                pos += 2;
            } else {
                zero = Some(pos + 1);
            }
        } else {
            if base == 0 {
                base = 8;
            }
            // Re-scan from the second byte with the leading zero consumed.
            c = next;
            pos += 1;
            return digits(access, reader, c, pos, base, negative, true);
        }
    } else if base == 0 {
        base = 10;
    }
    if let Some(used) = zero {
        // "0x" not followed by a hex digit: the value 0 from the "0".
        return Ok(Parsed {
            value: 0,
            used,
            overflow: false,
        });
    }
    digits(access, reader, c, pos, base, negative, false)
}

/// The digit run of `strtoul` starting at byte `c` (offset `pos`). `any` says
/// a digit was already consumed (a leading zero).
fn digits<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    mut reader: Reader,
    mut c: u8,
    mut pos: u64,
    base: u64,
    negative: bool,
    mut any: bool,
) -> Result<Parsed, Error> {
    let mut value = 0u64;
    let mut overflow = false;
    while let Some(d) = digit(c).filter(|&d| d < base) {
        any = true;
        match value.checked_mul(base).and_then(|v| v.checked_add(d)) {
            Some(v) if !overflow => value = v,
            _ => overflow = true,
        }
        c = reader.byte(access)?;
        pos += 1;
    }
    if !any {
        return Ok(Parsed {
            value: 0,
            used: 0,
            overflow: false,
        });
    }
    let value = match (overflow, negative) {
        (true, _) => u64::MAX,
        (false, true) => value.wrapping_neg(),
        (false, false) => value,
    };
    Ok(Parsed {
        value,
        used: pos,
        overflow,
    })
}

/// Answers one call of a C runtime support service: its raw 64-bit result.
/// `errno` is the calling thread's errno word, for `strtoul` only. Costs are per service above;
/// none blocks or waits.
pub(super) fn crt<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    service: Service,
    args: &Args,
    errno: Option<u64>,
) -> Result<u64, Error> {
    let arg = |i| int(args, i).map(|v| v as u64);
    use Service::*;
    Ok(match service {
        MemCopy => {
            let (dst, src, n) = (arg(0)?, arg(1)?, arg(2)?);
            check(access, src, n, false)?;
            check(access, dst, n, true)?;
            copy(access, dst, src, n)?;
            dst
        }
        MemFill => {
            let (dst, byte, n) = (arg(0)?, arg(1)? as u8, arg(2)?);
            check(access, dst, n, true)?;
            fill(access, dst, byte, n)?;
            dst
        }
        StrLength => length(access, arg(0)?, u64::MAX)?,
        StrCompare => compare(access, arg(0)?, arg(1)?, u64::MAX)? as i64 as u64,
        StrCompareBounded => compare(access, arg(0)?, arg(1)?, arg(2)?)? as i64 as u64,
        StrCopyBounded => {
            let (dst, src, n) = (arg(0)?, arg(1)?, arg(2)?);
            let len = length(access, src, n)?;
            check(access, dst, n, true)?;
            copy(access, dst, src, len)?;
            fill(access, offset(dst, len)?, 0, n - len)?;
            dst
        }
        StrAppendBounded => {
            let (dst, src, n) = (arg(0)?, arg(1)?, arg(2)?);
            // FreeBSD's strncat touches nothing when n is 0.
            if n == 0 {
                return Ok(dst);
            }
            let end = offset(dst, length(access, dst, u64::MAX)?)?;
            let len = length(access, src, n)?;
            check(access, end, offset(len, 1)?, true)?;
            copy(access, end, src, len)?;
            access.write(GuestVa(end + len), &[0])?;
            dst
        }
        StrFind => find(access, arg(0)?, arg(1)?)?,
        StrToUnsignedLong => {
            let (at, end, base) = (arg(0)?, arg(1)?, int(args, 2)?);
            let parsed = parse_unsigned(access, at, base)?;
            if end != 0 {
                check(access, end, 8, true)?;
            }
            if parsed.overflow {
                let errno = errno.ok_or(Error::Host)?;
                access.write(GuestVa(errno), &ERANGE.to_le_bytes())?;
            }
            if end != 0 {
                let stop = offset(at, parsed.used)?;
                access.write(GuestVa(end), &stop.to_le_bytes())?;
            }
            parsed.value
        }
        _ => return Err(Error::Host),
    })
}

/// A host source of random bytes for `RandomBytes`. `fill` writes every
/// byte of `out` or answers `false`; nothing else is assumed about it.
pub trait Entropy: Send {
    fn fill(&mut self, out: &mut [u8]) -> bool;
}

/// Random-number results.
pub mod random {
    /// The most bytes one call may ask for.
    pub const MAX_SIZE: u64 = 64;
}

/// Real-time clock results, records and limits.
pub mod rtc {
    /// A null date or tick pointer where both sources agree on this code.
    pub const INVALID_POINTER: u32 = 0x80B5_0002;
    /// Calendar year outside `[1, 9999]`.
    pub const INVALID_YEAR: u32 = 0x80B5_0008;
    /// Calendar month outside `[1, 12]`.
    pub const INVALID_MONTH: u32 = 0x80B5_0009;
    /// Calendar day outside `[1, days_in_month]`.
    pub const INVALID_DAY: u32 = 0x80B5_000A;
    /// Hour outside `[0, 23]`.
    pub const INVALID_HOUR: u32 = 0x80B5_000B;
    /// Minute outside `[0, 59]`.
    pub const INVALID_MINUTE: u32 = 0x80B5_000C;
    /// Second outside `[0, 59]`.
    pub const INVALID_SECOND: u32 = 0x80B5_000D;
    /// Microsecond outside `[0, 999_999]`.
    pub const INVALID_MICROSECOND: u32 = 0x80B5_000E;
    /// Ticks are microseconds since 0001-01-01T00:00:00 (proleptic
    /// Gregorian); this is the tick of 1970-01-01T00:00:00.
    pub const UNIX_EPOCH_TICK: u64 = 62_135_596_800 * 1_000_000;
    /// `{ u16 year, month, day, hour, minute, second; u32 microsecond }`.
    pub const DATE_LEN: usize = 16;
    /// The last tick of 9999-12-31, the latest valid date.
    pub const MAX_TICK: u64 = 315_537_897_600 * 1_000_000 - 1;
}

/// A broken-down calendar date and time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Date {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
    pub microsecond: u32,
}
const fn leap(year: u64) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}
const fn month_days(year: u64, month: u64) -> u64 {
    match month {
        2 if leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}
/// Days from 0001-01-01 to the first day of `year`. O(1).
const fn days_before_year(year: u64) -> u64 {
    let y = year - 1;
    y * 365 + y / 4 - y / 100 + y / 400
}
impl Date {
    fn decode(bytes: &[u8; rtc::DATE_LEN]) -> Self {
        let half = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        Self {
            year: half(0),
            month: half(2),
            day: half(4),
            hour: half(6),
            minute: half(8),
            second: half(10),
            microsecond: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
        }
    }
    pub(super) fn encode(self) -> [u8; rtc::DATE_LEN] {
        let mut out = [0; rtc::DATE_LEN];
        for (i, v) in [
            self.year,
            self.month,
            self.day,
            self.hour,
            self.minute,
            self.second,
        ]
        .into_iter()
        .enumerate()
        {
            out[2 * i..2 * i + 2].copy_from_slice(&v.to_le_bytes());
        }
        out[12..].copy_from_slice(&self.microsecond.to_le_bytes());
        out
    }
    /// The first invalid field's code, in the order both sources check:
    /// year 1 to 9999, month 1 to 12, day 1 to the month's length (Gregorian
    /// leap years), hour < 24, minute < 60, second < 60, microsecond < 10^6.
    fn invalid(&self) -> Option<u32> {
        let (y, m) = (u64::from(self.year), u64::from(self.month));
        if !(1..=9999).contains(&y) {
            Some(rtc::INVALID_YEAR)
        } else if !(1..=12).contains(&m) {
            Some(rtc::INVALID_MONTH)
        } else if self.day == 0 || u64::from(self.day) > month_days(y, m) {
            Some(rtc::INVALID_DAY)
        } else if self.hour >= 24 {
            Some(rtc::INVALID_HOUR)
        } else if self.minute >= 60 {
            Some(rtc::INVALID_MINUTE)
        } else if self.second >= 60 {
            Some(rtc::INVALID_SECOND)
        } else if self.microsecond >= 1_000_000 {
            Some(rtc::INVALID_MICROSECOND)
        } else {
            None
        }
    }
    /// The tick of a valid date. O(12).
    pub(super) fn tick(&self) -> u64 {
        let y = u64::from(self.year);
        let mut days = days_before_year(y);
        for m in 1..u64::from(self.month) {
            days += month_days(y, m);
        }
        days += u64::from(self.day) - 1;
        let seconds = days * 86_400
            + u64::from(self.hour) * 3600
            + u64::from(self.minute) * 60
            + u64::from(self.second);
        seconds * 1_000_000 + u64::from(self.microsecond)
    }
    /// The date of a tick at most [`rtc::MAX_TICK`]. O(log 10^4 + 12).
    pub(super) fn of_tick(tick: u64) -> Self {
        let (seconds, microsecond) = (tick / 1_000_000, (tick % 1_000_000) as u32);
        let (days, rest) = (seconds / 86_400, seconds % 86_400);
        // The largest year whose first day is not after `days`.
        let (mut low, mut high) = (1u64, 10_000u64);
        while high - low > 1 {
            let mid = (low + high) / 2;
            if days_before_year(mid) <= days {
                low = mid;
            } else {
                high = mid;
            }
        }
        let mut day = days - days_before_year(low);
        let mut month = 1;
        while day >= month_days(low, month) {
            day -= month_days(low, month);
            month += 1;
        }
        Self {
            year: low as u16,
            month: month as u16,
            day: day as u16 + 1,
            hour: (rest / 3600) as u16,
            minute: (rest / 60 % 60) as u16,
            second: (rest % 60) as u16,
            microsecond,
        }
    }
}

/// The current wall-clock tick, from the session's explicit wall clock. A
/// clock whose wall time was never set stops the session.
fn now(clock: &GuestClock) -> Result<u64, Error> {
    let ns = clock.read(Domain::Wall).map_err(|error| match error {
        ClockError::NotStarted => Error::UnsupportedProfile,
        _ => Error::Host,
    })?;
    // A u64 of nanoseconds ends in year 2554, so the year-9999 bound is
    // defensive: no wall time reaches it.
    (ns / 1000)
        .checked_add(rtc::UNIX_EPOCH_TICK)
        .filter(|&t| t <= rtc::MAX_TICK)
        .ok_or(Error::UnsupportedProfile)
}

/// Answers one random or real-time clock call with its raw 32-bit console
/// result. Only paths on which the public sources agree are answered; every
/// other path stops the session with [`Error::UnsupportedProfile`]. Each
/// call is O(1) apart from the date arithmetic above and makes at most one
/// guest read of 16 bytes and one guest write of at most 64 bytes.
pub(super) fn console<P: MemoryPort>(
    access: &mut ServiceAccess<'_, P>,
    service: Service,
    args: &Args,
    clock: &GuestClock,
    entropy: Option<&mut (dyn Entropy + 'static)>,
) -> Result<u32, Error> {
    let arg = |i| int(args, i).map(|v| v as u64);
    use Service::*;
    match service {
        RandomBytes => {
            let (buf, size) = (arg(0)?, arg(1)?);
            // A null buffer and an oversized request have conflicting codes.
            if buf == 0 || size > random::MAX_SIZE {
                return Err(Error::UnsupportedProfile);
            }
            let entropy = entropy.ok_or(Error::UnsupportedProfile)?;
            let mut bytes = [0; random::MAX_SIZE as usize];
            let bytes = &mut bytes[..size as usize];
            if !bytes.is_empty() {
                if !entropy.fill(bytes) {
                    return Err(Error::Host);
                }
                access.write(GuestVa(buf), bytes)?;
            }
            Ok(0)
        }
        RtcCurrentTick => {
            let out = arg(0)?;
            // Sources disagree on the null-pointer code.
            if out == 0 {
                return Err(Error::UnsupportedProfile);
            }
            access.write(GuestVa(out), &now(clock)?.to_le_bytes())?;
            Ok(0)
        }
        RtcCurrentClock => {
            let (out, zone) = (arg(0)?, int(args, 1)?);
            if out == 0 {
                return Err(Error::UnsupportedProfile);
            }
            let tick = i128::from(now(clock)?) + i128::from(zone) * 60_000_000;
            // Outside the representable dates the sources fail silently.
            let tick = u64::try_from(tick)
                .ok()
                .filter(|&t| t <= rtc::MAX_TICK)
                .ok_or(Error::UnsupportedProfile)?;
            access.write(GuestVa(out), &Date::of_tick(tick).encode())?;
            Ok(0)
        }
        RtcDateToUnix => {
            let (date, out) = (arg(0)?, arg(1)?);
            if date == 0 || out == 0 {
                return Ok(rtc::INVALID_POINTER);
            }
            let mut bytes = [0; rtc::DATE_LEN];
            access.read(GuestVa(date), &mut bytes)?;
            let date = Date::decode(&bytes);
            if let Some(code) = date.invalid() {
                return Ok(code);
            }
            // Dates before 1970 have conflicting results.
            let seconds = date
                .tick()
                .checked_sub(rtc::UNIX_EPOCH_TICK)
                .ok_or(Error::UnsupportedProfile)?
                / 1_000_000;
            access.write(GuestVa(out), &seconds.to_le_bytes())?;
            Ok(0)
        }
        RtcUnixToDate => {
            let (date, seconds) = (arg(0)?, int(args, 1)?);
            // A null date, a negative time and times that need the 32-bit
            // masking of older SDK versions have unverified answers.
            if date == 0 || !(0..1 << 32).contains(&seconds) {
                return Err(Error::UnsupportedProfile);
            }
            let tick = seconds as u64 * 1_000_000 + rtc::UNIX_EPOCH_TICK;
            access.write(GuestVa(date), &Date::of_tick(tick).encode())?;
            Ok(0)
        }
        _ => Err(Error::Host),
    }
}

#[cfg(test)]
#[path = "support_tests.rs"]
mod tests;
