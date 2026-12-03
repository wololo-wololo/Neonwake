//! Measures the upload path against imported host windows on a real device.
//! Authored byte patterns only.

use super::*;
use crate::gpu::{Buffer, Call, FAULT, Fault, Features, Gpu, Object};
use crate::schedule_driver::{copy, end};
use nw_memory::{ByteRange, GuestVa, HostImport, Memory, Protection};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};
use vk::{
    AccessFlags2 as Flags, BufferUsageFlags as Usage, MemoryPropertyFlags as Properties,
    PipelineStageFlags2 as Stage,
};

/// How a source reaches the GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Path {
    /// The scheduler today: lease read into a vector, staging copy, flush,
    /// GPU copy into device-local memory; reads come from VRAM.
    Upload,
    /// Import the window and GPU-copy it into device-local memory; reads come
    /// from VRAM. No CPU copy.
    ImportCopy,
    /// Import the window and read it in place over the bus every time.
    ImportDirect,
    /// `ImportCopy` with the import made once and reused: the best case for
    /// a cache of imports, which this branch does not build.
    CachedImportCopy,
    /// `Upload` into one staging buffer made once and reused: the best case
    /// for a staging ring (#13), which needs no import.
    PersistentStaging,
}

/// Device reads of the source after it is resident, per iteration.
const READS: usize = 4;
const ITERATIONS: usize = 24;
const WARMUP: usize = 4;

struct Sample {
    prepare: Duration,
    teardown: Duration,
    /// GPU nanoseconds: making the source resident, then each read.
    resident: f64,
    reads: [f64; READS],
    cpu_bytes: u64,
    host_source_bytes: u64,
    import_flags: Option<Properties>,
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

/// Why the measurement did not run. Never a pass.
enum Skip {
    NoDevice(crate::Error),
    Unsupported(Unsupported),
}
impl std::fmt::Display for Skip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoDevice(e) => write!(f, "no usable device: {e:?}"),
            Self::Unsupported(u) => write!(f, "host import unsupported: {u:?}"),
        }
    }
}

/// Keeps an import window alive and leaks it unless it is released, for
/// example when the thread panics: `gpu` may still own device memory imported
/// from it, which `Gpu::drop` frees later, and the window must outlive that.
struct Retained<T>(Option<T>);
impl<T> Retained<T> {
    /// Drops the value once its device memory has been freed.
    fn release(mut self) {
        drop(self.0.take());
    }
}
impl<T> Drop for Retained<T> {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            std::mem::forget(value);
        }
    }
}

/// Imports a window with its read reservation already retained. On an error
/// the primitive has destroyed all partial Vulkan objects before returning.
fn import_window(gpu: &mut Gpu, window: HostImport) -> (Retained<HostImport>, Buffer, Properties) {
    let window = Retained(Some(window));
    let live = window.0.as_ref().unwrap();
    // SAFETY: this retained mapping is a host-allocation window that stays
    // valid and unwritten until its batch retires,
    // and is leaked if anything panics with dependent objects still live.
    match unsafe { gpu.import(live.address(), live.len()) } {
        Ok((buffer, flags)) => (window, buffer, flags),
        Err(error) => {
            window.release();
            panic!("host import failed: {error:?}");
        }
    }
}

/// The device, its import alignment, the timestamp period in nanoseconds,
/// and the mask of valid timestamp bits.
fn open(validate: bool, index: usize) -> Result<(Gpu, u64, f64, u64), Skip> {
    let context = Context::new(validate, false).map_err(Skip::NoDevice)?;
    let devices = context.devices().map_err(Skip::NoDevice)?;
    let &physical = devices
        .get(index)
        .ok_or(Skip::NoDevice(crate::Error::DevicesChanged))?;
    // SAFETY: enumerated from this live instance.
    let profile = unsafe { context.profile(physical) };
    // SAFETY: as above.
    let family = unsafe { context.graphics_compute_family(physical) };
    let family = match family {
        Some(f) if profile.is_supported() => f,
        _ => return Err(Skip::NoDevice(crate::Error::UnsupportedDevice)),
    };
    // SAFETY: as above; the profile proves Vulkan 1.3.
    let alignment = unsafe { support(&context, physical) }.map_err(Skip::Unsupported)?;
    // SAFETY: as above.
    let period = unsafe { context.instance.get_physical_device_properties(physical) }
        .limits
        .timestamp_period as f64;
    // SAFETY: as above.
    let bits = unsafe {
        context
            .instance
            .get_physical_device_queue_family_properties(physical)
    }[family as usize]
        .timestamp_valid_bits;
    if bits == 0 {
        return Err(Skip::NoDevice(crate::Error::UnsupportedDevice));
    }
    let mask = u64::MAX >> (64 - bits);
    println!(
        "validation={validate} vendor={:#x} device={:#x} driver={:#x} api={:?}",
        profile.vendor, profile.device, profile.driver, profile.api
    );
    // SAFETY: a supported profile, its graphics and compute family, and the
    // extension `support` found, which needs only core 1.1 dependencies.
    let gpu = unsafe {
        Gpu::new(
            context,
            physical,
            family,
            &[ash::ext::external_memory_host::NAME],
            Features::default(),
        )
    }
    .map_err(Skip::NoDevice)?;
    Ok((gpu, alignment, period, mask))
}

