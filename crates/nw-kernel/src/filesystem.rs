use super::*;

struct FileOperation {
    file: Arc<File>,
    services: Services,
}

impl Drop for FileOperation {
    fn drop(&mut self) {
        // Must always be counted, or shutdown would wait forever.
        recover(&self.services.0.state).active_io -= 1;
        self.services.0.idle.notify_all();
    }
}

fn relative(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != ".." && !c.contains(['\\', ':', '\0']))
}
impl Services {
    /// Mount an explicit capability manifest of already-open regular files. There
    /// is no host path traversal at lookup time (including symlink/reparse races).
    pub fn mount_files(&self, name: &str, files: Vec<(String, File)>) -> Result<(), Error> {
        if !relative(name) || name.contains('/') {
            return Err(Error::InvalidPath);
        }
        let mut entries = BTreeMap::new();
        for (path, file) in files {
            if !relative(&path) {
                return Err(Error::InvalidPath);
            }
            if !file.metadata().map_err(host)?.is_file() {
                return Err(Error::UnsupportedService);
            }
            if entries.insert(path, Arc::new(file)).is_some() {
                return Err(Error::AlreadyExists);
            }
        }
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        if s.mounts.contains_key(name) {
            return Err(Error::AlreadyExists);
        }
        s.mounts.insert(name.into(), entries);
        Ok(())
    }
    pub fn open_file(&self, path: &str) -> Result<FileHandle, Error> {
        let path = path.strip_prefix('/').ok_or(Error::InvalidPath)?;
        if !relative(path) {
            return Err(Error::InvalidPath);
        }
        let (mount, name) = path.split_once('/').ok_or(Error::InvalidPath)?;
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        let file = s
            .mounts
            .get(mount)
            .and_then(|m| m.get(name))
            .ok_or(Error::InvalidPath)?
            .clone();
        let id = FileHandle(next()?);
        s.files.insert(id, file);
        Ok(id)
    }
    fn file(&self, id: FileHandle) -> Result<FileOperation, Error> {
        let mut s = lock(&self.0.state)?;
        Self::open(&s)?;
        let file = s.files.get(&id).cloned().ok_or(Error::InvalidHandle)?;
        if s.active_io >= 64 {
            return Err(Error::Busy);
        }
        s.active_io += 1;
        Ok(FileOperation {
            file,
            services: self.clone(),
        })
    }
    pub fn file_len(&self, id: FileHandle) -> Result<u64, Error> {
        Ok(self.file(id)?.file.metadata().map_err(host)?.len())
    }
    pub fn read_at(&self, id: FileHandle, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        if out.len() > 1024 * 1024 {
            return Err(Error::TooLarge);
        }
        offset
            .checked_add(out.len() as u64)
            .ok_or(Error::Overflow)?;
        let file = self.file(id)?;
        loop {
            #[cfg(windows)]
            let result = {
                use std::os::windows::fs::FileExt;
                file.file.seek_read(out, offset)
            };
            #[cfg(unix)]
            let result = {
                use std::os::unix::fs::FileExt;
                file.file.read_at(out, offset)
            };
            match result {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                other => return other.map_err(host),
            }
        }
    }
    /// Open file handles (from `open_file`, not yet closed), for leak
    /// checks by adapters that own handles. O(1).
    pub fn open_files(&self) -> Result<usize, Error> {
        Ok(lock(&self.0.state)?.files.len())
    }
    pub fn close_file(&self, id: FileHandle) -> Result<(), Error> {
        let file = lock(&self.0.state)?
            .files
            .remove(&id)
            .ok_or(Error::InvalidHandle)?;
        drop(file);
        Ok(())
    }
    pub fn unmount(&self, name: &str) -> Result<(), Error> {
        let mount = lock(&self.0.state)?
            .mounts
            .remove(name)
            .ok_or(Error::InvalidPath)?;
        drop(mount);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(std::path::PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "nw-fixture-{}-{}",
                std::process::id(),
                next().unwrap()
            ));
            std::fs::write(&path, b"synthetic-data").unwrap();
            Self(path)
        }
        fn open(&self) -> File {
            File::open(&self.0).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn capability_paths_positional_reads_eof_and_stale_handles() {
        let fixture = Fixture::new();
        let k = Kernel::default();
        let s = k.services();
        s.mount_files("input", vec![("sub/data".into(), fixture.open())])
            .unwrap();
        assert_eq!(s.mount_files("input", vec![]), Err(Error::AlreadyExists));
        for path in [
            "C:/input/sub/data",
            "/input/../data",
            "/input//sub/data",
            "/input/sub/./data",
            "/input/sub/data:stream",
            "/input/sub\\data",
            "/input/sub/data\0",
            "//host/share",
        ] {
            assert_eq!(s.open_file(path), Err(Error::InvalidPath));
        }
        let f = s.open_file("/input/sub/data").unwrap();
        assert_eq!(s.file_len(f), Ok(14));
        let mut bytes = [0; 20];
        assert_eq!(s.read_at(f, 10, &mut bytes), Ok(4));
        assert_eq!(&bytes[..4], b"data");
        assert_eq!(s.read_at(f, 14, &mut bytes), Ok(0));
        assert_eq!(s.read_at(f, 0, &mut []), Ok(0));
        assert_eq!(s.read_at(f, u64::MAX, &mut bytes), Err(Error::Overflow));
        assert_eq!(
            s.read_at(f, 0, &mut vec![0; 1024 * 1024 + 1]),
            Err(Error::TooLarge)
        );
        thread::scope(|scope| {
            for offset in 0..14 {
                let s = &s;
                scope.spawn(move || {
                    let mut byte = [0];
                    assert_eq!(s.read_at(f, offset, &mut byte), Ok(1));
                    assert_eq!(byte[0], b"synthetic-data"[offset as usize]);
                });
            }
        });
        s.unmount("input").unwrap();
        assert_eq!(s.file_len(f), Ok(14));
        s.close_file(f).unwrap();
        assert_eq!(s.file_len(f), Err(Error::InvalidHandle));
        assert_eq!(s.close_file(f), Err(Error::InvalidHandle));
        k.shutdown(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn inflight_io_is_bounded_retained_and_reported_at_shutdown() {
        let fixture = Fixture::new();
        let k = Kernel::default();
        let s = k.services();
        s.mount_files("input", vec![("data".into(), fixture.open())])
            .unwrap();
        let f = s.open_file("/input/data").unwrap();
        let pending: Vec<_> = (0..64).map(|_| s.file(f).unwrap()).collect();
        assert!(matches!(s.file(f), Err(Error::Busy)));
        s.close_file(f).unwrap();
        s.unmount("input").unwrap();
        assert_eq!(pending[0].file.metadata().unwrap().len(), 14);
        assert_eq!(k.shutdown(Duration::ZERO), Err(Error::Timeout));
        assert_eq!(s.0.state.lock().unwrap().active_io, 64);
        drop(pending);
        k.shutdown(Duration::from_secs(5)).unwrap();
        assert_eq!(s.0.state.lock().unwrap().active_io, 0);
    }

    #[test]
    fn host_io_errors_are_not_success_and_hide_paths() {
        let fixture = Fixture::new();
        let k = Kernel::default();
        let s = k.services();
        let write_only = std::fs::OpenOptions::new()
            .write(true)
            .open(&fixture.0)
            .unwrap();
        s.mount_files("input", vec![("data".into(), write_only)])
            .unwrap();
        let f = s.open_file("/input/data").unwrap();
        assert!(matches!(s.read_at(f, 0, &mut [0]), Err(Error::Host(_))));
        assert_eq!(s.0.state.lock().unwrap().active_io, 0);
    }
}
