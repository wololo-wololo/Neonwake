//! Sanitized playability matrix for the gates in `docs/PLAYABILITY.md`. See
//! `docs/PLAYABILITY_MATRIX.md`. Frame and latency gates are computed here from
//! raw samples; the other gates are declared. Anything missing is untested.

use std::collections::BTreeMap;

use crate::fixture::{Fields, records};
use crate::json::{list, optional, quote};
use crate::{Reason, Verdict, named_enum};

pub const RESULTS_VERSION: &str = "1";
pub const MAX_RESULTS_BYTES: usize = 64 << 20;
const MAX_SCENARIOS: usize = 64;
/// Applied to frame segments and latency series together.
const MAX_SERIES: usize = 4096;
/// Applied to all samples together, so memory stays bounded.
const MAX_SAMPLES: usize = 16 << 20;
const MAX_ID_BYTES: usize = 32;
const MAX_VALUE_BYTES: usize = 64;

// Thresholds from `docs/PLAYABILITY.md`, in microseconds.
const MIN_FPS: u64 = 30;
const MAX_P95_FRAME_US: u32 = 40_000;
const MAX_P99_FRAME_US: u32 = 66_700;
const MAX_FRAME_US: u32 = 250_000;
const MAX_P95_LATENCY_US: u32 = 150_000;
const MIN_LATENCY_SAMPLES: usize = 100;

named_enum! {
    Gate {
        Startup => "startup",
        Progression => "progression",
        SaveResume => "save-resume",
        Streaming => "streaming",
        Fidelity => "fidelity",
        FrameDelivery => "frame-delivery",
        ColdWarm => "cold-warm",
        Responsiveness => "responsiveness",
        Endurance => "endurance",
        Memory => "memory",
    }
}

impl Gate {
    const ALL: [Self; 10] = [
        Self::Startup,
        Self::Progression,
        Self::SaveResume,
        Self::Streaming,
        Self::Fidelity,
        Self::FrameDelivery,
        Self::ColdWarm,
        Self::Responsiveness,
        Self::Endurance,
        Self::Memory,
    ];

    /// Measured gates are computed from samples and can't be declared.
    fn is_measured(self) -> bool {
        matches!(
            self,
            Self::FrameDelivery | Self::ColdWarm | Self::Responsiveness
        )
    }
}

named_enum! {
    Status {
        Pass => "pass",
        Fail => "fail",
        Untested => "untested",
    }
}

named_enum! {
    Cache {
        Cold => "cold",
        Warm => "warm",
    }
}

named_enum! {
    /// The driver's own shader cache, reported separately from Neonwake's.
    DriverCache {
        Cold => "cold",
        Warm => "warm",
        Unknown => "unknown",
    }
}

named_enum! {
    /// Profile fields required by `docs/PLAYABILITY.md`.
    ProfileKey {
        Commit => "commit",
        Os => "os",
        Cpu => "cpu",
        Gpu => "gpu",
        Driver => "driver",
        Ram => "ram",
        Vram => "vram",
        Resolution => "resolution",
        Settings => "settings",
        FeatureProfile => "feature-profile",
    }
}

impl ProfileKey {
    const ALL: [Self; 10] = [
        Self::Commit,
        Self::Os,
        Self::Cpu,
        Self::Gpu,
        Self::Driver,
        Self::Ram,
        Self::Vram,
        Self::Resolution,
        Self::Settings,
        Self::FeatureProfile,
    ];
}

/// Nearest-rank percentiles and other statistics of one series, in O(n).
#[derive(Debug, Eq, PartialEq)]
struct Stats {
    samples: usize,
    duration_us: u64,
    p50: u32,
    p95: u32,
    p99: u32,
    worst: u32,
    /// Samples over the p99 frame limit and over the worst-interval limit.
    over_p99_limit: usize,
    over_worst_limit: usize,
}

