//! Fixture format version 1. See `docs/REPLAY_FIXTURES.md`.

use std::collections::{BTreeSet, HashMap};

use crate::memory::{Backing, Mapping, Memory};
use crate::{Diagnostic, Reason, named_enum};

pub const FORMAT_VERSION: &str = "1";
pub const MAX_FILE_BYTES: usize = 16 << 20;
const MAX_BACKING_BYTES: usize = 16 << 20;
/// Applied separately to backings, mappings, payloads, steps and expectations.
const MAX_RECORDS: usize = 256;

named_enum! {
    Origin {
        Synthetic => "synthetic",
        LocalCapture => "local-capture",
    }
}

named_enum! {
    /// What a run must support before its result means anything.
    Capability {
        Synthetic => "synthetic",
        GuestCommands => "guest-commands",
        GuestShader => "guest-shader",
        VulkanCompute => "vulkan-compute",
        VulkanRaster => "vulkan-raster",
        VulkanRayQuery => "vulkan-ray-query",
    }
}

named_enum! {
    PayloadKind {
        SyntheticCommands => "synthetic-commands",
        SyntheticShader => "synthetic-shader",
        GuestCommands => "guest-commands",
        GuestShader => "guest-shader",
    }
}

named_enum! {
    /// Gap declared by a local capture. `None` states that there are no gaps.
    Limitation {
        None => "none",
        MissingMemory => "missing-memory",
        MissingExternalWrites => "missing-external-writes",
        MissingShaders => "missing-shaders",
        MissingCommands => "missing-commands",
    }
}

impl PayloadKind {
    fn capability(self) -> Capability {
        match self {
            Self::SyntheticCommands | Self::SyntheticShader => Capability::Synthetic,
            Self::GuestCommands => Capability::GuestCommands,
            Self::GuestShader => Capability::GuestShader,
        }
    }

    fn is_commands(self) -> bool {
        matches!(self, Self::SyntheticCommands | Self::GuestCommands)
    }
}

#[derive(Debug)]
pub struct Payload {
    pub kind: PayloadKind,
    pub bytes: Vec<u8>,
}

#[derive(Debug)]
pub struct Region {
    pub backing: usize,
    pub offset: usize,
    pub bytes: Vec<u8>,
}

#[derive(Debug)]
pub enum Step {
    Write(Region),
    Submit {
        queue: u32,
        payload: usize,
        /// Required work items, declared independently of any decoder.
        work: u32,
    },
}

/// A validated fixture. Backings, payloads and submissions are numbered from
/// zero in declaration order, so each ID is also an index.
#[derive(Debug)]
pub struct Fixture {
    pub(crate) origin: Origin,
    pub(crate) requires: BTreeSet<Capability>,
    pub(crate) limitations: BTreeSet<Limitation>,
    pub(crate) memory: Memory,
    pub(crate) payloads: Vec<Payload>,
    pub(crate) steps: Vec<Step>,
    pub(crate) expectations: Vec<Region>,
}

/// Most fields in any record: `map` in fixtures and `frames` in matrix results.
const MAX_FIELDS: usize = 5;

/// The `key=value` fields of one record; each must be used exactly once.
pub(crate) struct Fields<'a>(HashMap<&'a str, &'a str>);

impl<'a> Fields<'a> {
    pub(crate) fn parse(tokens: impl Iterator<Item = &'a str>) -> Result<Self, Reason> {
        let mut fields = HashMap::new();
        for token in tokens {
            let (key, value) = token.split_once('=').ok_or(Reason::MalformedFixture)?;
            if fields.insert(key, value).is_some() || fields.len() > MAX_FIELDS {
                return Err(Reason::MalformedFixture);
            }
        }
        Ok(Self(fields))
    }

