//! Durable host storage for save-data memory (#135).
//!
//! Each user's save-data memory slot is one file under an explicit profile
//! directory the host chooses: `<profile>/save-memory/user-<id>/slot-<n>.nwsm`.
//! No guest byte ever forms part of a host path; the user id and slot are
//! checked integers.
//!
//! The file is a Neonwake container, not the console's own format:
//!
//! | Bytes | Field |
//! | --- | --- |
//! | 8 | magic `NWSAVEM\0` |
//! | 4 | version (1) |
//! | 4 | flags: bit 0 = a parameter record is stored |
//! | 8 | data length (1 to [`MAX_DATA`]) |
//! | [`PARAM_LEN`] | parameter record (zero when bit 0 is clear) |
//! | data length | data |
//! | 4 | CRC-32 (IEEE) of every byte before it |
//!
//! A commit writes the complete new image to a temporary file in the same
//! directory, flushes it to stable storage, renames it over the old file and,
//! on Unix, flushes the directory. A crash or host error at any step leaves
//! the previous complete file or the new complete file, never a mixture. A
//! file that fails any container check loads as [`Load::Broken`]. Provider
//! setup refuses such a slot. The low-level [`SaveStore::commit`] method is
//! an explicit replacement primitive; its caller validates the prior slot.
//!
//! Windows has no portable directory flush: the data is flushed before the
//! rename and NTFS journals the rename itself, but the rename may reach the
//! disk after the call returns. See docs/CONTENT_SAVE_SERVICES.md.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// The parameter record: title 128, subtitle 128, detail 1024, user
/// parameter u32, padding, mtime i64, reserved 32.
pub const PARAM_LEN: usize = 1328;
/// The largest stored data: the 32 MiB bound of the source that has one.
pub const MAX_DATA: u64 = 32 << 20;
const MAGIC: [u8; 8] = *b"NWSAVEM\0";
const VERSION: u32 = 1;
const FLAG_PARAM: u32 = 1;
const HEADER: usize = 24;
const CRC: usize = 4;
/// The subdirectory of the profile that holds save-data memory.
const DIRECTORY: &str = "save-memory";

/// A stored slot as last committed.
#[derive(Debug, PartialEq, Eq)]
pub enum Load {
    /// Nothing was ever committed for this user and slot.
    Absent,
    /// A file exists but fails a container check: wrong magic, version,
    /// flags, length or checksum. It is left as it is.
    Broken,
    /// The committed data and, when one was stored, the parameter record.
    Present {
        data: Vec<u8>,
        param: Option<Box<[u8; PARAM_LEN]>>,
    },
}

/// Which commit step a test stops at, as if the process died there.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Crash {
    /// The temporary file is partly written and not flushed.
    MidWrite,
    /// The temporary file is complete and flushed, not yet renamed.
    BeforeRename,
}

/// The save-data memory store of one profile directory.
#[derive(Debug)]
pub struct SaveStore {
    root: PathBuf,
    /// Unix seconds a commit stamps into the parameter's mtime.
    now: fn() -> i64,
    #[cfg(test)]
    pub(crate) crash: Option<Crash>,
}

/// CRC-32 (IEEE 802.3, reflected, polynomial 0xEDB88320) lookup table.
const TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};
/// Continues a CRC-32 over `bytes`; start with `!0` and finish with `!`.
fn crc_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc = TABLE[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}
/// The CRC-32 of `bytes`. O(n).
pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    !crc_update(!0, bytes)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