/// The authored pattern at backing offset `i`.
fn pattern(i: usize) -> u8 {
    (i.wrapping_mul(131) ^ (i >> 7)) as u8
}

/// One iteration: make `len` bytes at `address` resident by `path`, read them
/// `READS` times into a scratch buffer, and check the last copy.
#[expect(clippy::too_many_arguments, reason = "one harness iteration's inputs")]
fn iteration(
    gpu: &mut Gpu,
    memory: &Memory,
    mapping: nw_memory::Mapping,
    range: ByteRange,
    path: Path,
    alignment: usize,
    (queries, mask): (vk::QueryPool, u64),
    id: u64,
    cached: Option<(Buffer, usize, Properties)>,
    persistent: Option<Buffer>,
) -> Sample {
    let len = range.len() as usize;
    let checkpoint = gpu.checkpoint();
    let started = Instant::now();
    let lease = memory.try_lease_read(mapping).unwrap();
    let (_, version) = lease.backing_version().unwrap();
    let mut import = Retained(None);
    let mut import_flags = None;
    // The buffer reads come from, the offset in it, and how it gets there.
    let (source, offset, staging) = match path {
        Path::Upload => {
            let mut bytes = vec![0; len];
            lease.read(range.start(), &mut bytes).unwrap();
            // SAFETY: nonzero sizes and mandatory usages; `upload` maps a new
            // host-visible buffer of exactly `len` bytes with no pending use.
            let (staging, local) = unsafe {
                let staging = gpu
                    .buffer(len, Usage::TRANSFER_SRC, Properties::HOST_VISIBLE)
                    .unwrap();
                gpu.upload(staging, &bytes).unwrap();
                let local = gpu
                    .buffer(
                        len,
                        Usage::TRANSFER_SRC | Usage::TRANSFER_DST,
                        Properties::DEVICE_LOCAL,
                    )
                    .unwrap();
                (staging, local)
            };
            (local, 0, Some((staging, 0)))
        }
        Path::PersistentStaging => {
            let persistent = persistent.unwrap();
            let mut bytes = vec![0; len];
            lease.read(range.start(), &mut bytes).unwrap();
            // SAFETY: the persistent staging buffer is host-visible, unmapped,
            // exactly `len` bytes, and the previous iteration's submission
            // that read it has completed.
            let local = unsafe {
                gpu.upload(persistent, &bytes).unwrap();
                gpu.buffer(
                    len,
                    Usage::TRANSFER_SRC | Usage::TRANSFER_DST,
                    Properties::DEVICE_LOCAL,
                )
            }
            .unwrap();
            (local, 0, Some((persistent, 0)))
        }
        Path::CachedImportCopy => {
            let (imported, offset, flags) = cached.unwrap();
            import_flags = Some(flags);
            // SAFETY: nonzero size, mandatory usages.
            let local = unsafe {
                gpu.buffer(
                    len,
                    Usage::TRANSFER_SRC | Usage::TRANSFER_DST,
                    Properties::DEVICE_LOCAL,
                )
            }
            .unwrap();
            (local, 0, Some((imported, offset)))
        }
        Path::ImportCopy | Path::ImportDirect => {
            let window = lease.host_import(range, alignment, version).unwrap();
            let offset = window.offset();
            let (window, imported, flags) = import_window(gpu, window);
            import = window;
            import_flags = Some(flags);
            if path == Path::ImportDirect {
                (imported, offset, None)
            } else {
                // SAFETY: nonzero size, mandatory usages.
                let local = unsafe {
                    gpu.buffer(
                        len,
                        Usage::TRANSFER_SRC | Usage::TRANSFER_DST,
                        Properties::DEVICE_LOCAL,
                    )
                }
                .unwrap();
                (local, 0, Some((imported, offset)))
            }
        }
    };
    let prepare = started.elapsed();
    // SAFETY: nonzero sizes, mandatory usages.
    let (scratch, readback) = unsafe {
        (
            gpu.buffer(
                len,
                Usage::TRANSFER_SRC | Usage::TRANSFER_DST,
                Properties::DEVICE_LOCAL,
            )
            .unwrap(),
            gpu.buffer(len, Usage::TRANSFER_DST, Properties::HOST_VISIBLE)
                .unwrap(),
        )
    };
    let cmd = gpu.begin().unwrap();
    let stamp = |gpu: &mut Gpu, query| {
        // SAFETY: recording outside rendering; the pool has `READS + 2`
        // timestamp queries, reset below before the first write.
        unsafe {
            gpu.device()
                .cmd_write_timestamp2(cmd, Stage::ALL_COMMANDS, queries, query)
        }
    };
    // SAFETY: recording outside rendering; the whole pool is reset.
    unsafe {
        gpu.device()
            .cmd_reset_query_pool(cmd, queries, 0, READS as u32 + 2)
    };
    stamp(gpu, 0);
    if let Some((from, at)) = staging {
        // SAFETY: `from` (staging or imported window, TRANSFER_SRC) holds
        // `len` bytes from `at`; `source` is a new distinct TRANSFER_DST
        // buffer of `len` bytes. Host writes are visible at submission.
        unsafe { copy(gpu, cmd, from, at, source, 0, len) };
        // SAFETY: fixed supported scopes, outside rendering.
        unsafe {
            gpu.barrier(
                cmd,
                (Stage::COPY, Flags::TRANSFER_WRITE),
                (Stage::COPY, Flags::TRANSFER_READ),
            )
        };
    }
    stamp(gpu, 1);
    for read in 0..READS {
        // SAFETY: `source` holds `len` bytes from `offset` and has
        // TRANSFER_SRC usage; `scratch` is a distinct TRANSFER_DST buffer of
        // `len` bytes. The barriers order its earlier writes.
        unsafe { copy(gpu, cmd, source, offset, scratch, 0, len) };
        // SAFETY: as above.
        unsafe {
            gpu.barrier(
                cmd,
                (Stage::COPY, Flags::TRANSFER_WRITE),
                (Stage::COPY, Flags::TRANSFER_WRITE | Flags::TRANSFER_READ),
            )
        };
        stamp(gpu, read as u32 + 2);
    }
    // SAFETY: as above, then the host read after completion.
    unsafe {
        copy(gpu, cmd, scratch, 0, readback, 0, len);
        gpu.barrier(
            cmd,
            (Stage::COPY, Flags::TRANSFER_WRITE),
            (Stage::HOST, Flags::HOST_READ),
        );
        end(gpu, cmd).unwrap();
    }
    // SAFETY: executable, never submitted, owned by `gpu`, synchronized
    // above; nothing else is pending.
    unsafe { gpu.submit(cmd, &[], &[]) }.unwrap();
    let mut stamps = [0u64; READS + 2];
    // SAFETY: every query was written by the completed submission.
    unsafe {
        gpu.device().get_query_pool_results(
            queries,
            0,
            &mut stamps,
            vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
        )
    }
    .unwrap();
    // SAFETY: completed, made available to the host, no pending use.
    let output = unsafe { gpu.download(readback) }.unwrap();
    let first = (range.start().0 - mapping.range().start().0) as usize;
    assert!(
        output
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(first + i)),
        "{path:?} read wrong bytes"
    );
    let finished = Instant::now();
    // SAFETY: the checkpoint preceded exactly this iteration's resources.
    // The command and query pools and any reused source precede it, and
    // the synchronous submission completed before this batch is sealed.
    unsafe { gpu.seal(checkpoint, id) }.unwrap();
    // SAFETY: the submission above completed and nothing else uses the batch.
    unsafe { gpu.retire(id) };
    // The import's window outlives its device memory, freed just above.
    import.release();
    drop(lease);
    let teardown = finished.elapsed();
    let ns = |a: usize, b: usize| (stamps[b].wrapping_sub(stamps[a]) & mask) as f64;
    let mut reads = [0.0; READS];
    for (i, r) in reads.iter_mut().enumerate() {
        *r = ns(i + 1, i + 2);
    }
    let bytes = len as u64;
    Sample {
        prepare,
        teardown,
        resident: ns(0, 1),
        reads,
        cpu_bytes: if matches!(path, Path::Upload | Path::PersistentStaging) {
            2 * bytes
        } else {
            0
        },
        host_source_bytes: if path == Path::ImportDirect {
            READS as u64 * bytes
        } else {
            bytes
        },
        import_flags,
    }
}