    pub(crate) fn text(&mut self, key: &str) -> Result<&'a str, Reason> {
        self.0.remove(key).ok_or(Reason::MalformedFixture)
    }

    /// Fails if any field was not used.
    pub(crate) fn finish(self) -> Result<(), Reason> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Reason::MalformedFixture)
        }
    }

    pub(crate) fn number<T: TryFrom<u64>>(&mut self, key: &str) -> Result<T, Reason> {
        let text = self.text(key)?;
        let (digits, radix) = match text.strip_prefix("0x") {
            Some(hex) => (hex, 16),
            None => (text, 10),
        };
        // `from_str_radix` would also accept a leading plus sign.
        if digits.starts_with('+') {
            return Err(Reason::MalformedFixture);
        }
        u64::from_str_radix(digits, radix)
            .ok()
            .and_then(|value| T::try_from(value).ok())
            .ok_or(Reason::MalformedFixture)
    }

    fn hex(&mut self) -> Result<Vec<u8>, Reason> {
        let text = self.text("hex")?.as_bytes();
        if text.is_empty() || !text.len().is_multiple_of(2) {
            return Err(Reason::MalformedFixture);
        }
        let digit = |byte: u8| {
            char::from(byte)
                .to_digit(16)
                .ok_or(Reason::MalformedFixture)
        };
        text.as_chunks()
            .0
            .iter()
            .map(|&[high, low]| Ok((digit(high)? << 4 | digit(low)?) as u8))
            .collect()
    }

    fn region(&mut self, memory: &Memory) -> Result<Region, Reason> {
        let region = Region {
            backing: self.number("backing")?,
            offset: self.number("offset")?,
            bytes: self.hex()?,
        };
        memory.span(region.backing, region.offset, region.bytes.len())?;
        Ok(region)
    }
}

fn check_count(count: usize) -> Result<(), Reason> {
    if count < MAX_RECORDS {
        Ok(())
    } else {
        Err(Reason::LimitExceeded)
    }
}

fn push<T>(list: &mut Vec<T>, item: T) -> Result<(), Reason> {
    check_count(list.len())?;
    list.push(item);
    Ok(())
}

/// Adds a named flag, rejecting unknown names and repeats.
fn declare<T: Copy + Ord>(set: &mut BTreeSet<T>, flag: Option<T>) -> Result<(), Reason> {
    match flag {
        Some(flag) if set.insert(flag) => Ok(()),
        _ => Err(Reason::MalformedFixture),
    }
}

/// Numbered lines that are not blank or comments.
pub(crate) fn records(text: &str) -> impl Iterator<Item = (usize, &str)> {
    (1..)
        .zip(text.lines().map(str::trim))
        .filter(|(_, line)| !line.is_empty() && !line.starts_with('#'))
}

impl Fixture {
    pub fn parse(input: &[u8]) -> Result<Self, Diagnostic> {
        if input.len() > MAX_FILE_BYTES {
            return Err(Reason::LimitExceeded.into());
        }
        let text = std::str::from_utf8(input).map_err(|_| Reason::MalformedFixture)?;
        let mut lines = records(text);
        let at = |line, reason: Reason| Diagnostic {
            line: Some(line),
            ..reason.into()
        };

        let (number, header) = lines.next().ok_or(Reason::TruncatedFixture)?;
        let mut fixture = Self::from_header(header).map_err(|reason| at(number, reason))?;
        let mut backing_bytes = 0;
        while let Some((number, line)) = lines.next() {
            if line != "end" {
                fixture
                    .record(line, &mut backing_bytes)
                    .map_err(|reason| at(number, reason))?;
                continue;
            }
            if let Some((extra, _)) = lines.next() {
                return Err(at(extra, Reason::MalformedFixture));
            }
            fixture.validate().map_err(|reason| at(number, reason))?;
            return Ok(fixture);
        }
        Err(Reason::TruncatedFixture.into())
    }

    fn from_header(header: &str) -> Result<Self, Reason> {
        let tokens: Vec<_> = header.split_ascii_whitespace().collect();
        let origin = match tokens[..] {
            ["neonwake-fixture", FORMAT_VERSION, origin] => Origin::parse(origin),
            ["neonwake-fixture", _, _] => return Err(Reason::UnsupportedVersion),
            _ => None,
        };
        Ok(Self {
            origin: origin.ok_or(Reason::MalformedFixture)?,
            requires: BTreeSet::new(),
            limitations: BTreeSet::new(),
            memory: Memory::default(),
            payloads: Vec::new(),
            steps: Vec::new(),
            expectations: Vec::new(),
        })
    }

