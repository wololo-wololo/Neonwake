//! The context audio library's admitted call sequence (#137).
//!
//! One context, one user and one port are created, in that order, with
//! exactly the argument values and records the private requirement matrix
//! records. Any other value or order stops the session, so nothing
//! unestablished is admitted. The port is a port of the shared
//! [`Ports`](super::audio_out::Ports) table. A push plays one granule on it
//! through `Ports::output`: the PCM buffer the port attribute call last
//! named, read at push time, or silence before any was named. Its pacing
//! comes from the same device-driven completion as every other output. See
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
/// The recorded length of the PCM buffer the port attribute call names:
/// one granule per push. With [`GRAIN`] frames of [`CHANNELS`] channels it
/// leaves 2 bytes per sample, which is why the port's encoding is S16
/// (inferred, not decoded; see [`format`]).
pub const BUFFER_LEN: usize = 0x400;
/// One granule of silence in the port's format: all zero.
pub static SILENCE: [u8; BUFFER_LEN] = [0; BUFFER_LEN];
/// The port attribute entry naming the PCM buffer: its id, and its value
/// size (the value is a 64-bit guest address of the buffer).
const BUFFER_ID: u32 = 0;
const BUFFER_SIZE: u64 = 8;
/// The two optional port attribute entries, in their recorded order: each
/// value is a 32-bit word whose meaning is not decoded.
const WORD_IDS: [u32; 2] = [8, 4];
const WORD_SIZE: u64 = 4;
/// The most port attribute entries one call admits: the buffer entry, then
/// both word entries. The only other admitted count is 1 (the buffer
/// entry alone).
pub const PORT_ATTRS_MAX: u32 = 1 + WORD_IDS.len() as u32;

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

