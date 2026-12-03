//! Host pipeline cache persistence: a checked file format around the driver's
//! `vkGetPipelineCacheData` blob.
//!
//! Trusted local cache files are checked for length, checksum and compatibility
//! before loading. The stored vendor, device, driver version and
//! `pipelineCacheUUID` must match, and the driver's own
//! `VkPipelineCacheHeaderVersionOne` must agree. These checks detect accidental
//! corruption and stale files. Callers must establish that any accepted opaque
//! payload came from the driver. Failed checks report a [`Rejected`] reason.
//!
//! Loading and saving are O(n) time and memory in the blob's size n, which is
//! capped at [`MAX_BLOB`]. Identity checks are O(1).

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ash::vk;

use crate::Error;

/// Our own header's magic bytes.
const MAGIC: [u8; 8] = *b"NWPCACHE";
/// Bumped whenever the layout below changes.
pub const FORMAT_VERSION: u32 = 1;
/// Magic, format version, vendor, device, driver, `pipelineCacheUUID`,
/// payload length and checksum, all little-endian.
pub(crate) const HEADER: usize = 8 + 4 + 4 + 4 + 4 + vk::UUID_SIZE + 8 + 8;
/// Offsets of the stored vendor, device, driver and `pipelineCacheUUID`.
pub(crate) const VENDOR_AT: usize = 12;
pub(crate) const DEVICE_AT: usize = 16;
pub(crate) const DRIVER_AT: usize = 20;
pub(crate) const UUID_AT: usize = 24;
const LENGTH_AT: usize = UUID_AT + vk::UUID_SIZE;
/// Where the checksum is stored. It covers every byte before it and the
/// payload after it.
const CHECKSUM_AT: usize = HEADER - 8;
/// Maximum total file size, including the wrapper header.
pub const MAX_BLOB: u64 = 256 << 20;
/// `sizeof(VkPipelineCacheHeaderVersionOne)`.
const VULKAN_HEADER: usize = 16 + vk::UUID_SIZE;

/// Why a stored blob was refused. It was never given to the driver.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rejected {
    /// Shorter than our header, or than the payload length it records.
    Truncated,
    /// Larger than [`MAX_BLOB`].
    TooLarge,
    /// Not written by this format.
    Magic,
    /// Written by another version of this format.
    FormatVersion,
    /// Longer than the payload length it records.
    Length,
    /// The bytes changed after they were written.
    Checksum,
    VendorId,
    DeviceId,
    DriverVersion,
    PipelineCacheUuid,
    /// The driver's own header is too short, or not `VK_PIPELINE_CACHE_HEADER_VERSION_ONE`.
    VulkanHeader,
    /// The driver's own header names another vendor, device or cache UUID.
    VulkanHeaderDevice,
}

/// What loading a cache file did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Load {
    /// No file; the in-memory cache was left unchanged.
    Missing,
    /// The blob passed every check and was merged into the cache.
    Warm { bytes: usize },
    /// The blob was refused, and the in-memory cache was left unchanged.
    Refused(Rejected),
}

/// The properties a blob must have been saved with, from the device's
/// `VkPhysicalDeviceProperties`.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Identity {
    pub vendor: u32,
    pub device: u32,
    pub driver: u32,
    pub uuid: [u8; vk::UUID_SIZE],
}

impl Identity {
    pub(crate) fn of(properties: &vk::PhysicalDeviceProperties) -> Self {
        Self {
            vendor: properties.vendor_id,
            device: properties.device_id,
            driver: properties.driver_version,
            uuid: properties.pipeline_cache_uuid,
        }
    }
}

