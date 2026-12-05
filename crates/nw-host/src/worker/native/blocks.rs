//! Canonical section execution with a closed instruction/stop capability.
use super::*;
use crate::{
    Protection,
    native::{Gates, Region, block::Block},
};

struct Piece {
    address: u64,
    len: usize,
    mapped: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fault {
    pub source: u64,
    pub code: u32,
}

/// A separate owner from the private-page probe API. It never exposes a raw
/// process, thread, executable mapping or arbitrary resume operation. The only
/// executable guest bytes are privately constructed `Block`s. Every operand
/// is checked before resume, and every completion is matched to its exact trap.
///
/// Safe alias access is excluded by backing gates while the child runs. On an
/// unconfirmed terminal stop, gates and backing owners are permanently retained.
/// This API grants no GPU ownership; callers must hold their CPU epoch too.
pub struct BlockProcess {
    _bootstrap: bootstrap::Bootstrap,
    process: Process,
    regions: Vec<Region>,
    pieces: Vec<Piece>,
    generation: Option<u64>,
    code: BTreeMap<u64, Vec<u8>>,
    code_pages: std::collections::BTreeSet<u64>,
    active: Option<Gates>,
    failed: bool,
    fault: Option<Fault>,
}

impl BlockProcess {
    /// Full XMM/YMM handoff at a broker stop, preserving x87 and MXCSR.
    pub fn vectors(&mut self) -> io::Result<[[u8; 32]; 16]> {
        if self.failed || self.active.is_some() {
            return Err(invalid());
        }
        self.process.vectors(None)
    }
    pub fn set_vectors(&mut self, vectors: &[[u8; 32]; 16]) -> io::Result<()> {
        if self.failed || self.active.is_some() {
            return Err(invalid());
        }
        self.process.vectors(Some(vectors)).map(|_| ())
    }
    pub fn launch(memory_bytes: usize, timeout: Duration) -> io::Result<Self> {
        let mut bootstrap = bootstrap::Bootstrap::new()?;
        let mut process = Process::launch_mode(bootstrap.path(), &[], memory_bytes, timeout, true)?;
        bootstrap.verify_image(process.image_file.as_ref())?;
        let deadline = Instant::now().checked_add(timeout).ok_or_else(invalid)?;
        let entry = process.image_base.checked_add(4096).ok_or_else(invalid)?;
        loop {
            process.continue_event(DBG_CONTINUE)?;
            match process.wait(deadline)? {
                Stop::Exception {
                    code: 0x80000003,
                    address,
                    first_chance: true,
                } if address == entry => break,
                Stop::Exception {
                    code: 0x80000003,
                    first_chance: true,
                    ..
                } => {}
                _ => return Err(io::Error::other("owned bootstrap did not reach entry")),
            }
        }
        if process.event()?.dwThreadId != process.primary || process.registers()?.rip != entry + 1 {
            return Err(invalid());
        }
        for (&id, handle) in &process.threads {
            if id != process.primary {
                // SAFETY: bootstrap loader threads are owned and stopped by the
                // exact entry event. They stay suspended for the entire guest run.
                if unsafe { SuspendThread(handle.as_raw_handle()) } == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
            }
        }
        initialize_fp(&mut process, timeout)?;
        Ok(Self {
            _bootstrap: bootstrap,
            process,
            regions: Vec::new(),
            pieces: Vec::new(),
            generation: None,
            code: BTreeMap::new(),
            code_pages: std::collections::BTreeSet::new(),
            active: None,
            failed: false,
            fault: None,
        })
    }

