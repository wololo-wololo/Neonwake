//! The context audio library's admitted call sequence (#137).
//!
//! One context, one user and one port are created, in that order, with
//! exactly the argument values and records the private requirement matrix
//! records. Any other value or order stops the session, so nothing
//! unestablished is admitted. The port is a port of the shared
//! [`Ports`](super::audio_out::Ports) table, and a push plays one granule of
//! silence on it through `Ports::output`, so its pacing comes from the same
//! device-driven completion as every other output. See
//! docs/AUDIO_OUTPUT.md, "Context library".
use super::audio_out::{Format, RATE, Sample};
use crate::Error;

/// Frames per granule: the fifth word of the context parameter record.
/// The mapping is inferred from the admitted values, not decoded.
pub const GRAIN: u32 = 256;
/// Interleaved channels: the port parameter record's fourth word (its
/// third is the rate). Inferred from the admitted values, not decoded.
pub const CHANNELS: u32 = 2;
/// Bytes in the context parameter record that reset, query and create
/// admit.
pub const PARAM_LEN: u32 = 0x18;
/// The context parameter record, exactly as admitted.
const PARAM: [u8; PARAM_LEN as usize] = le([3, 36, 0, 2, GRAIN, 1]);
/// Bytes in one attribute record: a 32-bit id (then 4 bytes of padding), a
/// value address and a value size.
pub const ATTR_LEN: u32 = 0x18;
/// The admitted attribute records: these ids, in this order, each naming
/// one byte holding [`ATTR_VALUE`].
const ATTR_IDS: [u32; 2] = [2, 1];
const ATTR_VALUE: u8 = 1;
/// The bytes one attribute call reads: every admitted record.
pub const ATTRS_LEN: u32 = ATTR_LEN * ATTR_IDS.len() as u32;
/// Bytes in the port parameter record.
pub const PORT_PARAM_LEN: u32 = 0x40;
/// The port parameter record's first four words, exactly as admitted.
const PORT_HEAD: [u8; 16] = le([0, 0x800, RATE, CHANNELS]);
/// Where the port parameter record holds the user handle; the record is
/// zero from `PORT_ZERO` to its end.
const PORT_USER: usize = 0x10;
const PORT_ZERO: usize = 0x18;
/// The only admitted user-create argument.
pub const USER_KIND: i64 = 0xff;
/// The only admitted push argument after the context.
pub const PUSH_ARG: i64 = 1;
/// The memory size the query answers and create then requires. Nothing is
/// stored in it: the host keeps the context's state.
pub const MEMORY: u64 = 0x1000;
/// The opaque handles, one per object kind so that passing one kind where
/// another is expected stops the session. They are 32 bits wide in guest
/// memory: a 4-byte write cannot overwrite a neighbour the guest owns.
pub const CONTEXT: u32 = 1;
pub const USER: u32 = 2;
pub const PORT: u32 = 3;
/// One granule of silence in the port's format (S16 stereo): all zero.
pub static SILENCE: [u8; (GRAIN * CHANNELS * 2) as usize] = [0; (GRAIN * CHANNELS * 2) as usize];

/// The 32-bit little-endian words `w` as `B = 4 * W` bytes.
const fn le<const W: usize, const B: usize>(w: [u32; W]) -> [u8; B] {
    assert!(B == 4 * W);
    let mut out = [0; B];
    let mut i = 0;
    while i < B {
        out[i] = w[i / 4].to_le_bytes()[i % 4];
        i += 1;
    }
    out
}

/// How far the admitted sequence has come. Each call is admitted only at
/// its stage, once, so the order is exactly initialize, reset, query,
/// create, attributes, user, port, then the tick calls (whose order is not
/// enforced: see docs/AUDIO_OUTPUT.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    Fresh,
    Initialized,
    Reset,
    Queried,
    Created,
    Attributed,
    User,
    /// The port exists; the value is its handle in the shared port table.
    Port(u64),
}

/// The context library's state: at most one of each object.
pub(super) struct Context {
    stage: Stage,
}
impl Default for Context {
    fn default() -> Self {
        Self {
            stage: Stage::Fresh,
        }
    }
}
impl Context {
    /// Stops the session unless the sequence is at `stage`. O(1).
    pub(super) fn at(&self, stage: Stage) -> Result<(), Error> {
        require(self.stage == stage)
    }
    /// Moves from `from` to `to`, or stops the session. O(1).
    pub(super) fn step(&mut self, from: Stage, to: Stage) -> Result<(), Error> {
        self.at(from)?;
        self.stage = to;
        Ok(())
    }
    /// The port's handle in the shared table once the port exists and
    /// `context` is the context handle; otherwise the session stops. O(1).
    pub(super) fn port(&self, context: i64) -> Result<u64, Error> {
        match self.stage {
            Stage::Port(port) if context == i64::from(CONTEXT) => Ok(port),
            _ => Err(Error::UnsupportedProfile),
        }
    }
    /// Stops the session unless the port exists. O(1).
    pub(super) fn at_port(&self) -> Result<(), Error> {
        require(matches!(self.stage, Stage::Port(_)))
    }
    /// `handle` for a port-style call, or `None` if it names the context
    /// port, which only the context calls reach. O(1).
    pub(super) fn classic(&self, handle: u64) -> Option<u64> {
        (self.stage != Stage::Port(handle)).then_some(handle)
    }
}