/// Upload path against both import paths for constant, index and vertex
/// sized buffers. Prints a table for `docs/HOST_MEMORY_IMPORT.md`. The first
/// pass runs under validation and asserts identical bytes and no messages;
/// the second repeats it without validation, whose layer inflates CPU times.
/// Run with:
/// `cargo test -p nw-vulkan --release --locked host_import -- --include-ignored --nocapture`
#[test]
#[ignore = "requires Vulkan, validation and VK_EXT_external_memory_host"]
fn measure_upload_against_host_import() {
    let count = Context::new(false, false)
        .and_then(|c| c.devices())
        .map_or(0, |d| d.len());
    if count == 0 {
        println!(
            "skipped: {}",
            Skip::NoDevice(crate::Error::UnsupportedDevice)
        );
    }
    let mut measured = 0;
    for index in 0..count {
        let validated = measure(true, index);
        let unvalidated = measure(false, index);
        // A device measured without validation must also be checked with it.
        assert!(
            validated || !unvalidated,
            "device {index}: validation unavailable"
        );
        measured += usize::from(validated && unvalidated);
    }
    assert!(
        measured > 0,
        "no device measured a host import with validation"
    );
}

#[test]
fn dedicated_only_buffers_are_ineligible_for_host_import() {
    let imported = vk::ExternalMemoryFeatureFlags::IMPORTABLE;
    assert!(importable(imported));
    assert!(!importable(
        imported | vk::ExternalMemoryFeatureFlags::DEDICATED_ONLY
    ));
    assert!(!importable(vk::ExternalMemoryFeatureFlags::EXPORTABLE));
}