    /// Records may refer only to backings and payloads declared before them.
    fn record(&mut self, line: &str, backing_bytes: &mut usize) -> Result<(), Reason> {
        let (record, rest) = line.split_once(' ').ok_or(Reason::MalformedFixture)?;
        match record {
            "requires" => return declare(&mut self.requires, Capability::parse(rest)),
            "limitation" => return declare(&mut self.limitations, Limitation::parse(rest)),
            _ => {}
        }
        let mut fields = Fields::parse(rest.split_ascii_whitespace())?;
        match record {
            "backing" => {
                let bytes = self.backing(&mut fields, MAX_BACKING_BYTES - *backing_bytes)?;
                *backing_bytes += bytes.len();
                let generation = 1;
                push(&mut self.memory.backings, Backing { bytes, generation })?;
            }
            "map" => {
                check_count(self.memory.mapping_count())?;
                let va = fields.number("va")?;
                let mapping = Mapping {
                    size: fields.number("size")?,
                    backing: fields.number("backing")?,
                    offset: fields.number("offset")?,
                    writable: match fields.text("access")? {
                        "r" => false,
                        "rw" => true,
                        _ => return Err(Reason::MalformedFixture),
                    },
                };
                self.memory.map(va, mapping)?;
            }
            "payload" => {
                let kind =
                    PayloadKind::parse(fields.text("kind")?).ok_or(Reason::MalformedFixture)?;
                if !self.requires.contains(&kind.capability()) {
                    return Err(Reason::UndeclaredCapability);
                }
                let bytes = fields.hex()?;
                push(&mut self.payloads, Payload { kind, bytes })?;
            }
            "write" => push(&mut self.steps, Step::Write(fields.region(&self.memory)?))?,
            "submit" => {
                let (queue, payload) = (fields.number("queue")?, fields.number("payload")?);
                let work = fields.number("work")?;
                let target: &Payload =
                    self.payloads.get(payload).ok_or(Reason::UnknownReference)?;
                if !target.kind.is_commands() || work == 0 {
                    return Err(Reason::MalformedFixture);
                }
                let step = Step::Submit {
                    queue,
                    payload,
                    work,
                };
                push(&mut self.steps, step)?;
            }
            "expect" => push(&mut self.expectations, fields.region(&self.memory)?)?,
            _ => return Err(Reason::MalformedFixture),
        }
        fields.finish()
    }

    /// Reads explicit initial bytes; the size limit is checked before allocating.
    fn backing(&self, fields: &mut Fields, available: usize) -> Result<Vec<u8>, Reason> {
        let bytes = if fields.0.contains_key("hex") {
            fields.hex()?
        } else {
            let (size, fill) = (fields.number("size")?, fields.number("fill")?);
            if size > available {
                return Err(Reason::LimitExceeded);
            }
            vec![fill; size]
        };
        match bytes.len() {
            0 => Err(Reason::RangeOutOfBounds),
            len if len > available => Err(Reason::LimitExceeded),
            _ => Ok(bytes),
        }
    }

    fn validate(&self) -> Result<(), Reason> {
        // A capture states its gaps or `none`; a synthetic fixture has neither.
        let limitations_valid = match self.origin {
            Origin::Synthetic => self.limitations.is_empty(),
            Origin::LocalCapture if self.limitations.contains(&Limitation::None) => {
                self.limitations.len() == 1
            }
            Origin::LocalCapture => !self.limitations.is_empty(),
        };
        if !limitations_valid {
            return Err(Reason::MalformedFixture);
        }
        let has_work = self
            .steps
            .iter()
            .any(|step| matches!(step, Step::Submit { .. }));
        if !has_work || self.expectations.is_empty() {
            return Err(Reason::MissingOracle);
        }
        Ok(())
    }

