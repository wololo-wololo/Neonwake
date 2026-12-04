//! A new local evidence file with cleanup bound to its retained Windows handle.

use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    mem::size_of,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::Win32::{
    Foundation::GENERIC_WRITE,
    Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_INFO, FILE_SHARE_DELETE, FileDispositionInfo,
        SetFileInformationByHandle,
    },
};

/// One exclusively created file. An uncommitted drop tries to delete that file
/// through its live handle, even if its path has since been renamed.
pub struct PendingEvidence {
    file: File,
    committed: bool,
}

impl PendingEvidence {
    pub fn create(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .access_mode(GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_DELETE)
            .open(path)?;
        Ok(Self {
            file,
            committed: false,
        })
    }

    /// Retain the file only after the record is written and synchronized.
    pub fn commit(mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)?;
        self.file.sync_all()?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for PendingEvidence {
    fn drop(&mut self) {
        if !self.committed {
            let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
            // SAFETY: this live file handle was opened with DELETE access,
            // and disposition is the initialized, correctly sized input for
            // FileDispositionInfo. The OS does not retain its address.
            // Only this handle's file is eligible for cleanup.
            unsafe {
                SetFileInformationByHandle(
                    self.file.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const disposition).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                );
            }
        }
    }
}