#[test]
#[ignore = "requires Vulkan, validation and VK_EXT_external_memory_host"]
fn failed_import_rolls_back_buffer_and_memory_before_releasing_its_window() {
    let (mut gpu, alignment, _, _) = open(true, 0).unwrap_or_else(|skip| panic!("{skip}"));
    let messages = gpu.context().messages();
    let memory = Memory::new(1 << 20);
    let backing = memory.allocate(MAX_ALIGNMENT as usize).unwrap();
    let range = ByteRange::new(GuestVa(0x1000_0000), MAX_ALIGNMENT).unwrap();
    let mapping = memory
        .map(range, backing, 0, Protection::ReadWrite)
        .unwrap();
    let lease = memory.try_lease_read(mapping).unwrap();
    let (_, version) = lease.backing_version().unwrap();
    let window = Retained(Some(
        lease
            .host_import(range, alignment as usize, version)
            .unwrap(),
    ));
    drop(lease);
    let live = window.0.as_ref().unwrap();
    let checkpoint = gpu.checkpoint();
    let before = gpu.allocation_usage();
    for call in [Call::Allocate, Call::BindHost] {
        let fault = vk::Result::ERROR_OUT_OF_DEVICE_MEMORY;
        FAULT.set(Some(Fault::Call(call, fault)));
        // SAFETY: this live read-only window has its own reservation. It
        // outlives the GPU allocation and is leaked on a failing assertion.
        let result = unsafe { gpu.import(live.address(), live.len()) };
        assert!(matches!(result, Err(error) if error == fault.into()));
        assert_eq!(FAULT.take(), None, "{call:?} was not reached");
        assert_eq!(gpu.checkpoint(), checkpoint);
        let after = gpu.allocation_usage();
        assert_eq!(after.allocations, before.allocations);
        assert_eq!(after.allocated_bytes, before.allocated_bytes);
        assert_eq!(after.imported_bytes, before.imported_bytes);
    }

    // SAFETY: as above. The earlier failed calls freed their partial objects
    // and a successful allocation is kept until `finish` below.
    let (_, flags) = unsafe { gpu.import(live.address(), live.len()) }.unwrap();
    assert!(flags.contains(Properties::HOST_VISIBLE | Properties::HOST_COHERENT));
    assert_eq!(gpu.allocation_usage().imported_bytes, live.len() as u64);
    gpu.finish().unwrap();
    // SAFETY: the host window remains valid and unwritten. The owner must
    // reject the call before issuing any Vulkan query on the closed device.
    let closed = unsafe { gpu.import(live.address(), live.len()) };
    assert!(matches!(closed, Err(crate::Error::InvalidState)));
    window.release();
    assert!(memory.try_lease(mapping).is_ok());
    assert!(messages.is_empty());
}

