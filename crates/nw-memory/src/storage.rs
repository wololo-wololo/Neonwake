use super::{Backend, Error, Protection, exclusive, host, shared};
use std::sync::{Arc, RwLock};
#[cfg(test)]
thread_local! { pub(crate) static FAIL: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") }; }
#[cfg(test)]
thread_local! { pub(crate) static ALLOCATION_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
fn failure(point: &str) -> Result<(), Error> {
    #[cfg(test)]
    if FAIL.with(|f| f.get() == point) {
        return Err(Error::Host(-123));
    }
    let _ = point;
    Ok(())
}
pub enum Storage {
    Host(nw_host::Backing),
    Model(Arc<RwLock<Vec<u8>>>),
}
/// A mapped range. Offsets are relative to its start.
pub enum View {
    Host(nw_host::View),
    Model {
        bytes: Arc<RwLock<Vec<u8>>>,
        start: usize,
        protection: Protection,
    },
}
impl Storage {
    pub fn close(self) -> Result<(), Error> {
        let injected = failure("close_storage");
        let result = match self {
            Self::Host(b) => b.close().map_err(host),
            Self::Model(_) => Ok(()),
        };
        result.and(injected)
    }
    pub fn rounded_bytes(&self, logical: usize) -> usize {
        match self {
            Self::Host(b) => b.rounded_bytes(),
            Self::Model(_) => logical,
        }
    }
    pub fn new(size: usize, backend: Backend) -> Result<Self, Error> {
        #[cfg(test)]
        ALLOCATION_ATTEMPTS.with(|n| n.set(n.get() + 1));
        failure("allocate")?;
        match backend {
            Backend::Host => Ok(Self::Host(nw_host::Backing::new(size).map_err(host)?)),
            Backend::Model => {
                let mut data = Vec::new();
                data.try_reserve_exact(size).map_err(|_| Error::Capacity)?;
                data.resize(size, 0);
                Ok(Self::Model(Arc::new(RwLock::new(data))))
            }
        }
    }
    /// A read-write OS window for a device import, never written through.
    /// Model storage has none.
    /// `offset + len` must be within the backing.
    pub fn host_window(&self, offset: usize, len: usize) -> Result<nw_host::HostWindow, Error> {
        failure("host_window")?;
        match self {
            Self::Host(b) => b.host_window(offset, len).map_err(host),
            Self::Model(_) => Err(Error::InvalidOperation),
        }
    }
    /// `offset + len` must be within the backing.
    pub fn view(&self, offset: usize, len: usize, p: Protection) -> Result<View, Error> {
        failure("map")?;
        match self {
            Self::Host(b) => Ok(View::Host(b.view(offset, len, p.host()).map_err(host)?)),
            Self::Model(b) => Ok(View::Model {
                bytes: b.clone(),
                start: offset,
                protection: p,
            }),
        }
    }
}
impl View {
    pub fn close(self) -> Result<(), Error> {
        let injected = failure("close_view");
        let result = match self {
            Self::Host(v) => v.close().map_err(host),
            Self::Model { .. } => Ok(()),
        };
        result.and(injected)
    }
    /// Host address space used. Model views use none.
    pub fn mapped_bytes(&self) -> usize {
        match self {
            Self::Host(v) => v.mapped_bytes(),
            Self::Model { .. } => 0,
        }
    }
    /// The access the view really allows, even after a failed change.
    pub fn protection(&self) -> Protection {
        match self {
            Self::Host(v) => match v.protection() {
                nw_host::Protection::None => Protection::None,
                nw_host::Protection::Read => Protection::Read,
                nw_host::Protection::ReadWrite => Protection::ReadWrite,
            },
            Self::Model { protection, .. } => *protection,
        }
    }
    pub fn protect(&mut self, p: Protection) -> Result<(), Error> {
        failure("protect")?;
        #[cfg(test)]
        if FAIL.with(|f| f.get() == "protect_call") {
            // Act like an OS call that failed partway.
            match self {
                Self::Host(v) => v.protect(nw_host::Protection::None).map_err(host)?,
                Self::Model { protection, .. } => *protection = Protection::None,
            }
            return Err(Error::Host(-124));
        }
        match self {
            Self::Host(v) => v.protect(p.host()).map_err(host),
            Self::Model { protection, .. } => {
                *protection = p;
                Ok(())
            }
        }
    }
    /// An empty copy only checks access, so it never fails at `copy`.
    pub fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), Error> {
        if !out.is_empty() {
            failure("copy")?;
        }
        match self {
            Self::Host(v) => v.read(offset, out).map_err(host),
            Self::Model {
                bytes,
                start,
                protection,
            } => {
                if *protection == Protection::None {
                    return Err(Error::Permission);
                }
                let offset = start + offset;
                out.copy_from_slice(&shared(bytes)?[offset..offset + out.len()]);
                Ok(())
            }
        }
    }
    pub fn write(&self, offset: usize, input: &[u8]) -> Result<(), Error> {
        if !input.is_empty() {
            failure("copy")?;
        }
        match self {
            Self::Host(v) => v.write(offset, input).map_err(host),
            Self::Model {
                bytes,
                start,
                protection,
            } => {
                if *protection != Protection::ReadWrite {
                    return Err(Error::Permission);
                }
                let offset = start + offset;
                exclusive(bytes)?[offset..offset + input.len()].copy_from_slice(input);
                Ok(())
            }
        }
    }
}
