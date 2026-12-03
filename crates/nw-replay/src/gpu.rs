//! Executes the existing authored fixture encoding using one canonical Memory
//! and the actual Vulkan scheduler. The CPU byte interpreter remains an oracle.
use crate::fixture::{Capability, Origin, PayloadKind, Step};
use crate::report::{GpuEvidence, Output, Submission};
use crate::{Completeness, Diagnostic, Fixture, Reason, Report, Verdict, synthetic};
use nw_memory::{ByteRange, GuestVa, Mapping, Memory, Protection};
use nw_vulkan::schedule::{Binding, Error, Operation, Scheduler, Status, WordOp};
use std::time::{Duration, Instant};

fn failure(e: nw_memory::Error) -> Diagnostic {
    match e {
        nw_memory::Error::Permission => Reason::AccessDenied,
        nw_memory::Error::Capacity | nw_memory::Error::Overflow => Reason::LimitExceeded,
        _ => Reason::PublicationFailure,
    }
    .into()
}
fn range(start: u64, size: usize) -> Result<ByteRange, Diagnostic> {
    ByteRange::new(GuestVa(start), size as u64).map_err(failure)
}

struct Canonical {
    memory: Memory,
    privileged: Vec<Mapping>,
}
impl Canonical {
    fn new(fixture: &Fixture) -> Result<Self, Diagnostic> {
        let memory = Memory::new(fixture.memory.backings.iter().map(|b| b.bytes.len()).sum());
        let mut ids = Vec::new();
        for b in &fixture.memory.backings {
            ids.push(memory.allocate(b.bytes.len()).map_err(failure)?);
        }
        for (&va, m) in &fixture.memory.mappings {
            memory
                .map(
                    range(va, m.size)?,
                    ids[m.backing],
                    m.offset as u64,
                    if m.writable {
                        Protection::ReadWrite
                    } else {
                        Protection::Read
                    },
                )
                .map_err(failure)?;
        }
        // Privileged fixture initialization/oracle views occupy disjoint gaps.
        // They are absent from the guest resolver and cannot make a missing guest
        // address valid. Monotonic traversal is O(mappings + backings).
        let mut maps = fixture.memory.mappings.iter().peekable();
        let mut cursor = 0u64;
        let mut privileged = Vec::new();
        for (i, b) in fixture.memory.backings.iter().enumerate() {
            loop {
                let end = cursor
                    .checked_add(b.bytes.len() as u64)
                    .ok_or(Reason::LimitExceeded)?;
                match maps.peek() {
                    Some((va, _)) if end <= **va => break,
                    Some((va, m)) => {
                        cursor = cursor.max(**va + m.size as u64);
                        maps.next();
                    }
                    None => break,
                }
            }
            let r = range(cursor, b.bytes.len())?;
            let mapping = memory
                .map(r, ids[i], 0, Protection::ReadWrite)
                .map_err(failure)?;
            memory.write_exact(r.start(), &b.bytes).map_err(failure)?;
            privileged.push(mapping);
            cursor += b.bytes.len() as u64;
        }
        Ok(Self { memory, privileged })
    }
    fn versions(&self) -> Result<Vec<u64>, Diagnostic> {
        self.privileged
            .iter()
            .map(|&m| {
                self.memory
                    .try_lease_read(m)
                    .and_then(|l| l.backing_version())
                    .map(|v| v.1)
                    .map_err(failure)
            })
            .collect()
    }
    fn parts(
        &self,
        fixture: &Fixture,
        address: u64,
        len: usize,
        write: bool,
    ) -> Result<Vec<Binding>, Diagnostic> {
        // This frozen resolver contains only guest-declared aliases and checks
        // the complete transaction before producing any scheduler binding.
        fixture.memory.resolve(address, len, write)?;
        let end = address
            .checked_add(len as u64)
            .ok_or(Reason::RangeOutOfBounds)?;
        let mut cursor = address;
        let mut result = Vec::new();
        while cursor < end {
            let (&start, m) = fixture
                .memory
                .mappings
                .range(..=cursor)
                .next_back()
                .ok_or(Reason::MissingBacking)?;
            let stop = end.min(start + m.size as u64);
            let r = range(cursor, (stop - cursor) as usize)?;
            let mapping = self.memory.resolve(r).map_err(failure)?;
            result.push(Binding {
                mapping,
                range: r,
                write,
            });
            cursor = stop;
        }
        Ok(result)
    }
}