/// `Ok` if `admitted`, else the session stop every unadmitted value gets.
pub(super) fn require(admitted: bool) -> Result<(), Error> {
    admitted.then_some(()).ok_or(Error::UnsupportedProfile)
}
/// Whether a context parameter record is exactly the admitted one. O(1).
pub(super) fn param(record: &[u8]) -> bool {
    record == PARAM
}
/// The value addresses of exactly the admitted attribute records (ids in
/// order, value size 1; the padding is not read), or `None`. O(1).
pub(super) fn attributes(records: &[u8]) -> Option<[u64; 2]> {
    let (records, []) = records.as_chunks::<{ ATTR_LEN as usize }>() else {
        return None;
    };
    let [a, b] = records else { return None };
    let value = |r: &[u8; ATTR_LEN as usize], id: u32| {
        let word = |at: usize| r[at..].first_chunk().map(|w| u64::from_le_bytes(*w));
        let rid = r.first_chunk().map(|w| u32::from_le_bytes(*w));
        if rid == Some(id) && word(16) == Some(1) {
            word(8)
        } else {
            None
        }
    };
    Some([value(a, ATTR_IDS[0])?, value(b, ATTR_IDS[1])?])
}
/// Whether an attribute value byte is the admitted one. O(1).
pub(super) fn attribute_value(byte: u8) -> bool {
    byte == ATTR_VALUE
}
/// Whether a port parameter record is exactly the admitted one, naming
/// the user handle (its 32 bits; the 4 bytes after it are not read). O(1).
pub(super) fn port_param(record: &[u8]) -> bool {
    record.len() == PORT_PARAM_LEN as usize
        && record[..PORT_USER] == PORT_HEAD
        && record[PORT_USER..PORT_USER + 4] == USER.to_le_bytes()
        && record[PORT_ZERO..].iter().all(|&b| b == 0)
}
/// The port's format: S16, [`CHANNELS`], [`GRAIN`] frames at the admitted
/// rate. The sample encoding is not decoded; it does not matter while a
/// push plays only silence, which is all-zero in either admitted encoding,
/// and S16 is the one every host device plays. O(1).
pub(super) fn format() -> Result<Format, Error> {
    Format::new(CHANNELS, Sample::S16, GRAIN, RATE).map_err(|_| Error::Host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_admit_exactly_the_recorded_values() {
        assert!(param(&PARAM));
        for i in 0..PARAM.len() {
            let mut p = PARAM;
            p[i] ^= 1;
            assert!(!param(&p), "byte {i}");
        }
        assert!(!param(&PARAM[1..]));

        let mut head = [0u8; PORT_PARAM_LEN as usize];
        head[..16].copy_from_slice(&PORT_HEAD);
        head[16..20].copy_from_slice(&USER.to_le_bytes());
        assert!(port_param(&head));
        // The 4 bytes after the 32-bit user handle are not read.
        let mut high = head;
        high[20..24].fill(0xee);
        assert!(port_param(&high));
        for i in (0..20).chain(24..head.len()) {
            let mut p = head;
            p[i] ^= 1;
            assert!(!port_param(&p), "byte {i}");
        }
        assert!(!port_param(&head[..0x3f]));
        assert_eq!(format().unwrap().granule_bytes(), SILENCE.len());
    }

    #[test]
    fn attributes_admit_exactly_the_recorded_records() {
        let record = |id: u32, at: u64, size: u64| {
            let mut r = [0xccu8; ATTR_LEN as usize];
            r[..4].copy_from_slice(&id.to_le_bytes());
            r[8..16].copy_from_slice(&at.to_le_bytes());
            r[16..].copy_from_slice(&size.to_le_bytes());
            r
        };
        let both = |a: [u8; 24], b: [u8; 24]| [a, b].concat();
        let good = both(record(2, 0x10, 1), record(1, 0x20, 1));
        assert_eq!(attributes(&good), Some([0x10, 0x20]));
        for bad in [
            both(record(1, 0x10, 1), record(2, 0x20, 1)),
            both(record(2, 0x10, 2), record(1, 0x20, 1)),
            both(record(2, 0x10, 1), record(1, 0x20, 0)),
            both(record(3, 0x10, 1), record(1, 0x20, 1)),
        ] {
            assert_eq!(attributes(&bad), None);
        }
        assert_eq!(attributes(&good[..ATTR_LEN as usize]), None);
        assert!(attribute_value(1) && !attribute_value(0) && !attribute_value(2));
    }

    #[test]
    fn the_sequence_admits_each_stage_once_in_order() {
        let mut c = Context::default();
        assert_eq!(
            c.step(Stage::Initialized, Stage::Created),
            Err(Error::UnsupportedProfile)
        );
        c.step(Stage::Fresh, Stage::Initialized).unwrap();
        assert!(c.step(Stage::Fresh, Stage::Initialized).is_err());
        assert!(c.port(i64::from(CONTEXT)).is_err());
        assert!(c.at_port().is_err());
        assert_eq!(c.classic(7), Some(7));
        c.stage = Stage::Port(7);
        assert_eq!(c.port(i64::from(CONTEXT)), Ok(7));
        assert!(c.at_port().is_ok());
        assert!(c.port(i64::from(USER)).is_err());
        assert_eq!(c.classic(7), None, "the context port is not a classic port");
        assert_eq!(c.classic(8), Some(8));
    }
}