/// 64-bit FNV-1a. It detects accidental corruption; it is not a defense
/// against a deliberately forged file, which could also forge the identity.
fn checksum(parts: [&[u8]; 2]) -> u64 {
    parts
        .iter()
        .flat_map(|part| part.iter())
        .fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

/// Writes the wrapper before the driver payload at offset `HEADER`. O(n).
pub(crate) fn write_header(identity: &Identity, blob: &mut [u8]) {
    let (header, payload) = blob.split_at_mut(HEADER);
    header[..8].copy_from_slice(&MAGIC);
    header[8..VENDOR_AT].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    header[VENDOR_AT..DEVICE_AT].copy_from_slice(&identity.vendor.to_le_bytes());
    header[DEVICE_AT..DRIVER_AT].copy_from_slice(&identity.device.to_le_bytes());
    header[DRIVER_AT..UUID_AT].copy_from_slice(&identity.driver.to_le_bytes());
    header[UUID_AT..LENGTH_AT].copy_from_slice(&identity.uuid);
    header[LENGTH_AT..CHECKSUM_AT].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    let sum = checksum([&header[..CHECKSUM_AT], payload]);
    header[CHECKSUM_AT..].copy_from_slice(&sum.to_le_bytes());
}

#[cfg(test)]
pub(crate) fn encode(identity: &Identity, payload: &[u8]) -> Vec<u8> {
    let mut blob = vec![0; HEADER];
    blob.extend_from_slice(payload);
    write_header(identity, &mut blob);
    blob
}

/// Returns the driver blob inside `blob` if every check passes. O(n).
///
/// Structure (magic, version, length, checksum) is checked before identity, so
/// a corrupted identity byte is reported as [`Rejected::Checksum`] and only a
/// blob that is intact but from another device or driver as a mismatch.
pub(crate) fn decode<'a>(identity: &Identity, blob: &'a [u8]) -> Result<&'a [u8], Rejected> {
    if blob.len() < HEADER {
        return Err(Rejected::Truncated);
    }
    if blob[..8] != MAGIC {
        return Err(Rejected::Magic);
    }
    if u32_at(blob, 8) != FORMAT_VERSION {
        return Err(Rejected::FormatVersion);
    }
    let payload = &blob[HEADER..];
    let length = u64_at(blob, LENGTH_AT);
    match (payload.len() as u64).cmp(&length) {
        std::cmp::Ordering::Less => return Err(Rejected::Truncated),
        std::cmp::Ordering::Greater => return Err(Rejected::Length),
        std::cmp::Ordering::Equal => {}
    }
    if checksum([&blob[..CHECKSUM_AT], payload]) != u64_at(blob, CHECKSUM_AT) {
        return Err(Rejected::Checksum);
    }
    if u32_at(blob, VENDOR_AT) != identity.vendor {
        return Err(Rejected::VendorId);
    }
    if u32_at(blob, DEVICE_AT) != identity.device {
        return Err(Rejected::DeviceId);
    }
    if u32_at(blob, DRIVER_AT) != identity.driver {
        return Err(Rejected::DriverVersion);
    }
    if blob[UUID_AT..LENGTH_AT] != identity.uuid {
        return Err(Rejected::PipelineCacheUuid);
    }
    check_vulkan_header(identity, payload)?;
    Ok(payload)
}

/// Checks the driver's own header, `VkPipelineCacheHeaderVersionOne`, which
/// the Vulkan specification requires at the start of `vkGetPipelineCacheData`
/// output (chapter "Pipelines", section "Retrieving Pipeline Cache Data"; see
/// also the `VkPipelineCacheHeaderVersionOne` reference page). Its fields are
/// `headerSize`, `headerVersion`, `vendorID` and `deviceID` (each a 32-bit
/// unsigned integer, written least significant byte first), then
/// `pipelineCacheUUID`. `VUID-VkPipelineCacheHeaderVersionOne-headerSize-04967`
/// requires `headerSize` to be exactly 32 for this version; a different layout
/// would come with a different `headerVersion`, which is refused.
pub(crate) fn check_vulkan_header(identity: &Identity, payload: &[u8]) -> Result<(), Rejected> {
    if payload.len() < VULKAN_HEADER {
        return Err(Rejected::VulkanHeader);
    }
    let size = u32_at(payload, 0) as usize;
    let version = u32_at(payload, 4);
    if size != VULKAN_HEADER || version != vk::PipelineCacheHeaderVersion::ONE.as_raw() as u32 {
        return Err(Rejected::VulkanHeader);
    }
    if u32_at(payload, 8) != identity.vendor
        || u32_at(payload, 12) != identity.device
        || payload[16..VULKAN_HEADER] != identity.uuid
    {
        return Err(Rejected::VulkanHeaderDevice);
    }
    Ok(())
}