impl Stats {
    fn new(mut samples: Vec<u32>) -> Self {
        let mut rank = |percent: usize| {
            let index = (percent * samples.len()).div_ceil(100) - 1;
            *samples.select_nth_unstable(index).1
        };
        let (p50, p95, p99) = (rank(50), rank(95), rank(99));
        let over = |limit| samples.iter().filter(|&&us| us > limit).count();
        Self {
            samples: samples.len(),
            duration_us: samples.iter().map(|&us| u64::from(us)).sum(),
            p50,
            p95,
            p99,
            worst: samples.iter().copied().max().unwrap_or(0),
            over_p99_limit: over(MAX_P99_FRAME_US),
            over_worst_limit: over(MAX_FRAME_US),
        }
    }
}

#[derive(Debug)]
struct Frames {
    cache: Cache,
    driver_cache: DriverCache,
    method: String,
    stats: Stats,
}

impl Frames {
    fn status(&self) -> Status {
        let Stats {
            samples,
            duration_us,
            p95,
            p99,
            worst,
            ..
        } = self.stats;
        // Average FPS >= 30 means total <= samples / 30 seconds, kept exact.
        let fast_enough = MIN_FPS * duration_us <= samples as u64 * 1_000_000;
        let pass = fast_enough
            && p95 <= MAX_P95_FRAME_US
            && p99 <= MAX_P99_FRAME_US
            && worst <= MAX_FRAME_US;
        if pass { Status::Pass } else { Status::Fail }
    }
}

#[derive(Debug)]
struct Latency {
    method: String,
    stats: Stats,
}

impl Latency {
    fn status(&self) -> Status {
        if self.stats.samples < MIN_LATENCY_SAMPLES {
            Status::Untested
        } else if self.stats.p95 <= MAX_P95_LATENCY_US {
            Status::Pass
        } else {
            Status::Fail
        }
    }
}

#[derive(Debug, Default)]
struct Scenario {
    declared: BTreeMap<Gate, Status>,
    frames: Vec<Frames>,
    latency: BTreeMap<String, Latency>,
}

/// Fail if any status fails, untested if any is untested, otherwise pass.
fn combine(statuses: impl IntoIterator<Item = Status>) -> Status {
    let mut combined = Status::Pass;
    for status in statuses {
        match status {
            Status::Fail => return Status::Fail,
            Status::Untested => combined = Status::Untested,
            Status::Pass => {}
        }
    }
    combined
}

impl Scenario {
    fn status(&self, gate: Gate) -> Status {
        let frames = || self.frames.iter().map(Frames::status);
        match gate {
            Gate::FrameDelivery if self.frames.is_empty() => Status::Untested,
            Gate::FrameDelivery => combine(frames()),
            Gate::ColdWarm => {
                let has = |cache| self.frames.iter().any(|f| f.cache == cache);
                let both = has(Cache::Cold) && has(Cache::Warm);
                combine(frames().chain((!both).then_some(Status::Untested)))
            }
            Gate::Responsiveness if self.latency.is_empty() => Status::Untested,
            Gate::Responsiveness => combine(self.latency.values().map(Latency::status)),
            _ => self
                .declared
                .get(&gate)
                .copied()
                .unwrap_or(Status::Untested),
        }
    }
}

/// Neutral identifiers only: lowercase letters, digits and hyphens.
fn id(text: &str) -> Result<String, Reason> {
    let valid = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-';
    if text.is_empty() || text.len() > MAX_ID_BYTES || !text.bytes().all(valid) {
        return Err(Reason::MalformedFixture);
    }
    Ok(text.to_owned())
}

/// Profile values: letters, digits and `.`, `_`, `+` or `-`.
fn value(text: &str) -> Result<String, Reason> {
    let valid = |c: u8| c.is_ascii_alphanumeric() || b"._+-".contains(&c);
    if text.is_empty() || text.len() > MAX_VALUE_BYTES || !text.bytes().all(valid) {
        return Err(Reason::MalformedFixture);
    }
    Ok(text.to_owned())
}

/// Comma-separated positive whole microseconds. The budget is checked before
/// each sample is stored, so memory stays within a small multiple of it.
fn samples(text: &str, budget: &mut usize) -> Result<Vec<u32>, Reason> {
    let mut samples = Vec::new();
    for part in text.split(',') {
        *budget = budget.checked_sub(1).ok_or(Reason::LimitExceeded)?;
        match part.parse::<u32>() {
            Ok(us) if us > 0 && part.bytes().all(|c| c.is_ascii_digit()) => samples.push(us),
            _ => return Err(Reason::MalformedFixture),
        }
    }
    Ok(samples)
}