/// The context library's state: at most one of each object, and the
/// context port's attributes.
pub(super) struct Context {
    stage: Stage,
    /// The guest address of the port's PCM buffer (checked readable for
    /// [`BUFFER_LEN`] bytes when set), which a push reads; `None` until
    /// the first port attribute call, so a push plays silence.
    buffer: Option<u64>,
    /// The last values of the word attributes, in [`WORD_IDS`] order.
    /// Stored as given and never interpreted: their meaning is not decoded.
    words: Option<[u32; 2]>,
}
impl Default for Context {
    fn default() -> Self {
        Self {
            stage: Stage::Fresh,
            buffer: None,
            words: None,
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
    /// Stores one admitted port attribute call: the PCM buffer address
    /// replaces the last one, and the word values (when the call carries
    /// them) replace theirs; words a call does not carry keep their last
    /// values. Stops the session unless the port exists. O(1).
    pub(super) fn set_port(&mut self, buffer: u64, words: Option<[u32; 2]>) -> Result<(), Error> {
        self.at_port()?;
        self.buffer = Some(buffer);
        self.words = words.or(self.words);
        Ok(())
    }
    /// The PCM buffer address a push reads, if one was set. O(1).
    pub(super) fn buffer(&self) -> Option<u64> {
        self.buffer
    }
    /// The stored word attribute values, in [`WORD_IDS`] order. O(1).
    #[cfg(test)]
    pub(super) fn words(&self) -> Option<[u32; 2]> {
        self.words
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
    Some([entry(a, ATTR_IDS[0], 1)?, entry(b, ATTR_IDS[1], 1)?])
}
/// The value address of one attribute record if its id is `id` and its
/// value size is `size` (the padding after the id is not read), or `None`.
/// The context and port attribute calls share this record layout. O(1).
fn entry(r: &[u8; ATTR_LEN as usize], id: u32, size: u64) -> Option<u64> {
    let word = |at: usize| r[at..].first_chunk().map(|w| u64::from_le_bytes(*w));
    let rid = r.first_chunk().map(|w| u32::from_le_bytes(*w));
    if rid == Some(id) && word(16) == Some(size) {
        word(8)
    } else {
        None
    }
}
/// The value addresses of exactly an admitted port attribute list: the
/// buffer entry alone, or the buffer entry then the word entries in their
/// recorded order. Returns the address of the 64-bit buffer address, and
/// those of the two 32-bit words if present; any other list is `None`.
/// O(1).
pub(super) fn port_attributes(records: &[u8]) -> Option<(u64, Option<[u64; 2]>)> {
    let (records, []) = records.as_chunks::<{ ATTR_LEN as usize }>() else {
        return None;
    };
    match records {
        [b] => Some((entry(b, BUFFER_ID, BUFFER_SIZE)?, None)),
        [b, x, y] => Some((
            entry(b, BUFFER_ID, BUFFER_SIZE)?,
            Some([
                entry(x, WORD_IDS[0], WORD_SIZE)?,
                entry(y, WORD_IDS[1], WORD_SIZE)?,
            ]),
        )),
        _ => None,
    }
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
/// rate. The sample encoding is inferred, not decoded: the recorded PCM
/// buffer is [`BUFFER_LEN`] bytes, 4 bytes per frame of [`GRAIN`] frames,
/// and with [`CHANNELS`] channels that is 16 bits per sample. O(1).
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
    fn port_attributes_admit_exactly_the_recorded_entries() {
        let record = |id: u32, at: u64, size: u64| {
            let mut r = [0xccu8; ATTR_LEN as usize];
            r[..4].copy_from_slice(&id.to_le_bytes());
            r[8..16].copy_from_slice(&at.to_le_bytes());
            r[16..].copy_from_slice(&size.to_le_bytes());
            r
        };
        let buffer = record(0, 0x10, 8);
        let three = [buffer, record(8, 0x20, 4), record(4, 0x30, 4)].concat();
        assert_eq!(port_attributes(&buffer), Some((0x10, None)));
        assert_eq!(port_attributes(&three), Some((0x10, Some([0x20, 0x30]))));
        for bad in [
            // No entries, two entries, four entries, a partial entry.
            vec![],
            three[..2 * ATTR_LEN as usize].to_vec(),
            [&three[..], &buffer[..]].concat(),
            three[..ATTR_LEN as usize + 1].to_vec(),
            // Another id or size on the buffer entry.
            record(1, 0x10, 8).to_vec(),
            record(0, 0x10, 4).to_vec(),
            // The word entries swapped, or a word entry first.
            [buffer, record(4, 0x20, 4), record(8, 0x30, 4)].concat(),
            [record(8, 0x20, 4), buffer, record(4, 0x30, 4)].concat(),
            // One word id twice.
            [buffer, record(8, 0x20, 4), record(8, 0x30, 4)].concat(),
            [buffer, record(4, 0x20, 4), record(4, 0x30, 4)].concat(),
            // A word entry of another size.
            [buffer, record(8, 0x20, 8), record(4, 0x30, 4)].concat(),
        ] {
            assert_eq!(port_attributes(&bad), None, "{bad:x?}");
        }
        // Every byte but the padding after each id is compared or used.
        for i in (0..three.len()).filter(|i| !(4..8).contains(&(i % 0x18))) {
            let mut p = three.clone();
            p[i] ^= 1;
            assert_ne!(port_attributes(&p), port_attributes(&three), "byte {i}");
        }
        let mut padded = three.clone();
        padded[5] = 0;
        padded[0x18 + 6] = 0;
        assert_eq!(port_attributes(&padded), port_attributes(&three));
    }

    #[test]
    fn port_attributes_replace_the_buffer_and_keep_absent_words() {
        let mut c = Context::default();
        assert_eq!(c.set_port(0x10, None), Err(Error::UnsupportedProfile));
        assert_eq!(c.buffer(), None, "a refused call stores nothing");
        c.stage = Stage::Port(7);
        c.set_port(0x10, Some([1, 2])).unwrap();
        assert_eq!((c.buffer(), c.words()), (Some(0x10), Some([1, 2])));
        c.set_port(0x20, None).unwrap();
        assert_eq!((c.buffer(), c.words()), (Some(0x20), Some([1, 2])));
        c.set_port(0x30, Some([3, 4])).unwrap();
        assert_eq!((c.buffer(), c.words()), (Some(0x30), Some([3, 4])));
    }

    /// The recorded buffer length is exactly one granule of the port's
    /// format, which is only true with 16-bit samples: the S16 inference.
    #[test]
    fn the_recorded_buffer_is_one_s16_stereo_granule() {
        let format = format().unwrap();
        assert_eq!((format.sample(), format.channels()), (Sample::S16, 2));
        assert_eq!(format.granule_bytes(), BUFFER_LEN);
        let samples = (format.granule() * format.channels()) as usize;
        assert_eq!(BUFFER_LEN / samples, 2, "2 bytes per sample");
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