/// Reject an oversized driver export before allocating its buffer.
pub(crate) fn checked_save_size(payload_size: usize) -> Result<usize, Error> {
    if payload_size > MAX_BLOB as usize - HEADER {
        return Err(Error::CacheFile(io::ErrorKind::FileTooLarge));
    }
    if payload_size < VULKAN_HEADER {
        return Err(Error::CacheFile(io::ErrorKind::InvalidData));
    }
    Ok(HEADER + payload_size)
}

fn io_error(error: io::Error) -> Error {
    Error::CacheFile(error.kind())
}

/// Reads and checks the cache file at `path`, returning the driver blob. A
/// missing file is `Ok(None)`.
pub(crate) fn read(
    identity: &Identity,
    path: &Path,
) -> Result<Option<Result<Vec<u8>, Rejected>>, Error> {
    read_capped(identity, path, MAX_BLOB)
}

fn read_capped(
    identity: &Identity,
    path: &Path,
    cap: u64,
) -> Result<Option<Result<Vec<u8>, Rejected>>, Error> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error)),
    };
    let mut blob = Vec::new();
    // One byte past the cap tells an oversized file apart without reading it all.
    file.take(cap + 1)
        .read_to_end(&mut blob)
        .map_err(io_error)?;
    if blob.len() as u64 > cap {
        return Ok(Some(Err(Rejected::TooLarge)));
    }
    if let Err(reason) = decode(identity, &blob) {
        return Ok(Some(Err(reason)));
    }
    blob.drain(..HEADER);
    Ok(Some(Ok(blob)))
}

/// Makes each temporary name unique within the process; the process id makes
/// it unique between processes.
static TEMPORARY: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub(crate) fn scratch(name: &str) -> PathBuf {
    for _ in 0..32 {
        let dir = std::env::temp_dir().join(format!(
            "nw-pipeline-cache-{}-{name}-{}",
            std::process::id(),
            TEMPORARY.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("could not create cache test directory: {error}"),
        }
    }
    panic!("could not reserve a unique cache test directory");
}

fn temporary_path(path: &Path) -> Result<PathBuf, Error> {
    let mut name = path
        .file_name()
        .ok_or(Error::CacheFile(io::ErrorKind::InvalidInput))?
        .to_os_string();
    let id = TEMPORARY.fetch_add(1, Ordering::Relaxed);
    name.push(format!(".{}.{id}.tmp", std::process::id()));
    Ok(path.with_file_name(name))
}

/// Replaces `path` with `bytes` atomically: the bytes are written and flushed
/// to a new file in the same directory, which is then renamed over `path`. A
/// reader sees the old file or the new one. A failure before replacement
/// leaves the old file in place, and cleanup attempts to remove this
/// operation's temporary file. A process killed before the rename can leave
/// a `<name>.<pid>.<n>.tmp` file behind. O(n).
pub(crate) fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let temporary = temporary_path(path)?;
    write_and_replace(path, &temporary, bytes)
}

fn write_and_replace(path: &Path, temporary: &Path, bytes: &[u8]) -> Result<(), Error> {
    // A collision belongs to another operation. Cleanup starts only after
    // we successfully create our file.
    let mut file = fs::File::create_new(temporary).map_err(io_error)?;
    let result = (|| {
        file.write_all(bytes).map_err(io_error)?;
        file.sync_all().map_err(io_error)?;
        drop(file);
        crate::gpu::injected(crate::gpu::Call::CacheRename)
            .map_err(|_| Error::CacheFile(io::ErrorKind::Other))?;
        fs::rename(temporary, path).map_err(io_error)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(temporary);
        return Err(error);
    }
    // On Unix the rename is only durable once its directory is synced.
    // A sync error occurs after publishing the replacement.
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|error| Error::CacheFileDirectorySync(error.kind()))?;
    }
    Ok(())
}