impl SaveStore {
    /// A store over `profile`, which must already be a directory. The
    /// stamping clock is the host's wall clock in Unix seconds.
    pub fn open(profile: &Path) -> io::Result<Self> {
        Self::with_clock(profile, unix_now)
    }
    /// [`Self::open`] with an explicit clock, for repeatable tests.
    pub fn with_clock(profile: &Path, now: fn() -> i64) -> io::Result<Self> {
        if !fs::metadata(profile)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "save profile is not a directory",
            ));
        }
        Ok(Self {
            root: profile.join(DIRECTORY),
            now,
            #[cfg(test)]
            crash: None,
        })
    }
    /// The Unix seconds a commit now would stamp.
    pub(crate) fn now(&self) -> i64 {
        (self.now)()
    }
    fn directory(&self, user: u32) -> PathBuf {
        self.root.join(format!("user-{user}"))
    }
    /// The file of `user`'s `slot`.
    pub fn path(&self, user: u32, slot: u32) -> PathBuf {
        self.directory(user).join(format!("slot-{slot}.nwsm"))
    }

    /// Loads `user`'s `slot`. O(n) for an n-byte file; reads at most
    /// [`MAX_DATA`] plus the fixed container bytes, so an oversized file is
    /// [`Load::Broken`] without reading it. A host error other than a missing
    /// file is returned as is.
    pub fn load(&self, user: u32, slot: u32) -> io::Result<Load> {
        let path = self.path(user, slot);
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() => return Ok(Load::Broken),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Load::Absent),
            Err(e) => return Err(e),
        }
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Load::Absent),
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Ok(Load::Broken);
        }
        let len = meta.len();
        let fixed = (HEADER + PARAM_LEN + CRC) as u64;
        if len <= fixed || len - fixed > MAX_DATA {
            return Ok(Load::Broken);
        }
        let mut image = Vec::new();
        image
            .try_reserve_exact(len as usize)
            .map_err(io::Error::other)?;
        Read::take(&mut file, len + 1).read_to_end(&mut image)?;
        Ok(decode(image))
    }

    /// Commits `data` (1 to [`MAX_DATA`] bytes) and the optional parameter
    /// record for `user`'s `slot`, replacing the previous file atomically.
    /// The caller exclusively owns the profile and has accepted the existing
    /// target through [`Self::load`]; this method does not revalidate it.
    /// O(n): one CRC pass and one sequential write of the image. An error
    /// before the rename leaves the previous file as the committed state;
    /// after it (a failed directory flush), the new file is in place but may
    /// not be durable yet. Either way the caller ends the session.
    pub fn commit(
        &self,
        user: u32,
        slot: u32,
        data: &[u8],
        param: Option<&[u8; PARAM_LEN]>,
    ) -> io::Result<()> {
        if data.is_empty() || data.len() as u64 > MAX_DATA {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let mut header = [0u8; HEADER];
        header[..8].copy_from_slice(&MAGIC);
        header[8..12].copy_from_slice(&VERSION.to_le_bytes());
        let flags = if param.is_some() { FLAG_PARAM } else { 0 };
        header[12..16].copy_from_slice(&flags.to_le_bytes());
        header[16..24].copy_from_slice(&(data.len() as u64).to_le_bytes());
        let zero = [0u8; PARAM_LEN];
        let param = param.unwrap_or(&zero);
        let mut crc = !0;
        for part in [&header[..], &param[..], data] {
            crc = crc_update(crc, part);
        }
        let crc = !crc;

        let directory = self.directory(user);
        fs::create_dir_all(&directory)?;
        let target = self.path(user, slot);
        let temporary = target.with_extension("nwsm.tmp");
        {
            // A stale temporary file or symlink from an earlier crash is removed before creating new.
            match fs::remove_file(&temporary) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            file.write_all(&header)?;
            file.write_all(param)?;
            #[cfg(test)]
            if self.crash == Some(Crash::MidWrite) {
                file.write_all(&data[..data.len() / 2])?;
                return Err(io::Error::other("simulated crash"));
            }
            file.write_all(data)?;
            file.write_all(&crc.to_le_bytes())?;
            file.sync_all()?;
        }
        #[cfg(test)]
        if self.crash == Some(Crash::BeforeRename) {
            return Err(io::Error::other("simulated crash"));
        }
        fs::rename(&temporary, &target)?;
        // The slot's directory and its parents are flushed after every
        // rename, not only when this commit created them: an earlier commit
        // may have created them and failed before its own flush.
        sync_directory(&directory)?;
        sync_directory(&self.root)?;
        if let Some(profile) = self.root.parent() {
            sync_directory(profile)?;
        }
        Ok(())
    }
}

/// Makes the rename itself durable where the platform allows it.
#[cfg(unix)]
fn sync_directory(directory: &Path) -> io::Result<()> {
    File::open(directory)?.sync_all()
}
#[cfg(not(unix))]
fn sync_directory(_: &Path) -> io::Result<()> {
    Ok(())
}

/// Checks and splits a whole container image. O(n); the data is moved
/// within the image's own allocation, never copied to a second one.
fn decode(mut image: Vec<u8>) -> Load {
    let fixed = HEADER + PARAM_LEN + CRC;
    if image.len() <= fixed || image[..8] != MAGIC {
        return Load::Broken;
    }
    let word =
        |at: usize| u32::from_le_bytes([image[at], image[at + 1], image[at + 2], image[at + 3]]);
    let mut len = [0u8; 8];
    len.copy_from_slice(&image[16..24]);
    let len = u64::from_le_bytes(len);
    let flags = word(12);
    if word(8) != VERSION
        || flags & !FLAG_PARAM != 0
        || len == 0
        || len > MAX_DATA
        || image.len() as u64 != fixed as u64 + len
    {
        return Load::Broken;
    }
    let body = image.len() - CRC;
    if crc32(&image[..body]) != word(body) {
        return Load::Broken;
    }
    let param = (flags & FLAG_PARAM != 0).then(|| {
        let mut record = Box::new([0u8; PARAM_LEN]);
        record.copy_from_slice(&image[HEADER..HEADER + PARAM_LEN]);
        record
    });
    image.truncate(body);
    image.drain(..HEADER + PARAM_LEN);
    Load::Present { data: image, param }
}

#[cfg(test)]
#[path = "save_store_tests.rs"]
pub(super) mod tests;