    /// Execute a verified block on the canonical sections named by `regions`.
    /// Regions are validated for each run and detached before successful
    /// return. A repeated generation cannot change an outstanding failed setup.
    /// O(M log M) setup for M regions (<=4096), O(M) generation validation and
    /// O(M log M) time/O(M) temporary space to sort gate owners, followed by
    /// O(B) lock operations for B unique backings. The production epoch
    /// wrapper passes at most one backing and two pages, so both costs are
    /// constant there. No canonical payload copies.
    pub fn run(
        &mut self,
        generation: u64,
        regions: &[Region],
        block: &Block,
        mut registers: Registers,
        timeout: Duration,
    ) -> io::Result<Registers> {
        if self.failed || self.active.is_some() || timeout.is_zero() {
            return Err(invalid());
        }
        self.fault = None;
        self.process.event()?;
        if self.process.event()?.dwThreadId != self.process.primary {
            return Err(invalid());
        }
        self.prepare(generation, regions)?;
        if let Some(access) = block.access(&registers.gpr).map_err(|_| invalid())? {
            self.check(access.address, access.len, access.write)?;
        }
        if let Some(bytes) = self.code.get(&block.destination()) {
            if bytes != block.bytes() {
                return Err(invalid());
            }
        } else {
            let address = block.destination();
            let end = address
                .checked_add(block.bytes().len() as u64)
                .ok_or_else(invalid)?;
            let page = address & !65535;
            if end > page + 65536
                || self
                    .code
                    .range(..address)
                    .next_back()
                    .is_some_and(|(&at, bytes)| at + bytes.len() as u64 > address)
                || self
                    .code
                    .range(address..)
                    .next()
                    .is_some_and(|(&at, _)| at < end)
            {
                return Err(invalid());
            }
            let result = (|| {
                if !self.code_pages.contains(&page) {
                    self.process
                        .map_stopped(page, 65536, &[], Permission::ReadExecute)?;
                    self.code_pages.insert(page);
                }
                self.process.append_code(page, address, block.bytes())
            })();
            if let Err(error) = result {
                self.failed = true;
                let _ = self.process.terminate();
                return Err(error);
            }
            self.code
                .insert(block.destination(), block.bytes().to_vec());
        }
        registers.rip = block.destination();
        // Child shared sections are not recorded as private Process::regions.
        // Context installation below uses the already checked logical RSP.
        self.process.set_block_registers(registers)?;
        self.active = Some(Gates::acquire(&self.regions)?);
        let result = self.process.run(timeout).and_then(|stop| {
            let event = self.process.event()?;
            let after = self.process.registers()?;
            if !matches!(stop, Stop::Exception { code: 0x80000003, address, first_chance: true }
                if address == block.trap())
                || event.dwProcessId != self.process.pid
                || event.dwThreadId != self.process.primary
                || after.rip != block.trap() + 1
            {
                if event.dwProcessId == self.process.pid
                    && event.dwThreadId == self.process.primary
                    && let Stop::Exception {
                        address,
                        code,
                        first_chance: true,
                    } = stop
                    && let Some(source) = block.source_at(address)
                {
                    self.fault = Some(Fault { source, code });
                }
                return Err(io::Error::other(
                    "native block did not reach its completion trap",
                ));
            }
            Ok(Registers {
                rip: block.next(),
                ..after
            })
        });
        match result {
            Ok(after) => {
                // Every mapping is revoked before a caller can park, publish a
                // version, free its canonical allocation, or acquire a new CPU.
                self.clear()?;
                self.active.take();
                Ok(after)
            }
            Err(error) => {
                self.failed = true;
                if self.terminate().is_ok() {
                    self.active.take();
                }
                Err(error)
            }
        }
    }

    fn check(&self, address: u64, len: usize, write: bool) -> io::Result<()> {
        let index = self
            .regions
            .partition_point(|r| r.address as u64 <= address);
        let region = index
            .checked_sub(1)
            .and_then(|i| self.regions.get(i))
            .ok_or_else(invalid)?;
        if address
            .checked_add(len as u64)
            .is_none_or(|end| end > region.address as u64 + region.len as u64)
            || region.protection == Protection::None
            || (write && region.protection != Protection::ReadWrite)
        {
            return Err(invalid());
        }
        Ok(())
    }

    fn prepare(&mut self, generation: u64, regions: &[Region]) -> io::Result<()> {
        if regions.len() > MAX_REGIONS {
            return Err(invalid());
        }
        if self.generation == Some(generation) {
            if regions.len() != self.regions.len()
                || regions.iter().zip(&self.regions).any(|(a, b)| {
                    a.address != b.address
                        || a.len != b.len
                        || a.offset != b.offset
                        || a.protection != b.protection
                        || !std::sync::Arc::ptr_eq(&a.backing.0, &b.backing.0)
                })
            {
                return Err(invalid());
            }
            return Ok(());
        }
        let mut next = regions.to_vec();
        next.sort_unstable_by_key(|r| r.address);
        let mut end = 0;
        for r in &next {
            if r.address == 0
                || r.address < end
                || r.len == 0
                || r.address % 4096 != 0
                || r.len % 4096 != 0
                || r.offset % 4096 != 0
                || r.address.checked_add(r.len).is_none_or(|end| end > 1 << 47)
                || r.offset
                    .checked_add(r.len)
                    .is_none_or(|end| end > r.backing.rounded_bytes())
                || r.protection == Protection::None
            {
                return Err(invalid());
            }
            end = r.address + r.len;
        }
        self.clear()?;
        self.regions = next;
        if let Err(error) = self.place() {
            self.failed = true;
            let _ = self.process.terminate();
            return Err(error);
        }
        self.generation = Some(generation);
        Ok(())
    }