/// A validated results file.
#[derive(Debug, Default)]
pub struct Results {
    profile: BTreeMap<ProfileKey, String>,
    scenarios: BTreeMap<String, Scenario>,
}

impl Results {
    /// Parses results, or returns the failing line and reason.
    pub fn parse(input: &[u8]) -> Result<Self, (Option<usize>, Reason)> {
        if input.len() > MAX_RESULTS_BYTES {
            return Err((None, Reason::LimitExceeded));
        }
        let text = std::str::from_utf8(input).map_err(|_| (None, Reason::MalformedFixture))?;
        let mut lines = records(text);
        match lines.next() {
            Some((_, header)) if header == format!("neonwake-results {RESULTS_VERSION}") => {}
            Some((number, header)) if header.starts_with("neonwake-results ") => {
                return Err((Some(number), Reason::UnsupportedVersion));
            }
            Some((number, _)) => return Err((Some(number), Reason::MalformedFixture)),
            None => return Err((None, Reason::TruncatedFixture)),
        }
        let mut results = Self::default();
        let (mut series, mut budget) = (0, MAX_SAMPLES);
        while let Some((number, line)) = lines.next() {
            if line == "end" {
                return match lines.next() {
                    Some((extra, _)) => Err((Some(extra), Reason::MalformedFixture)),
                    None => Ok(results),
                };
            }
            results
                .record(line, &mut series, &mut budget)
                .map_err(|reason| (Some(number), reason))?;
        }
        Err((None, Reason::TruncatedFixture))
    }

    fn record(&mut self, line: &str, series: &mut usize, budget: &mut usize) -> Result<(), Reason> {
        let (record, rest) = line.split_once(' ').ok_or(Reason::MalformedFixture)?;
        if !matches!(
            record,
            "profile" | "scenario" | "check" | "frames" | "latency"
        ) {
            return Err(Reason::MalformedFixture);
        }
        let mut fields = Fields::parse(rest.split_ascii_whitespace())?;
        if record == "profile" {
            let key = rest.split_once('=').ok_or(Reason::MalformedFixture)?.0;
            let key = ProfileKey::parse(key).ok_or(Reason::MalformedFixture)?;
            let text = value(fields.text(key.name())?)?;
            if key == ProfileKey::Commit
                && (!(7..=40).contains(&text.len()) || !text.bytes().all(|c| c.is_ascii_hexdigit()))
            {
                return Err(Reason::MalformedFixture);
            }
            if self.profile.insert(key, text).is_some() {
                return Err(Reason::MalformedFixture);
            }
            return fields.finish();
        }
        let name = id(fields.text(if record == "scenario" {
            "id"
        } else {
            "scenario"
        })?)?;
        if record == "scenario" {
            if self.scenarios.len() >= MAX_SCENARIOS {
                return Err(Reason::LimitExceeded);
            }
            if self.scenarios.insert(name, Scenario::default()).is_some() {
                return Err(Reason::MalformedFixture);
            }
            return fields.finish();
        }
        let scenario = self
            .scenarios
            .get_mut(&name)
            .ok_or(Reason::UnknownReference)?;
        match record {
            "check" => {
                let gate = Gate::parse(fields.text("gate")?).ok_or(Reason::MalformedFixture)?;
                let status = Status::parse(fields.text("status")?)
                    .filter(|&status| status != Status::Untested)
                    .ok_or(Reason::MalformedFixture)?;
                if gate.is_measured() || scenario.declared.insert(gate, status).is_some() {
                    return Err(Reason::MalformedFixture);
                }
            }
            "frames" | "latency" => {
                *series += 1;
                if *series > MAX_SERIES {
                    return Err(Reason::LimitExceeded);
                }
                let method = id(fields.text("method")?)?;
                if record == "frames" {
                    let cache =
                        Cache::parse(fields.text("cache")?).ok_or(Reason::MalformedFixture)?;
                    let driver_cache = DriverCache::parse(fields.text("driver-cache")?)
                        .ok_or(Reason::MalformedFixture)?;
                    let stats = Stats::new(samples(fields.text("us")?, budget)?);
                    scenario.frames.push(Frames {
                        cache,
                        driver_cache,
                        method,
                        stats,
                    });
                } else {
                    let action = id(fields.text("action")?)?;
                    if scenario.latency.contains_key(&action) {
                        return Err(Reason::MalformedFixture);
                    }
                    let stats = Stats::new(samples(fields.text("us")?, budget)?);
                    scenario.latency.insert(action, Latency { method, stats });
                }
            }
            _ => return Err(Reason::MalformedFixture),
        }
        fields.finish()
    }