/// Pipeline creation through one device's cache.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PipelineStats {
    pub created: u32,
    /// Pipelines whose creation feedback was reported at all
    /// (`VK_PIPELINE_CREATION_FEEDBACK_VALID_BIT`). The spec leaves feedback
    /// optional, so hits mean nothing without it.
    pub with_feedback: u32,
    /// Pipelines whose creation feedback reported a hit in our cache
    /// (`VK_PIPELINE_CREATION_FEEDBACK_APPLICATION_PIPELINE_CACHE_HIT_BIT`).
    pub cache_hits: u32,
    /// Host time spent in `vkCreate*Pipelines`, including any layers enabled
    /// on the instance (validation, for [`crate::measure_pipeline_cache`]).
    pub host: Duration,
}

/// One cold and one warm pass over the same authored pipelines.
#[derive(Debug)]
pub struct CacheMeasurement {
    pub cold_load: Load,
    pub cold: PipelineStats,
    pub saved_bytes: usize,
    pub warm_load: Load,
    pub warm: PipelineStats,
    /// Validation warnings and errors from both passes, including teardown.
    pub messages: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{Call, FAULT, Fault};

    fn identity() -> Identity {
        Identity {
            vendor: 0x1234,
            device: 0x5678,
            driver: 0x9abc,
            uuid: [7; vk::UUID_SIZE],
        }
    }

    /// An authored driver blob: a valid version-one header for `identity` and
    /// some opaque bytes.
    fn driver_blob(identity: &Identity) -> Vec<u8> {
        let mut blob = Vec::new();
        blob.extend_from_slice(&(VULKAN_HEADER as u32).to_le_bytes());
        blob.extend_from_slice(&1u32.to_le_bytes());
        blob.extend_from_slice(&identity.vendor.to_le_bytes());
        blob.extend_from_slice(&identity.device.to_le_bytes());
        blob.extend_from_slice(&identity.uuid);
        blob.extend_from_slice(b"authored opaque driver data");
        blob
    }

    #[test]
    fn header_layout_is_fixed() {
        assert_eq!(HEADER, 56);
        assert_eq!(VULKAN_HEADER, 32);
        assert_eq!(vk::PipelineCacheHeaderVersion::ONE.as_raw(), 1);
        let blob = encode(&identity(), &driver_blob(&identity()));
        assert_eq!(&blob[..8], b"NWPCACHE");
        assert_eq!(u32_at(&blob, VENDOR_AT), 0x1234);
        assert_eq!(u32_at(&blob, DEVICE_AT), 0x5678);
        assert_eq!(u32_at(&blob, DRIVER_AT), 0x9abc);
        assert_eq!(blob[UUID_AT..LENGTH_AT], [7; vk::UUID_SIZE]);
        assert_eq!(u64_at(&blob, LENGTH_AT), blob.len() as u64 - HEADER as u64);
    }

    #[test]
    fn intact_blob_round_trips() {
        let payload = driver_blob(&identity());
        let blob = encode(&identity(), &payload);
        assert_eq!(decode(&identity(), &blob), Ok(&payload[..]));
    }

    #[test]
    fn each_identity_field_must_match() {
        let payload = driver_blob(&identity());
        let blob = encode(&identity(), &payload);
        let saved = identity();
        let mut uuid = saved.uuid;
        uuid[15] ^= 1;
        let cases = [
            (Identity { vendor: 1, ..saved }, Rejected::VendorId),
            (Identity { device: 1, ..saved }, Rejected::DeviceId),
            (Identity { driver: 1, ..saved }, Rejected::DriverVersion),
            (Identity { uuid, ..saved }, Rejected::PipelineCacheUuid),
        ];
        for (current, reason) in cases {
            assert_eq!(decode(&current, &blob), Err(reason));
        }
    }