fn packet(
    fixture: &Fixture,
    c: &Canonical,
    p: &[u32],
    budget: &mut u64,
) -> Result<(Vec<Binding>, Vec<Operation>), Diagnostic> {
    let address = |lo, hi| u64::from(hi) << 32 | u64::from(lo);
    match (p[0] & 255, &p[1..]) {
        (1, &[lo, hi, count, value]) => {
            let len = synthetic::charge(budget, count, 1)?;
            let bindings = c.parts(fixture, address(lo, hi), len, true)?;
            let ops = (0..bindings.len())
                .map(|target| Operation::Fill { target, value })
                .collect();
            Ok((bindings, ops))
        }
        (2, &[sl, sh, tl, th, count]) => transfer(
            fixture,
            c,
            address(sl, sh),
            address(tl, th),
            synthetic::charge(budget, count, 1)?,
            &[],
        ),
        (3, &[shader, sl, sh, tl, th, count]) => {
            let shader = fixture
                .payloads
                .get(shader as usize)
                .filter(|p| p.kind == PayloadKind::SyntheticShader)
                .ok_or(Reason::UnknownReference)?;
            let len = synthetic::charge(budget, count, shader.bytes.len().div_ceil(8))?;
            if shader.bytes.len() / 8 > nw_vulkan::schedule::MAX_OPERATIONS {
                return Err(Reason::LimitExceeded.into());
            }
            let shader = synthetic::decode_shader(&shader.bytes)?;
            transfer(fixture, c, address(sl, sh), address(tl, th), len, &shader)
        }
        (1..=3, _) => Err(Reason::MalformedPacket.into()),
        _ => Err(Reason::UnsupportedPacket.into()),
    }
}
#[cfg(test)]
thread_local! { static OVERLAP_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

/// Whether any nonempty `(backing, start, end)` interval of `reads` shares a
/// byte with one of `writes` on the same backing. Sorts the S + T intervals by backing
/// and start, then sweeps once, keeping the furthest end of each side seen so
/// far on the current backing: a later interval overlaps an earlier one of
/// the other side exactly when it starts before that end. O((S + T)
/// log(S + T)) time and O(S + T) memory, instead of S x T pair checks.
fn reads_overlap_writes(
    reads: &[(nw_memory::BackingId, u64, u64)],
    writes: &[(nw_memory::BackingId, u64, u64)],
) -> bool {
    let mut all: Vec<_> = reads
        .iter()
        .map(|&(id, start, end)| (id, start, end, false))
        .chain(
            writes
                .iter()
                .map(|&(id, start, end)| (id, start, end, true)),
        )
        .collect();
    all.sort_unstable_by_key(|&(id, start, _, _)| (id, start));
    let mut current = None;
    // The furthest end of the reads and of the writes on `current`.
    let mut ends = [0u64; 2];
    for (id, start, end, write) in all {
        #[cfg(test)]
        OVERLAP_COMPARISONS.set(OVERLAP_COMPARISONS.get() + 1);
        if current != Some(id) {
            current = Some(id);
            ends = [0; 2];
        }
        if start < ends[usize::from(!write)] {
            return true;
        }
        let side = &mut ends[usize::from(write)];
        *side = (*side).max(end);
    }
    false
}

fn transfer(
    fixture: &Fixture,
    c: &Canonical,
    source: u64,
    target: u64,
    len: usize,
    shader: &[synthetic::ShaderOp],
) -> Result<(Vec<Binding>, Vec<Operation>), Diagnostic> {
    let sources = c.parts(fixture, source, len, false)?;
    let targets = c.parts(fixture, target, len, true)?;
    // Validate the whole canonical transfer before chunk lowering. A write in
    // one chunk must not clobber a later source chunk through another alias.
    // This bounded backend rejects overlapping copies instead of claiming the
    // CPU oracle's snapshot semantics without a real scratch representation.
    if sources.len() + targets.len() > nw_vulkan::schedule::MAX_BINDINGS {
        return Err(Reason::LimitExceeded.into());
    }
    let intervals = |bindings: &[Binding]| -> Result<Vec<_>, Diagnostic> {
        bindings
            .iter()
            .map(|b| {
                let lease = c.memory.try_lease_read(b.mapping).map_err(failure)?;
                let (id, _) = lease.backing_version().map_err(failure)?;
                let start = lease.backing_offset() as u64
                    + (b.range.start().0 - b.mapping.range().start().0);
                Ok((id, start, start + b.range.len()))
            })
            .collect()
    };
    let input = intervals(&sources)?;
    let output = intervals(&targets)?;
    if reads_overlap_writes(&input, &output) {
        return Err(Reason::UnsupportedCapability.into());
    }
    let (mut si, mut ti, mut so, mut to) = (0, 0, 0, 0);
    let mut bindings = Vec::new();
    let mut ops = Vec::new();
    while si < sources.len() && ti < targets.len() {
        let s = sources[si];
        let t = targets[ti];
        let len = (s.range.len() - so).min(t.range.len() - to);
        let index = bindings.len();
        bindings.push(Binding {
            range: range(s.range.start().0 + so, len as usize)?,
            ..s
        });
        bindings.push(Binding {
            range: range(t.range.start().0 + to, len as usize)?,
            ..t
        });
        ops.push(Operation::Copy {
            source: index,
            target: index + 1,
        });
        for &op in shader {
            let op = match op {
                synthetic::ShaderOp::Add(v) => WordOp::Add(v),
                synthetic::ShaderOp::Xor(v) => WordOp::Xor(v),
                synthetic::ShaderOp::Mul(v) => WordOp::Mul(v),
            };
            ops.push(Operation::Word {
                words: index + 1,
                op,
            });
        }
        if bindings.len() > nw_vulkan::schedule::MAX_BINDINGS
            || ops.len() > nw_vulkan::schedule::MAX_OPERATIONS
        {
            return Err(Reason::LimitExceeded.into());
        }
        so += len;
        to += len;
        if so == s.range.len() {
            si += 1;
            so = 0;
        }
        if to == t.range.len() {
            ti += 1;
            to = 0;
        }
    }
    Ok((bindings, ops))
}

fn wait(s: &mut Scheduler, token: nw_vulkan::schedule::Token) -> Result<(), Error> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        s.poll()?;
        if s.status(token)? == Status::CpuVisible {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        std::thread::yield_now();
    }
}