    fn place(&mut self) -> io::Result<()> {
        let handle = self.process.child.process.as_raw_handle();
        let mut first = 0;
        while first < self.regions.len() {
            let start = self.regions[first].address / 65536 * 65536;
            let mut end =
                (self.regions[first].address + self.regions[first].len).next_multiple_of(65536);
            let mut last = first + 1;
            while last < self.regions.len() && self.regions[last].address < end {
                end = (self.regions[last].address + self.regions[last].len).next_multiple_of(65536);
                last += 1;
            }
            // SAFETY: this live owned child handle has VM_OPERATION rights.
            // Exact reservation cannot replace existing memory, including code.
            let p = unsafe {
                VirtualAlloc2(
                    handle,
                    start as *const _,
                    end - start,
                    MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
                    PAGE_NOACCESS,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if p.is_null() {
                return Err(io::Error::last_os_error());
            }
            self.pieces.push(Piece {
                address: p as u64,
                len: end - start,
                mapped: false,
            });
            if p as usize != start {
                return Err(invalid());
            }
            for index in first..last {
                let address = self.regions[index].address as u64;
                let len = self.regions[index].len;
                if self.pieces.last().expect("reserved tail").address != address {
                    self.split(address)?;
                }
                if address + (len as u64) < end as u64 {
                    self.split(address + len as u64)?;
                }
                let piece = self
                    .pieces
                    .iter_mut()
                    .rev()
                    .find(|p| p.address == address)
                    .expect("owned piece");
                let r = &self.regions[index];
                // SAFETY: the retained backing owns this section handle; its
                // aligned extent was checked before mutation. The exact owned
                // child placeholder is replaced, never any foreign mapping.
                // Child is stopped, cannot access data until gates are held.
                let view = unsafe {
                    MapViewOfFile3(
                        r.backing.0.handle,
                        handle,
                        address as *const _,
                        r.offset as u64,
                        len,
                        MEM_REPLACE_PLACEHOLDER,
                        if r.protection == Protection::ReadWrite {
                            PAGE_READWRITE
                        } else {
                            PAGE_READONLY
                        },
                        std::ptr::null_mut(),
                        0,
                    )
                    .Value
                };
                if view.is_null() {
                    return Err(io::Error::last_os_error());
                }
                piece.mapped = true;
                if view as u64 != address {
                    return Err(invalid());
                }
            }
            first = last;
        }
        Ok(())
    }

    fn split(&mut self, at: u64) -> io::Result<()> {
        let tail = self.pieces.last_mut().ok_or_else(invalid)?;
        let len = usize::try_from(at.checked_sub(tail.address).ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        if tail.mapped || len == 0 || len >= tail.len || len % 4096 != 0 {
            return Err(invalid());
        }
        // SAFETY: exact owned unaccessed remote placeholder, strict aligned
        // prefix. PRESERVE_PLACEHOLDER splits it without releasing ownership.
        if unsafe {
            VirtualFreeEx(
                self.process.child.process.as_raw_handle(),
                tail.address as *mut _,
                len,
                MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let rest = tail.len - len;
        tail.len = len;
        self.pieces.push(Piece {
            address: at,
            len: rest,
            mapped: false,
        });
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.process.event()?;
        while let Some(piece) = self.pieces.last_mut() {
            let handle = self.process.child.process.as_raw_handle();
            if piece.mapped {
                // SAFETY: child is stopped and no active block owns these views.
                // This exact mapped view belongs to this owner. Preserve its VA.
                if unsafe {
                    UnmapViewOfFile2(
                        handle,
                        MEMORY_MAPPED_VIEW_ADDRESS {
                            Value: piece.address as *mut _,
                        },
                        MEM_PRESERVE_PLACEHOLDER,
                    )
                } == 0
                {
                    self.failed = true;
                    return Err(io::Error::last_os_error());
                }
                piece.mapped = false;
            }
            // SAFETY: owned unmapped placeholder restored above or never mapped.
            if unsafe { VirtualFreeEx(handle, piece.address as *mut _, 0, MEM_RELEASE) } == 0 {
                self.failed = true;
                return Err(io::Error::last_os_error());
            }
            self.pieces.pop();
        }
        self.regions.clear();
        self.generation = None;
        Ok(())
    }

    pub fn terminate(&mut self) -> io::Result<()> {
        self.failed = true;
        self.process.terminate()?;
        crate::failure("native_confirm")?;
        self.process.image_file.take();
        self.active.take();
        Ok(())
    }
    pub fn fault(&self) -> Option<Fault> {
        self.fault
    }
}

fn initialize_fp(process: &mut Process, timeout: Duration) -> io::Result<()> {
    // Authored helper, never title bytes. Neither allocation is shared; source
    // images colliding with them are refused by exact mapping placement.
    const CODE: u64 = 0x0000_7e00_0000_0000;
    const STACK: u64 = CODE + 65536;
    let mut bytes = vec![0xdb, 0xe3]; // FNINIT
    if std::is_x86_feature_detected!("avx") {
        bytes.extend_from_slice(&[0xc5, 0xfc, 0x77]); // VZEROALL
    } else {
        for index in 0..16u8 {
            bytes.push(0x66);
            if index >= 8 {
                bytes.push(0x45);
            }
            bytes.extend_from_slice(&[0x0f, 0xef, 0xc0 | ((index & 7) << 3) | (index & 7)]);
        }
    }
    bytes.extend_from_slice(&[0x0f, 0xae, 0x15, 1, 0, 0, 0, 0xcc, 0x80, 0x1f, 0, 0]);
    let trap = CODE + bytes.len() as u64 - 5;
    process.map(CODE, 4096, &bytes, Permission::ReadExecute)?;
    process.map(STACK, 4096, &[], Permission::ReadWrite)?;
    let mut registers = Registers {
        rip: CODE,
        flags: 2,
        ..Registers::default()
    };
    registers.gpr[4] = STACK + 0xff0;
    process.set_registers(registers)?;
    if !matches!(process.run(timeout)?, Stop::Exception { code: 0x80000003, address, first_chance: true }
        if address == trap)
        || process.registers()?.rip != trap + 1
    {
        return Err(io::Error::other("native FP initialization failed"));
    }
    Ok(())
}
impl Drop for BlockProcess {
    fn drop(&mut self) {
        if self.terminate().is_err()
            && let Some(gates) = self.active.take()
        {
            // Unconfirmed raw users may still access section bytes. Retaining
            // these Arc owners and their native=true gates excludes safe aliases
            // forever, including after this caller releases its CPU epoch.
            std::mem::forget(gates);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replacing_vectors_preserves_legacy_fp_control_state() {
        let mut process = BlockProcess::launch(512 << 20, Duration::from_secs(10)).unwrap();
        let thread = process.process.threads[&process.process.primary].as_raw_handle();
        let mut context = AlignedContext(CONTEXT {
            ContextFlags: CONTEXT_FLOATING_POINT_AMD64,
            ..CONTEXT::default()
        });
        // SAFETY: the owned primary thread is suspended at its pending debug
        // event. The aligned, initialized context selects only legacy FP state.
        assert_ne!(unsafe { GetThreadContext(thread, &mut context.0) }, 0);
        context.0.MxCsr = 0x3f80; // masked exceptions, round down
        context.0.Anonymous.FltSave.MxCsr = 0x3f80;
        context.0.Anonymous.FltSave.ControlWord = 0x077f;
        // SAFETY: same stopped thread and queried context, with valid authored
        // rounding modes; all other returned FP state remains unchanged.
        assert_ne!(unsafe { SetThreadContext(thread, &context.0) }, 0);
        let mut replacement = [[0x52; 32]; 16];
        if !std::is_x86_feature_detected!("avx") {
            for vector in &mut replacement {
                vector[16..].fill(0);
            }
        }
        process.set_vectors(&replacement).unwrap();
        assert_eq!(process.vectors().unwrap(), replacement);
        // SAFETY: the same debug stop is still pending, and context remains an
        // aligned writable CONTEXT selecting the legacy FP fields being checked.
        assert_ne!(unsafe { GetThreadContext(thread, &mut context.0) }, 0);
        assert_eq!(context.0.MxCsr, 0x3f80);
        // SAFETY: successful CONTEXT_FLOATING_POINT query initializes FltSave;
        // its control fields contain plain integers with no invalid bit patterns.
        let fp = unsafe { context.0.Anonymous.FltSave };
        assert_eq!(fp.MxCsr, 0x3f80);
        assert_eq!(fp.ControlWord, 0x077f);
        process.terminate().unwrap();
    }

    #[test]
    fn unconfirmed_retirement_keeps_canonical_aliases_gated() {
        let backing = crate::Backing::new(65536).unwrap();
        let view = backing.view(0, 65536, Protection::ReadWrite).unwrap();
        let regions = [Region {
            address: 0x4000000000,
            len: 65536,
            offset: 0,
            backing,
            protection: Protection::ReadWrite,
        }];
        let block = Block::compile(0x4100000000, &[0x48, 0xf7, 0x37], 0x4100000000)
            .unwrap()
            .unwrap();
        let mut process = BlockProcess::launch(512 << 20, Duration::from_secs(10)).unwrap();
        let mut registers = Registers {
            flags: 2,
            ..Registers::default()
        };
        registers.gpr[7] = regions[0].address as u64;
        registers.gpr[4] = registers.gpr[7] + 4096;
        crate::tests::FAIL.with(|f| f.set("native_confirm"));
        let result = process.run(1, &regions, &block, registers, Duration::from_secs(2));
        crate::tests::FAIL.with(|f| f.set(""));
        assert!(result.is_err());
        assert_eq!(
            view.write(0, &[1]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        process.terminate().unwrap();
        view.write(0, &[1]).unwrap();
    }
}