    /// Fail if any gate fails. Pass only if every gate of every scenario
    /// passes, the profile is complete, and there is at least one scenario.
    pub fn verdict(&self) -> Verdict {
        let complete = self.profile.len() == ProfileKey::ALL.len() && !self.scenarios.is_empty();
        let cells = self
            .scenarios
            .values()
            .flat_map(|scenario| Gate::ALL.map(|gate| scenario.status(gate)));
        match combine(cells.chain((!complete).then_some(Status::Untested))) {
            Status::Fail => Verdict::Fail,
            Status::Pass => Verdict::Pass,
            Status::Untested => Verdict::Untested,
        }
    }
}

fn stats_json(stats: &Stats) -> String {
    format!(
        r#""samples":{},"duration_us":{},"p50_us":{},"p95_us":{},"p99_us":{},"worst_us":{}"#,
        stats.samples, stats.duration_us, stats.p50, stats.p95, stats.p99, stats.worst
    )
}

fn scenario_json((name, scenario): (&String, &Scenario)) -> String {
    let gates = Gate::ALL.map(|gate| {
        let status = scenario.status(gate).name();
        format!("{}:{}", quote(gate.name()), quote(status))
    });
    let frames = list(&scenario.frames, |frames| {
        format!(
            r#"{{"cache":{},"driver_cache":{},"method":{},{},"over_66700_us":{},"over_250000_us":{},"status":{}}}"#,
            quote(frames.cache.name()),
            quote(frames.driver_cache.name()),
            quote(&frames.method),
            stats_json(&frames.stats),
            frames.stats.over_p99_limit,
            frames.stats.over_worst_limit,
            quote(frames.status().name())
        )
    });
    let latency = list(&scenario.latency, |(action, latency)| {
        format!(
            r#"{{"action":{},"method":{},{},"status":{}}}"#,
            quote(action),
            quote(&latency.method),
            stats_json(&latency.stats),
            quote(latency.status().name())
        )
    });
    format!(
        r#"{{"id":{},"gates":{{{}}},"frames":{frames},"latency":{latency}}}"#,
        quote(name),
        gates.join(",")
    )
}