    #[test]
    fn structural_damage_is_refused_with_its_reason() {
        let payload = driver_blob(&identity());
        let blob = encode(&identity(), &payload);
        let decode = |bytes: &[u8]| decode(&identity(), bytes).map(<[u8]>::len);

        assert_eq!(decode(&[]), Err(Rejected::Truncated));
        assert_eq!(decode(&blob[..HEADER - 1]), Err(Rejected::Truncated));
        assert_eq!(decode(&blob[..blob.len() - 1]), Err(Rejected::Truncated));

        let mut longer = blob.clone();
        longer.push(0);
        assert_eq!(decode(&longer), Err(Rejected::Length));

        let mut magic = blob.clone();
        magic[0] ^= 1;
        assert_eq!(decode(&magic), Err(Rejected::Magic));

        let mut version = blob.clone();
        version[8] = 2;
        assert_eq!(decode(&version), Err(Rejected::FormatVersion));

        // Any flipped bit in the identity, length-consistent payload or the
        // checksum itself is corruption, not a device mismatch.
        for at in (12..CHECKSUM_AT).chain(CHECKSUM_AT..blob.len()) {
            if (LENGTH_AT..CHECKSUM_AT).contains(&at) {
                continue; // The length field is covered above.
            }
            let mut flipped = blob.clone();
            flipped[at] ^= 0x10;
            assert_eq!(decode(&flipped), Err(Rejected::Checksum), "byte {at}");
        }
    }

    #[test]
    fn driver_header_is_checked_too() {
        let check =
            |payload: &[u8]| decode(&identity(), &encode(&identity(), payload)).map(<[u8]>::to_vec);
        let good = driver_blob(&identity());

        assert_eq!(
            check(&good[..VULKAN_HEADER - 1]),
            Err(Rejected::VulkanHeader)
        );
        let mut small = good.clone();
        small[0] = 31;
        assert_eq!(check(&small), Err(Rejected::VulkanHeader));
        let mut past_end = good.clone();
        past_end[..4].copy_from_slice(&(good.len() as u32 + 1).to_le_bytes());
        assert_eq!(check(&past_end), Err(Rejected::VulkanHeader));
        let mut version = good.clone();
        version[4] = 2;
        assert_eq!(check(&version), Err(Rejected::VulkanHeader));
        // Version one's header is exactly 32 bytes, even when more data fits.
        let mut longer = good.clone();
        longer[..4].copy_from_slice(&(good.len() as u32).to_le_bytes());
        assert_eq!(check(&longer), Err(Rejected::VulkanHeader));
        assert_eq!(check(&good), Ok(good.clone()));

        for at in [8, 12, 16, 31] {
            let mut other = good.clone();
            other[at] ^= 1;
            assert_eq!(
                check(&other),
                Err(Rejected::VulkanHeaderDevice),
                "byte {at}"
            );
        }
    }