fn steps(
    fixture: &Fixture,
    c: &Canonical,
    s: &mut Scheduler,
    report: &mut Report,
) -> Result<(), Diagnostic> {
    let mut budget = synthetic::WORK_BUDGET;
    for step in &fixture.steps {
        match step {
            Step::Write(r) => c
                .memory
                .write_exact(
                    GuestVa(c.privileged[r.backing].range().start().0 + r.offset as u64),
                    &r.bytes,
                )
                .map_err(failure)?,
            Step::Submit {
                queue,
                payload,
                work,
            } => {
                let id = report.submissions.len();
                let before = c.versions()?;
                report.submissions.push(Submission {
                    queue: *queue,
                    required: *work,
                    executed: 0,
                    generations: Vec::new(),
                });
                let run = (|| {
                    if *queue != 0 {
                        return Err(Reason::UnsupportedCapability.into());
                    }
                    let payload = &fixture.payloads[*payload];
                    if payload.kind != PayloadKind::SyntheticCommands {
                        return Err(Reason::UnsupportedPacket.into());
                    }
                    let words = synthetic::words(&payload.bytes, 1, Reason::MalformedPacket)?;
                    let mut rest = words.as_slice();
                    let mut command = 0;
                    while let Some(&header) = rest.first() {
                        let at = |d: Diagnostic| Diagnostic {
                            command: Some(command),
                            ..d
                        };
                        let len = (header >> 8 & 255) as usize;
                        if header >> 16 != 0x4e57 || len == 0 || len > rest.len() {
                            return Err(at(Reason::MalformedPacket.into()));
                        }
                        let (p, tail) = rest.split_at(len);
                        let (bindings, ops) = packet(fixture, c, p, &mut budget).map_err(at)?;
                        let result = s.submit(&bindings, &ops).and_then(|t| wait(s, t));
                        if let Err(e) = result {
                            report.gpu.as_mut().unwrap().error = Some(e);
                            return Err(at(Reason::PublicationFailure.into()));
                        }
                        report.submissions[id].executed += 1;
                        command += 1;
                        rest = tail;
                    }
                    if report.submissions[id].executed != *work {
                        return Err(Reason::SkippedWork.into());
                    }
                    Ok(())
                })();
                // A failed GPU publication can leave versions inaccessible;
                // preserve that absence rather than reading a stale mirror.
                if let Ok(versions) = c.versions() {
                    report.submissions[id].generations = versions
                        .iter()
                        .enumerate()
                        .filter(|(i, v)| before[*i] != **v)
                        .map(|(i, v)| (i, *v))
                        .collect();
                    report.gpu.as_mut().unwrap().generations.push(versions);
                }
                report.gpu.as_mut().unwrap().stats = s.stats();
                run.map_err(|d: Diagnostic| Diagnostic {
                    submission: Some(id),
                    ..d
                })?;
            }
        }
    }
    Ok(())
}