/// The shareable report and its verdict. Input text other than neutral
/// identifiers and the restricted profile values is never included.
/// Unreadable input is untested, and rejected input fails.
pub fn matrix_json(results: Result<&Results, (Option<usize>, Reason)>) -> (String, Verdict) {
    let verdict = match results {
        Ok(results) => results.verdict(),
        Err((_, Reason::InputUnavailable)) => Verdict::Untested,
        Err(_) => Verdict::Fail,
    };
    let error = |(line, reason): (Option<usize>, Reason)| {
        let reason = match reason {
            Reason::MalformedFixture => "malformed-results",
            Reason::TruncatedFixture => "truncated-results",
            other => other.name(),
        };
        let line = optional(line, |line| line.to_string());
        format!(r#"{{"reason":{},"line":{line}}}"#, quote(reason))
    };
    let (profile, missing, scenarios) = match results {
        Ok(results) => {
            let profile = results
                .profile
                .iter()
                .map(|(key, value)| format!("{}:{}", quote(key.name()), quote(value)));
            let missing = ProfileKey::ALL
                .into_iter()
                .filter(|key| !results.profile.contains_key(key));
            (
                format!("{{{}}}", profile.collect::<Vec<_>>().join(",")),
                list(missing, |key| quote(key.name())),
                list(&results.scenarios, scenario_json),
            )
        }
        Err(_) => ("{}".to_owned(), "null".to_owned(), "[]".to_owned()),
    };
    let fields = [
        ("matrix_version", "1".to_owned()),
        ("results_version", quote(RESULTS_VERSION)),
        ("tool_commit", quote(env!("NW_COMMIT"))),
        ("verdict", quote(verdict.name())),
        ("profile", profile),
        ("profile_missing", missing),
        ("scenarios", scenarios),
        ("error", optional(results.err(), error)),
    ];
    let fields = fields.map(|(key, value)| format!("  \"{key}\": {value}"));
    (format!("{{\n{}\n}}", fields.join(",\n")), verdict)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROFILE: &str = "profile commit=0123abc\nprofile os=windows-11\nprofile cpu=cpu-a\n\
        profile gpu=gpu-a\nprofile driver=1.2.3\nprofile ram=32GiB\nprofile vram=16GiB\n\
        profile resolution=1920x1080\nprofile settings=preset-a\nprofile feature-profile=base\n";

    fn series(value: u32, count: usize) -> String {
        vec![value.to_string(); count].join(",")
    }

    /// One scenario that passes every gate, plus `extra` records.
    fn passing(extra: &str) -> String {
        let declared: String = Gate::ALL
            .into_iter()
            .filter(|gate| !gate.is_measured())
            .map(|gate| format!("check scenario=s1 gate={} status=pass\n", gate.name()))
            .collect();
        format!(
            "neonwake-results 1\n# A comment that must never be echoed.\n{PROFILE}\
             scenario id=s1\n{declared}\
             frames scenario=s1 cache=cold driver-cache=cold method=m1 us={frames}\n\
             frames scenario=s1 cache=warm driver-cache=warm method=m1 us={frames}\n\
             latency scenario=s1 action=a1 method=m2 us={latency}\n{extra}end\n",
            frames = series(16_667, 600),
            latency = series(80_000, 100),
        )
    }

    fn parse(text: &str) -> Result<Results, (Option<usize>, Reason)> {
        Results::parse(text.as_bytes())
    }

    fn verdict(text: &str) -> Verdict {
        parse(text).unwrap().verdict()
    }

    #[test]
    fn nearest_rank_percentiles_match_hand_values() {
        // 1..=20 ms: p50 is rank 10, p95 rank 19 and p99 rank 20.
        let stats = Stats::new((1..=20).rev().map(|ms| ms * 1000).collect());
        let expected = Stats {
            samples: 20,
            duration_us: 210_000,
            p50: 10_000,
            p95: 19_000,
            p99: 20_000,
            worst: 20_000,
            over_p99_limit: 0,
            over_worst_limit: 0,
        };
        assert_eq!(stats, expected);
        assert_eq!(Stats::new(vec![7]).p99, 7);
        // Limits are exclusive: equal values are not counted.
        let stalls = Stats::new(vec![66_700, 66_701, 250_000, 250_001]);
        assert_eq!((stalls.over_p99_limit, stalls.over_worst_limit), (3, 1));
    }

    #[test]
    fn profile_commit_requires_a_revision_identifier() {
        for commit in ["unknown", "-", "012abc", "012345g", &"a".repeat(41)] {
            let input = passing("").replace("commit=0123abc", &format!("commit={commit}"));
            let error = parse(&input).expect_err("invalid revision must not count as evidence");
            assert_eq!(error.1, Reason::MalformedFixture);
            assert_eq!(matrix_json(Err(error)).1, Verdict::Fail);
        }
        for commit in ["0123ABC", &"a".repeat(40)] {
            let input = passing("").replace("commit=0123abc", &format!("commit={commit}"));
            assert_eq!(verdict(&input), Verdict::Pass);
        }
    }

    #[test]
    fn latency_action_requires_one_complete_series_per_scenario() {
        let half = series(80_000, 50);
        let original = format!(
            "latency scenario=s1 action=a1 method=m2 us={}\n",
            series(80_000, 100)
        );
        for method in ["m2", "different-method"] {
            let split = format!(
                "latency scenario=s1 action=a1 method=m2 us={half}\nlatency scenario=s1 action=a1 method={method} us={half}\n"
            );
            let input = passing("").replace(&original, &split);
            assert_eq!(parse(&input).unwrap_err().1, Reason::MalformedFixture);
        }
        let separate =
            format!("scenario id=s2\nlatency scenario=s2 action=a1 method=m2 us={half}\n");
        assert!(parse(&passing(&separate)).is_ok());
        assert_eq!(verdict(&passing("")), Verdict::Pass);
    }

    #[test]
    fn a_complete_passing_run_passes_and_echoes_no_input_text() {
        let results = parse(&passing("")).unwrap();
        assert_eq!(results.verdict(), Verdict::Pass);
        let (json, verdict) = matrix_json(Ok(&results));
        assert_eq!(verdict, Verdict::Pass);
        assert!(json.contains(r#""cold-warm":"pass""#), "{json}");
        assert!(json.contains(r#""driver_cache":"warm""#), "{json}");
        assert!(json.contains(r#""duration_us":10000200"#), "{json}");
        assert!(!json.contains("comment"));
    }

    fn frames(us: &str) -> String {
        format!("frames scenario=s1 cache=warm driver-cache=unknown method=m1 us={us}\n")
    }

    #[test]
    fn frame_thresholds_are_exact() {
        let cases = [
            // 30 FPS exactly passes; one microsecond slower fails.
            (series(33_333, 2) + ",33334", Verdict::Pass),
            (series(33_334, 2) + ",33333", Verdict::Fail),
            // With 100 intervals, p95 is the 95th smallest, so 6 slow ones set
            // it: exactly 40 ms passes and 1 microsecond more fails.
            (series(10_000, 94) + "," + &series(40_000, 6), Verdict::Pass),
            (series(10_000, 94) + "," + &series(40_001, 6), Verdict::Fail),
            // p99 is the 99th smallest, so 2 slow ones set it, not p95.
            (series(10_000, 98) + "," + &series(66_700, 2), Verdict::Pass),
            (series(10_000, 98) + "," + &series(66_701, 2), Verdict::Fail),
            // One interval over 250 ms fails even when everything else passes.
            (series(10_000, 999) + ",250001", Verdict::Fail),
            (series(10_000, 999) + ",250000", Verdict::Pass),
        ];
        for (us, expected) in cases {
            assert_eq!(verdict(&passing(&frames(&us))), expected, "{us:.40}");
        }
    }

    #[test]
    fn latency_needs_enough_samples_and_a_low_p95() {
        let latency = |us: String| format!("latency scenario=s1 action=a2 method=m2 us={us}\n");
        let cases = [
            (series(80_000, 99), Verdict::Untested),
            (
                series(80_000, 94) + "," + &series(150_000, 6),
                Verdict::Pass,
            ),
            (
                series(80_000, 94) + "," + &series(150_001, 6),
                Verdict::Fail,
            ),
        ];
        for (us, expected) in cases {
            assert_eq!(verdict(&passing(&latency(us))), expected);
        }
    }

    #[test]
    fn anything_missing_is_untested_and_failures_win() {
        let full = passing("");
        let without = |line: &str| {
            assert!(full.contains(line), "{line}");
            full.replacen(line, "", 1)
        };
        for missing in [
            "profile vram=16GiB\n",
            "check scenario=s1 gate=memory status=pass\n",
            "latency scenario=s1 action=a1",
        ] {
            let text = if missing.starts_with("latency") {
                let start = full.find(missing).unwrap();
                let end = start + full[start..].find('\n').unwrap() + 1;
                format!("{}{}", &full[..start], &full[end..])
            } else {
                without(missing)
            };
            assert_eq!(verdict(&text), Verdict::Untested, "{missing}");
        }
        // Only one cache state means cold and warm runs are untested.
        let one_cache = full.replacen("cache=cold", "cache=warm", 1);
        let results = parse(&one_cache).unwrap();
        assert_eq!(
            results.scenarios["s1"].status(Gate::ColdWarm),
            Status::Untested
        );
        assert_eq!(
            results.scenarios["s1"].status(Gate::FrameDelivery),
            Status::Pass
        );

        let failing = without("check scenario=s1 gate=memory status=pass\n").replace(
            "gate=progression status=pass",
            "gate=progression status=fail",
        );
        assert_eq!(verdict(&failing), Verdict::Fail);
        assert_eq!(verdict("neonwake-results 1\nend\n"), Verdict::Untested);
        // A complete profile with no scenarios is still untested.
        let empty = format!("neonwake-results 1\n{PROFILE}end\n");
        assert_eq!(verdict(&empty), Verdict::Untested);
    }

    #[test]
    fn malformed_results_are_rejected_with_a_line() {
        let full = passing("");
        let reason = |text: &str| parse(text).unwrap_err();
        let malformed = Reason::MalformedFixture;
        let cases = [
            ("gate=memory", "gate=frame-delivery", malformed),
            // No gate can be waived.
            (
                "gate=memory status=pass",
                "gate=memory status=not-required",
                malformed,
            ),
            // Unknown records are malformed, even with an unknown scenario.
            (
                "check scenario=s1 gate=memory",
                "bogus scenario=s9 gate=memory",
                malformed,
            ),
            ("driver-cache=cold", "driver-cache=hot", malformed),
            ("driver-cache=cold ", "", malformed),
            (
                "gate=memory status=pass",
                "gate=memory status=untested",
                malformed,
            ),
            ("scenario id=s1", "scenario id=S1", malformed),
            ("profile os=windows-11", "profile os=a/b", malformed),
            ("profile os=windows-11", "profile title=x", malformed),
            (
                "profile os=windows-11",
                "profile os=windows-11 extra=1",
                malformed,
            ),
            ("method=m1 us=", "method=m1 us=0,", malformed),
            ("method=m1 us=", "method=m1 us=+", malformed),
            (
                "latency scenario=s1",
                "latency scenario=s2",
                Reason::UnknownReference,
            ),
            (
                "neonwake-results 1",
                "neonwake-results 2",
                Reason::UnsupportedVersion,
            ),
        ];
        for (from, to, expected) in cases {
            let (line, got) = reason(&full.replacen(from, to, 1));
            assert_eq!(got, expected, "{to}");
            assert!(line.is_some(), "{to}");
        }
        assert_eq!(
            reason(&full.replace("end\n", "")).1,
            Reason::TruncatedFixture
        );
        let twice = full.replace("scenario id=s1\n", "scenario id=s1\nscenario id=s1\n");
        assert_eq!(reason(&twice).1, malformed);
        let repeated = full.replace(
            "profile ram=32GiB\n",
            "profile ram=32GiB\nprofile ram=8GiB\n",
        );
        assert_eq!(reason(&repeated).1, malformed);
    }

    #[test]
    fn limits_bound_scenarios_series_and_samples() {
        let scenarios: String = (0..=MAX_SCENARIOS)
            .map(|i| format!("scenario id=s{i}x\n"))
            .collect();
        let text = format!("neonwake-results 1\n{scenarios}end\n");
        assert_eq!(parse(&text).unwrap_err().1, Reason::LimitExceeded);

        let series_lines = frames("1").repeat(MAX_SERIES);
        assert_eq!(
            parse(&passing(&series_lines)).unwrap_err().1,
            Reason::LimitExceeded
        );

        let mut budget = 2;
        assert_eq!(samples("1,2,3", &mut budget), Err(Reason::LimitExceeded));
        let mut budget = 3;
        assert_eq!(samples("1,2,3", &mut budget), Ok(vec![1, 2, 3]));
        assert_eq!(budget, 0);
    }

    #[test]
    fn unreadable_input_is_untested_and_bad_input_fails() {
        let (json, verdict) = matrix_json(Err((Some(3), Reason::MalformedFixture)));
        assert_eq!(verdict, Verdict::Fail);
        assert!(json.contains(r#""reason":"malformed-results","line":3"#));
        // Nothing was checked, so nothing is reported as present or missing.
        assert!(json.contains(r#""profile_missing": null"#));
        let (json, verdict) = matrix_json(Err((None, Reason::InputUnavailable)));
        assert_eq!(verdict, Verdict::Untested);
        assert!(json.contains(r#""verdict": "untested""#));
    }
}