/// Whether the device was measured; a skip prints its reason.
fn measure(validate: bool, index: usize) -> bool {
    let (mut gpu, alignment, period, mask) = match open(validate, index) {
        Ok(opened) => opened,
        Err(skip) => {
            println!("skipped: {skip}");
            return false;
        }
    };
    let messages = gpu.context().messages();
    let info = vk::QueryPoolCreateInfo::default()
        .query_type(vk::QueryType::TIMESTAMP)
        .query_count(READS as u32 + 2);
    // SAFETY: a live device and valid info.
    let queries = unsafe { gpu.device().create_query_pool(&info, None) }.unwrap();
    // SAFETY: a new, unowned child of this device.
    unsafe { gpu.own(Object::QueryPool(queries)) };
    let memory = Memory::new(64 << 20);
    println!("alignment={alignment} timestamp_period_ns={period}");
    println!(
        "class,bytes,path,prepare_us,teardown_us,resident_us,first_read_us,later_read_us,cpu_copy_bytes,host_source_bytes,import_memory_flags"
    );
    let classes = [
        ("constant", 256usize),
        ("constant", 4096),
        ("index", 64 << 10),
        ("vertex", 1 << 20),
        ("vertex", 8 << 20),
    ];
    for (n, &(class, len)) in classes.iter().enumerate() {
        // A 64 KiB-aligned guest mapping with the range 256 bytes in, as a
        // buffer inside a larger guest heap would be.
        let size = (len + 512).next_multiple_of(64 << 10);
        let backing = memory.allocate(size).unwrap();
        let base = 0x1000_0000 * (n as u64 + 1);
        let whole = ByteRange::new(GuestVa(base), size as u64).unwrap();
        let mapping = memory
            .map(whole, backing, 0, Protection::ReadWrite)
            .unwrap();
        let bytes: Vec<u8> = (0..size).map(pattern).collect();
        memory.write_exact(GuestVa(base), &bytes).unwrap();
        let range = ByteRange::new(GuestVa(base + 256), len as u64).unwrap();
        let mut id = (n as u64 + 1) << 32;
        for path in [
            Path::Upload,
            Path::ImportCopy,
            Path::ImportDirect,
            Path::CachedImportCopy,
            Path::PersistentStaging,
        ] {
            // Only the path using a persistent resource holds it. In
            // particular, never import a backing already imported by the cache.
            let resource_id = id;
            let checkpoint = gpu.checkpoint();
            let (cached, window) = if path == Path::CachedImportCopy {
                let lease = memory.try_lease_read(mapping).unwrap();
                let (_, version) = lease.backing_version().unwrap();
                let window = lease
                    .host_import(range, alignment as usize, version)
                    .unwrap();
                let offset = window.offset();
                let (window, buffer, flags) = import_window(&mut gpu, window);
                (Some((buffer, offset, flags)), Some(window))
            } else {
                (None, None)
            };
            let persistent = if path == Path::PersistentStaging {
                // SAFETY: nonzero size, mandatory usage.
                Some(
                    unsafe { gpu.buffer(len, Usage::TRANSFER_SRC, Properties::HOST_VISIBLE) }
                        .unwrap(),
                )
            } else {
                None
            };
            let samples: Vec<_> = (0..ITERATIONS)
                .map(|_| {
                    id += 1;
                    iteration(
                        &mut gpu,
                        &memory,
                        mapping,
                        range,
                        path,
                        alignment as usize,
                        (queries, mask),
                        id,
                        cached,
                        persistent,
                    )
                })
                .skip(WARMUP)
                .collect();
            let us = |f: &dyn Fn(&Sample) -> f64| median(samples.iter().map(f).collect()) / 1e3;
            let flags = samples
                .iter()
                .filter_map(|s| s.import_flags.map(|f| f.as_raw()))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|f| format!("{f:#x}"))
                .collect::<Vec<_>>()
                .join("|");
            println!(
                "{class},{len},{path:?},{:.1},{:.1},{:.1},{:.1},{:.1},{},{},{}",
                us(&|s| s.prepare.as_nanos() as f64),
                us(&|s| s.teardown.as_nanos() as f64),
                us(&|s| s.resident * period),
                us(&|s| s.reads[0] * period),
                us(&|s| s.reads[1..].iter().sum::<f64>() / (READS - 1) as f64 * period),
                samples[0].cpu_bytes,
                samples[0].host_source_bytes,
                flags,
            );
            if cached.is_some() || persistent.is_some() {
                // SAFETY: the checkpoint preceded this path's reusable
                // sources. Each sample has completed and retired its own
                // batch, so only the sources remain past the checkpoint.
                unsafe { gpu.seal(checkpoint, resource_id) }.unwrap();
                // SAFETY: no live command buffer uses these sources.
                unsafe { gpu.retire(resource_id) };
            }
            if let Some(window) = window {
                window.release();
            }
        }
    }
    gpu.finish().unwrap();
    assert_eq!(messages.take(), Vec::<String>::new());
    true
}
