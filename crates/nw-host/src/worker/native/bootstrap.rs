//! Authored PE32+ bootstrap: one RX section, INT3/UD2 entry, no imports, TLS,
//! callbacks or user-supplied executable code. A read handle denies replacement
//! and writes from verification through child retirement.
use super::*;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::windows::fs::OpenOptionsExt,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_DISPOSITION_INFO, FILE_ID_INFO, FileDispositionInfo, FileIdInfo,
    GetFileInformationByHandleEx, ReOpenFile, SetFileInformationByHandle,
};

static NEXT: AtomicU64 = AtomicU64::new(1);
pub(super) struct Bootstrap {
    file: Option<File>,
    actual_image: Option<File>,
    path: PathBuf,
}
impl Bootstrap {
    pub fn new() -> io::Result<Self> {
        let bytes = image();
        let mut selected = None;
        for _ in 0..64 {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("neonwake-native-{}-{id}.exe", std::process::id()));
            match OpenOptions::new()
                .write(true)
                .access_mode(0x40000000 | 0x10000)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
                        delete(&file);
                        return Err(error);
                    }
                    drop(file);
                    selected = Some(path);
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        let path = selected.ok_or_else(|| io::Error::other("bootstrap file limit"))?;
        let mut this = Self {
            path,
            file: None,
            actual_image: None,
        };
        // FILE_SHARE_READ only: neither writes nor deletion/renaming can occur
        // after this handle opens. Verify after opening to close the write/reopen gap.
        let mut file = OpenOptions::new()
            .read(true)
            .access_mode(0x80000000 | 0x10000)
            .share_mode(1)
            .open(&this.path)?;
        let mut check = [0; 1024];
        if file.metadata()?.len() != bytes.len() as u64 {
            return Err(invalid());
        }
        file.read_exact(&mut check)?;
        if check != bytes {
            return Err(invalid());
        }
        this.file = Some(file);
        Ok(this)
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn verify_image(&mut self, image_handle: Option<&OwnedHandle>) -> io::Result<()> {
        let handle = image_handle.ok_or_else(invalid)?.as_raw_handle();
        let actual = identity(handle)?;
        let expected = identity(self.file.as_ref().ok_or_else(invalid)?.as_raw_handle())?;
        if actual.VolumeSerialNumber != expected.VolumeSerialNumber
            || actual.FileId.Identifier != expected.FileId.Identifier
        {
            return Err(invalid());
        }
        // SAFETY: ReOpenFile names the actual live image handle, not a path.
        // READ plus READ|DELETE sharing denies any writer to that same stream;
        // our original handle separately denies deletion of the file object.
        let raw = unsafe { ReOpenFile(handle, 0x80000000, 1 | 4, 0) };
        if raw == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: ReOpenFile transfers one unique close-managed handle. File
        // assumes exactly that ownership and is retained through retirement.
        let mut file = unsafe { File::from_raw_handle(raw) };
        let mut bytes = [0; 1024];
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(0))?;
        if file.metadata()?.len() != 1024 {
            return Err(invalid());
        }
        file.read_exact(&mut bytes)?;
        if bytes != image() {
            return Err(invalid());
        }
        self.actual_image = Some(file);
        Ok(())
    }
}
impl Drop for Bootstrap {
    fn drop(&mut self) {
        self.actual_image.take();
        if let Some(file) = &self.file {
            delete(file);
        }
        self.file.take();
    }
}
fn identity(handle: windows_sys::Win32::Foundation::HANDLE) -> io::Result<FILE_ID_INFO> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: handle is owned/live at both call sites; FileIdInfo selects this
    // initialized, writable exact-size structure. No path is resolved again.
    if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&raw mut info).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}
fn delete(file: &File) {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: our open requested DELETE access. This marks only the held file
    // object for deletion, never a path replacement or reparse destination.
    let _ = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
}
fn image() -> [u8; 1024] {
    let mut image = [0; 1024];
    image[..2].copy_from_slice(b"MZ");
    image[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    image[0x80..0x84].copy_from_slice(b"PE\0\0");
    for (offset, value) in [
        (0x84, 0x8664u16),
        (0x86, 1),
        (0x94, 240),
        (0x96, 0x23),
        (0x98, 0x20b),
        (0xc0, 6),
        (0xc8, 6),
        (0xdc, 3),
        (0xde, 0x100),
    ] {
        image[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, value) in [
        (0x9c, 512u32),
        (0xa8, 4096),
        (0xac, 4096),
        (0xb8, 4096),
        (0xbc, 512),
        (0xd0, 8192),
        (0xd4, 512),
        (0x104, 16),
        (0x190, 3),
        (0x194, 4096),
        (0x198, 512),
        (0x19c, 512),
        (0x1ac, 0x60000020),
    ] {
        image[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, value) in [
        (0xb0, 0x140000000u64),
        (0xe0, 1 << 20),
        (0xe8, 4096),
        (0xf0, 1 << 20),
        (0xf8, 4096),
    ] {
        image[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    image[0x188..0x18d].copy_from_slice(b".text");
    image[512..515].copy_from_slice(&[0xcc, 0x0f, 0x0b]);
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verified_bootstrap_cannot_be_overwritten_and_actual_image_must_match() {
        let mut first = Bootstrap::new().unwrap();
        let second = Bootstrap::new().unwrap();
        let path = first.path().to_owned();
        assert!(OpenOptions::new().write(true).open(&path).is_err());
        let handle: OwnedHandle = second.file.as_ref().unwrap().try_clone().unwrap().into();
        assert!(first.verify_image(Some(&handle)).is_err());
        assert!(first.verify_image(None).is_err());
        drop(first);
        assert!(!path.exists());
    }
}