    pub(crate) fn has_gaps(&self) -> bool {
        self.limitations.iter().any(|&gap| gap != Limitation::None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "neonwake-fixture 1 synthetic
requires synthetic
backing size=4 fill=0
map va=0x1000 size=4 backing=0 offset=0 access=rw
payload kind=synthetic-commands hex=00
submit queue=0 payload=0 work=1
expect backing=0 offset=0 hex=00000000
end
";

    fn reason(text: &str) -> Reason {
        Fixture::parse(text.as_bytes()).unwrap_err().reason
    }

    #[test]
    fn a_record_stops_at_its_first_extra_field() {
        let fields = ["va=0", "size=1", "backing=0", "offset=0", "access=r"];
        assert_eq!(Fields::parse(fields.into_iter()).unwrap().0.len(), 5);
        let mut tokens = fields.into_iter().chain(["a=1", "b=2"]);
        let result = Fields::parse(tokens.by_ref());
        assert_eq!(result.err(), Some(Reason::MalformedFixture));
        assert_eq!(tokens.next(), Some("b=2"));
    }

    #[test]
    fn accepts_valid_fixture_with_either_line_ending() {
        assert!(Fixture::parse(VALID.as_bytes()).is_ok());
        assert!(Fixture::parse(VALID.replace('\n', "\r\n").as_bytes()).is_ok());
    }

    #[test]
    fn every_missing_line_is_rejected() {
        // A mapping is the only record the parser itself does not require.
        for skipped in (0..VALID.lines().count()).filter(|&line| line != 3) {
            let lines = VALID.lines().enumerate();
            let kept: Vec<_> = lines.filter(|(i, _)| *i != skipped).collect();
            let text: String = kept.iter().map(|(_, line)| format!("{line}\n")).collect();
            assert!(Fixture::parse(text.as_bytes()).is_err(), "line {skipped}");
        }
    }

    #[test]
    fn malformed_fixtures_have_stable_reasons() {
        use Reason::*;
        let cases = [
            ("fixture 1", "fixture 2", UnsupportedVersion),
            ("1 synthetic", "1 other", MalformedFixture),
            ("end\n", "", TruncatedFixture),
            ("end\n", "end\nend\n", MalformedFixture),
            ("requires synthetic", "requires magic", MalformedFixture),
            (
                "requires synthetic",
                "requires vulkan-compute",
                UndeclaredCapability,
            ),
            ("size=4 fill", "size=0 fill", RangeOutOfBounds),
            ("size=4 fill", "size=0xffffffff fill", LimitExceeded),
            ("fill=0", "fill=256", MalformedFixture),
            ("fill=0", "fill=+0", MalformedFixture),
            ("fill=0", "fill=0 fill=0", MalformedFixture),
            ("fill=0", "fill=0 extra=0", MalformedFixture),
            ("va=0x1000", "va=0xffffffffffffffff", RangeOutOfBounds),
            ("access=rw", "access=x", MalformedFixture),
            ("hex=00\n", "hex=0\n", MalformedFixture),
            ("hex=00\n", "hex=zz\n", MalformedFixture),
            ("payload=0", "payload=1", UnknownReference),
            ("work=1", "work=0", MalformedFixture),
            ("expect backing=0", "expect backing=1", UnknownReference),
            ("offset=0 hex", "offset=1 hex", RangeOutOfBounds),
            ("end\n", "limitation none\nend\n", MalformedFixture),
        ];
        for (from, to, expected) in cases {
            assert!(VALID.contains(from), "{from}");
            assert_eq!(reason(&VALID.replacen(from, to, 1)), expected, "{to}");
        }
    }

    #[test]
    fn reports_the_failing_line() {
        let error = Fixture::parse(VALID.replace("access=rw", "access=x").as_bytes());
        assert_eq!(error.unwrap_err().line, Some(4));
    }

    #[test]
    fn captures_must_state_their_limitations() {
        let capture = |limitations: &str| {
            let text = VALID.replace("1 synthetic", "1 local-capture");
            Fixture::parse(
                text.replace("end\n", &format!("{limitations}end\n"))
                    .as_bytes(),
            )
        };
        assert!(capture("").is_err());
        assert!(capture("limitation none\nlimitation missing-memory\n").is_err());
        assert!(!capture("limitation none\n").unwrap().has_gaps());
        assert!(capture("limitation missing-memory\n").unwrap().has_gaps());
    }

    #[test]
    fn limits_records_and_total_backing_size() {
        let line = "expect backing=0 offset=0 hex=00000000\n";
        let records = VALID.replace(line, &line.repeat(MAX_RECORDS + 1));
        assert_eq!(reason(&records), Reason::LimitExceeded);

        let full = format!("backing size={MAX_BACKING_BYTES} fill=0\nbacking hex=00\n");
        let backings = VALID.replace("backing size=4 fill=0\n", &full);
        assert_eq!(reason(&backings), Reason::LimitExceeded);
    }
}