    #[test]
    fn files_are_read_checked_and_replaced() {
        let dir = scratch("files");
        let path = dir.join("cache.bin");
        assert_eq!(read(&identity(), &path), Ok(None));

        let payload = driver_blob(&identity());
        write_atomically(&path, &encode(&identity(), &payload)).unwrap();
        assert_eq!(read(&identity(), &path), Ok(Some(Ok(payload.clone()))));

        let mut other = identity();
        other.driver += 1;
        assert_eq!(read(&other, &path), Ok(Some(Err(Rejected::DriverVersion))));
        // The next save replaces the refused blob.
        let replacement = driver_blob(&other);
        write_atomically(&path, &encode(&other, &replacement)).unwrap();
        assert_eq!(read(&other, &path), Ok(Some(Ok(replacement))));

        let size = fs::metadata(&path).unwrap().len();
        let capped = |cap| read_capped(&other, &path, cap).map(|r| r.map(|r| r.map(|_| ())));
        assert_eq!(capped(size), Ok(Some(Ok(()))));
        assert_eq!(capped(size - 1), Ok(Some(Err(Rejected::TooLarge))));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_save_keeps_the_old_file_and_leaves_no_temporary() {
        let dir = scratch("atomic");
        let path = dir.join("cache.bin");
        let old = encode(&identity(), &driver_blob(&identity()));
        write_atomically(&path, &old).unwrap();

        let mut other = identity();
        other.device += 1;
        let new = encode(&other, &driver_blob(&other));
        FAULT.set(Some(Fault::Call(
            Call::CacheRename,
            vk::Result::ERROR_UNKNOWN,
        )));
        let result = write_atomically(&path, &new);
        assert_eq!(FAULT.get(), None, "the rename was never reached");
        assert_eq!(result, Err(Error::CacheFile(io::ErrorKind::Other)));
        assert_eq!(fs::read(&path).unwrap(), old);
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["cache.bin"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn colliding_temporary_file_is_never_removed() {
        let dir = scratch("collision");
        let path = dir.join("cache.bin");
        let temporary = dir.join("foreign.tmp");
        fs::write(&path, b"old cache").unwrap();
        fs::write(&temporary, b"other writer's data").unwrap();
        assert_eq!(
            write_and_replace(&path, &temporary, b"replacement"),
            Err(Error::CacheFile(io::ErrorKind::AlreadyExists))
        );
        assert_eq!(fs::read(&path).unwrap(), b"old cache");
        assert_eq!(fs::read(&temporary).unwrap(), b"other writer's data");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn export_allocation_is_bounded_including_the_wrapper() {
        assert_eq!(
            checked_save_size(VULKAN_HEADER - 1),
            Err(Error::CacheFile(io::ErrorKind::InvalidData))
        );
        let cap = MAX_BLOB as usize;
        assert_eq!(checked_save_size(cap - HEADER), Ok(cap));
        for size in [cap - HEADER + 1, usize::MAX] {
            assert_eq!(
                checked_save_size(size),
                Err(Error::CacheFile(io::ErrorKind::FileTooLarge))
            );
        }
    }

    #[test]
    fn a_path_without_a_file_name_is_refused() {
        assert_eq!(
            write_atomically(Path::new(".."), b"x"),
            Err(Error::CacheFile(io::ErrorKind::InvalidInput))
        );
    }

    /// Writers and readers race on one file. Every read must see a whole blob
    /// from one writer, never a torn one.
    #[test]
    fn concurrent_saves_and_loads_never_tear() {
        let dir = scratch("race");
        let path = dir.join("cache.bin");
        let identities: Vec<_> = (0..4u32)
            .map(|n| Identity {
                driver: n,
                ..identity()
            })
            .collect();
        // Different lengths, so a mix of two blobs can't pass the checks.
        let blobs: Vec<_> = identities
            .iter()
            .map(|identity| {
                let mut payload = driver_blob(identity);
                payload.resize(
                    payload.len() + 4096 * identity.driver as usize,
                    identity.driver as u8,
                );
                encode(identity, &payload)
            })
            .collect();
        write_atomically(&path, &blobs[0]).unwrap();
        let saved = AtomicU64::new(0);
        let decoded = AtomicU64::new(0);
        std::thread::scope(|scope| {
            for blob in &blobs {
                let (path, saved) = (&path, &saved);
                scope.spawn(move || {
                    for _ in 0..8 {
                        // Windows may refuse a rename while another one is in
                        // progress. That is an error, never a torn file.
                        if write_atomically(path, blob).is_ok() {
                            saved.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
            for _ in 0..2 {
                scope.spawn(|| {
                    for _ in 0..16 {
                        let Ok(bytes) = fs::read(&path) else {
                            continue;
                        };
                        assert!(
                            identities.iter().any(|i| decode(i, &bytes).is_ok()),
                            "torn read of {} bytes",
                            bytes.len()
                        );
                        decoded.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        assert!(saved.into_inner() > 0, "no save succeeded");
        assert!(decoded.into_inner() > 0, "no read decoded");
        let last = fs::read(&path).unwrap();
        assert!(identities.iter().any(|i| decode(i, &last).is_ok()));
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["cache.bin"]);
        fs::remove_dir_all(dir).unwrap();
    }
}