/// Replay authored packets on the selected Vulkan device. Unsupported setup is
/// untested; runtime failure preserves partial counts and never reports Pass.
pub fn replay_gpu(fixture: Fixture, device: usize) -> Report {
    let mut report = Report {
        origin: Some(fixture.origin),
        requires: fixture.requires.clone(),
        limitations: fixture.limitations.clone(),
        gpu: Some(GpuEvidence::default()),
        ..Report::default()
    };
    report.unsupported = fixture
        .requires
        .iter()
        .copied()
        .filter(|c| !matches!(c, Capability::Synthetic | Capability::VulkanCompute))
        .collect();
    if fixture.origin != Origin::Synthetic || !report.unsupported.is_empty() || fixture.has_gaps() {
        report.diagnose(Reason::UnsupportedCapability.into());
        return report;
    }
    let canonical = match Canonical::new(&fixture) {
        Ok(c) => c,
        Err(d) => {
            report.verdict = Verdict::Fail;
            report.diagnose(d);
            return report;
        }
    };
    let profiles = match nw_vulkan::discover() {
        Ok(p) => p,
        Err(e) => {
            report.gpu.as_mut().unwrap().error = Some(e.into());
            return report;
        }
    };
    report.gpu.as_mut().unwrap().profile = profiles.into_iter().nth(device);
    // Positive results require the existing real validation negative controls.
    let validation = nw_vulkan::check_devices();
    if validation.passed() != Some(true) {
        report.gpu.as_mut().unwrap().error = Some(
            validation
                .error
                .unwrap_or(nw_vulkan::Error::Validation)
                .into(),
        );
        if validation.passed() == Some(false) {
            report.verdict = Verdict::Fail;
        }
        return report;
    }
    let mut scheduler = match Scheduler::new(canonical.memory.clone(), device, 4, 64 * 1024 * 1024)
    {
        Ok(s) => s,
        Err(e) => {
            report.gpu.as_mut().unwrap().error = Some(e);
            return report;
        }
    };
    let run = steps(&fixture, &canonical, &mut scheduler, &mut report);
    let finished = run.is_ok();
    if let Err(d) = run {
        report.diagnose(d);
    }
    if finished {
        for expected in fixture.expectations {
            let mut actual = vec![0; expected.bytes.len()];
            let address =
                canonical.privileged[expected.backing].range().start().0 + expected.offset as u64;
            match canonical.memory.read_exact(GuestVa(address), &mut actual) {
                Ok(()) => {
                    let output = Output { expected, actual };
                    if !output.matched() {
                        report.diagnose(Reason::OutputMismatch.into());
                    }
                    report.outputs.push(output);
                }
                Err(e) => report.diagnose(failure(e)),
            }
        }
    }
    if let Ok(v) = canonical.versions() {
        report.generations = v;
    }
    if let Err(e) = scheduler.finish() {
        report.gpu.as_mut().unwrap().error = Some(e);
        report.diagnose(Reason::PublicationFailure.into());
    }
    report.gpu.as_mut().unwrap().stats = scheduler.stats();
    report.completeness = if finished && report.diagnostics.is_empty() {
        Completeness::ReplayComplete
    } else {
        Completeness::Partial
    };
    report.verdict = if report.diagnostics.is_empty() {
        Verdict::Pass
    } else {
        Verdict::Fail
    };
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    const FIXTURE: &[u8] = include_bytes!("../../../fixtures/synthetic/compute-alias.nwfix");
    const CROSS_CHUNK: [&[u8]; 2] = [
        include_bytes!("../../../fixtures/synthetic/cross-chunk-copy.nwfix"),
        include_bytes!("../../../fixtures/synthetic/cross-chunk-dispatch.nwfix"),
    ];
    #[test]
    fn transfer_overlap_work_is_capped_before_comparisons_and_handles_high_addresses() {
        for n in [1, 8, 32, 33] {
            let mut text = String::from(
                "neonwake-fixture 1 synthetic\nrequires synthetic\nbacking size=512 fill=0\n",
            );
            for i in 0..n {
                text.push_str(&format!("map va={} size=4 backing=0 offset={} access=r\nmap va={} size=4 backing=0 offset={} access=rw\n",0x10000+i*4,i*4,0x20000+i*4,256+i*4));
            }
            text.push_str("payload kind=synthetic-commands hex=0206574e0000010000000000000002000000000001000000\nsubmit queue=0 payload=0 work=1\nexpect backing=0 offset=0 hex=00000000\nend\n");
            let f = Fixture::parse(text.as_bytes()).unwrap();
            let c = Canonical::new(&f).unwrap();
            OVERLAP_COMPARISONS.set(0);
            let result = transfer(&f, &c, 0x10000, 0x20000, n * 4, &[]);
            if n <= 32 {
                assert!(result.is_ok());
                // One sweep step per interval, not one check per pair.
                assert_eq!(OVERLAP_COMPARISONS.get(), 2 * n);
            } else {
                assert!(matches!(
                    result,
                    Err(Diagnostic {
                        reason: Reason::LimitExceeded,
                        ..
                    })
                ));
                assert_eq!(OVERLAP_COMPARISONS.get(), 0);
            }
        }
        let text = "neonwake-fixture 1 synthetic\nrequires synthetic\nbacking size=256 fill=0\nmap va=0xffffffffffffffe0 size=16 backing=0 offset=128 access=r\nmap va=0x20000 size=16 backing=0 offset=192 access=rw\npayload kind=synthetic-commands hex=0206574ee0ffffffffffffff000002000000000004000000\nsubmit queue=0 payload=0 work=1\nexpect backing=0 offset=192 hex=00000000\nend\n";
        let f = Fixture::parse(text.as_bytes()).unwrap();
        let c = Canonical::new(&f).unwrap();
        assert!(transfer(&f, &c, u64::MAX - 31, 0x20000, 16, &[]).is_ok());
    }

    #[test]
    fn overlap_sweep_matches_pairwise_check() {
        // The pairwise check the sweep replaced, as the oracle.
        type Interval = (nw_memory::BackingId, u64, u64);
        fn pairwise(reads: &[Interval], writes: &[Interval]) -> bool {
            reads.iter().any(|&(id, start, end)| {
                writes
                    .iter()
                    .any(|&(other, lo, hi)| id == other && start < hi && lo < end)
            })
        }
        let memory = nw_memory::Memory::with_backend(1 << 20, nw_memory::Backend::Model);
        let ids = [memory.allocate(64).unwrap(), memory.allocate(64).unwrap()];
        // Deterministic xorshift: small coordinates make ties, touching ends,
        // containment and equal intervals common.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        let (mut hits, mut misses) = (0, 0);
        for round in 0..20_000 {
            let high = round % 5 == 0;
            let base = if high { u64::MAX - 40 } else { 0 };
            let counts = [next(6), next(6)];
            let [reads, writes] = counts.map(|count| {
                (0..count)
                    .map(|_| {
                        let id = ids[next(2) as usize];
                        let start = base + next(24);
                        (id, start, start + 1 + next(8))
                    })
                    .collect::<Vec<_>>()
            });
            let expected = pairwise(&reads, &writes);
            assert_eq!(
                reads_overlap_writes(&reads, &writes),
                expected,
                "{reads:?} {writes:?}"
            );
            if expected { hits += 1 } else { misses += 1 }
        }
        assert!(hits > 1000 && misses > 1000, "{hits} {misses}");
    }

    #[test]
    fn canonical_transfer_overlap_rejects_before_chunk_lowering() {
        for data in CROSS_CHUNK {
            let f = Fixture::parse(data).unwrap();
            assert_eq!(
                crate::replay(Fixture::parse(data).unwrap(), None).verdict,
                Verdict::Pass
            );
            let c = Canonical::new(&f).unwrap();
            let result = transfer(&f, &c, 0x10000, 0x20000, 8, &[]);
            assert!(matches!(
                result,
                Err(Diagnostic {
                    reason: Reason::UnsupportedCapability,
                    ..
                })
            ));
            assert_eq!(c.memory.pending_operations(), Ok(0));
        }
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn gpu_cross_chunk_overlap_never_submits_or_publishes() {
        for data in CROSS_CHUNK {
            let report = replay_gpu(Fixture::parse(data).unwrap(), 0);
            assert_eq!(report.verdict, Verdict::Fail, "{}", report.to_json());
            assert_eq!(report.submissions[0].executed, 0);
            assert!(report.submissions[0].generations.is_empty());
            assert!(report.outputs.is_empty());
            let stats = report.gpu.unwrap().stats;
            assert_eq!(
                (stats.submitted, stats.gpu_complete, stats.published),
                (0, 0, 0)
            );
        }
    }
    #[test]
    fn canonical_fixture_initialization_preserves_guest_permissions_and_aliases() {
        let f = Fixture::parse(FIXTURE).unwrap();
        let c = Canonical::new(&f).unwrap();
        assert_eq!(c.versions().unwrap(), [1, 1]);
        assert!(c.parts(&f, 0x10000, 4, true).is_err());
        assert!(c.parts(&f, 0, 4, false).is_err());
        c.memory.write_exact(GuestVa(0x20008), &[1; 16]).unwrap();
        let mut out = [0; 16];
        c.memory.read_exact(GuestVa(0x30008), &mut out).unwrap();
        assert_eq!(out, [1; 16]);
    }
    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn actual_gpu_replay_matches_independent_cpu_oracle() {
        let gpu = replay_gpu(Fixture::parse(FIXTURE).unwrap(), 0);
        assert_eq!(gpu.verdict, Verdict::Pass, "{}", gpu.to_json());
        let cpu = crate::replay(Fixture::parse(FIXTURE).unwrap(), None);
        for (a, b) in cpu.outputs.iter().zip(&gpu.outputs) {
            assert_eq!(a.actual, b.actual);
        }
        assert_eq!(gpu.submissions[0].generations, vec![(1, 3)]);
        assert_eq!(gpu.submissions[1].generations, vec![(1, 5)]);
        let evidence = gpu.gpu.as_ref().unwrap();
        assert_eq!(
            (
                evidence.stats.submitted,
                evidence.stats.gpu_complete,
                evidence.stats.published
            ),
            (4, 4, 4)
        );
        assert_eq!(evidence.generations, vec![vec![2, 3], vec![3, 5]]);
        // Both replays must attribute publication to the same backings; their
        // canonical version numbers are counted independently.
        let backings = |r: &crate::Report| -> Vec<Vec<usize>> {
            r.submissions
                .iter()
                .map(|s| s.generations.iter().map(|g| g.0).collect())
                .collect()
        };
        assert_eq!(backings(&gpu), backings(&cpu));
        let text = std::str::from_utf8(FIXTURE)
            .unwrap()
            .replacen("work=2", "work=3", 1);
        let partial = replay_gpu(Fixture::parse(text.as_bytes()).unwrap(), 0);
        assert_eq!(partial.verdict, Verdict::Fail, "{}", partial.to_json());
        assert_eq!(partial.submissions.len(), 1);
        assert_eq!(partial.submissions[0].executed, 2);
        assert_eq!(partial.submissions[0].generations, vec![(1, 3)]);
        assert!(partial.outputs.is_empty());
        assert_eq!(partial.gpu.as_ref().unwrap().stats.published, 2);
        assert_eq!(partial.gpu.as_ref().unwrap().generations, vec![vec![2, 3]]);
    }
}
