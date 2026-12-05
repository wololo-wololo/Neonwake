//! The guest ABI of the memory services over [`Vm`] (#131): argument
//! decoding, the qualified subset, console error codes and the topology
//! edit. See docs/DIRECT_MEMORY.md for each rule's evidence.
//!
//! A rule that public evidence corroborates is implemented exactly. Behaviour
//! that sources contradict, or that nobody measured, is refused: the call
//! stops the session (`UnsupportedProfile`) before any change, and is never
//! answered with a guessed code or a fabricated success.
use super::dispatch::Service;
use super::errno::Errno;
use super::vm::{
    Area, EINVAL, Kind, PAGE, PROT_AUX_READ, PROT_AUX_WRITE, PROT_CPU_EXEC, PROT_CPU_READ,
    PROT_CPU_WRITE, PROT_DEFINED, PROT_MODELLED, Refusal, Refused, Vm, align_up, aligned,
};
use super::{Args, Value, decode};
use crate::Error;
use crate::coordinator::{Coordinator, MemoryPort, Request, Sealed, ServiceAccess};
use nw_memory::GuestVa;

/// Console kernel error codes are this base plus the errno number, returned
/// as a signed 32-bit result.
pub const ERROR_BASE: u32 = 0x8002_0000;
/// Place the mapping exactly at the requested address.
pub const MAP_FIXED: u32 = 0x10;
/// With [`MAP_FIXED`]: fail instead of replacing an existing mapping.
pub const MAP_NO_OVERWRITE: u32 = 0x80;
/// Never merge this mapping with a neighbour.
pub const MAP_NO_COALESCE: u32 = 0x40_0000;
const MAP_QUALIFIED: u32 = MAP_FIXED | MAP_NO_OVERWRITE | MAP_NO_COALESCE;
/// `VirtualQuery` flag: report the next area when `addr` is in a hole.
pub const QUERY_FIND_NEXT: u32 = 1;
/// Bytes of the `VirtualQuery` record.
pub const QUERY_INFO_LEN: u64 = 72;
/// Bytes of a mapping name, terminator included.
pub const NAME_LEN: u32 = 32;
/// Alignments at or above this are refused: sources disagree at 2^31.
const MAX_ALIGNMENT: u64 = 1 << 31;
/// End of the guest user address range for unmapping (exclusive).
const USER_END: u64 = 0x8000_0000_0000;
/// A query address at or above this is EINVAL.
const QUERY_END: u64 = 0x8000_0000_4000;
/// The bits of the `VirtualQuery` flag byte: flexible, direct, committed.
const QUERY_DIRECT_COMMITTED: u8 = 0x12;

/// A call's guest result: a value, or an errno as a console code.
type Answer = Result<u64, Errno>;

fn code(errno: Errno) -> u64 {
    // Sign-extended to 64 bits by the signature's signed 32-bit result.
    u64::from(ERROR_BASE | errno.0 as u32)
}

fn int(args: &Args, i: usize) -> Result<u64, Error> {
    match args.value(i) {
        Some(Value::Unsigned(v)) => Ok(v),
        Some(Value::Signed(v)) => Ok(v as u64),
        _ => Err(Error::Host),
    }
}

/// Whether a memory type is in the qualified set: types whose only effect
/// here is to be stored and reported (canonical memory is coherent). Type 10
/// carries write restrictions and other values are unmeasured.
fn known_type(mtype: u32) -> bool {
    matches!(mtype, 0..=9 | 11 | 12)
}

/// Protection for a map call: bits outside the defined mask are EINVAL; the
/// ACP bits are outside the subset; execute is EINVAL for direct
/// memory and outside the subset for flexible memory. Write implies read.
fn map_prot(prot: u32, direct: bool) -> Refused<u16> {
    if prot & !u32::from(PROT_DEFINED) != 0 {
        return Err(EINVAL);
    }
    let prot = prot as u16;
    if prot & PROT_CPU_EXEC != 0 {
        return Err(if direct { EINVAL } else { Refusal::Unsupported });
    }
    if prot & !PROT_MODELLED != 0 {
        return Err(Refusal::Unsupported);
    }
    Ok(implied(prot))
}
fn implied(mut prot: u16) -> u16 {
    if prot & PROT_CPU_WRITE != 0 {
        prot |= PROT_CPU_READ;
    }
    if prot & PROT_AUX_WRITE != 0 {
        prot |= PROT_AUX_READ;
    }
    prot
}

/// Map flags outside the subset stop the session. Returns (fixed,
/// no_overwrite, no_coalesce).
fn map_flags(flags: u32) -> Refused<(bool, bool, bool)> {
    if flags & !MAP_QUALIFIED != 0 {
        return Err(Refusal::Unsupported);
    }
    Ok((
        flags & MAP_FIXED != 0,
        flags & MAP_NO_OVERWRITE != 0,
        flags & MAP_NO_COALESCE != 0,
    ))
}

/// Alignment of a request: 0 is [`PAGE`]; otherwise a power of two and a
/// whole number of pages (else EINVAL), below 2^31 (else outside the subset).
fn alignment(value: u64) -> Refused<u64> {
    match value {
        0 => Ok(PAGE),
        a if !a.is_power_of_two() || !aligned(a, PAGE) => Err(EINVAL),
        a if a >= MAX_ALIGNMENT => Err(Refusal::Unsupported),
        a => Ok(a),
    }
}

/// Where a map or reservation goes. `hint` is the caller's `*addr`. A fixed
/// request needs a nonzero, page and alignment-aligned address (zero and an
/// unaligned page are EINVAL; alignment beyond a page is unmeasured). An
/// unfixed request with a nonzero hint is outside the subset (sources
/// conflict on moving vs refusing); with zero the arena's lowest hole is
/// used. `strict_hint`: an unaligned hint is EINVAL even unfixed.
fn placement(hint: u64, fixed: bool, align: u64, strict_hint: bool) -> Refused<Option<u64>> {
    if !aligned(hint, PAGE) {
        return Err(if fixed || strict_hint {
            EINVAL
        } else {
            Refusal::Unsupported
        });
    }
    if fixed {
        // EINVAL for newer SDKs, placed anywhere for older ones: the
        // answer depends on a version this provider does not know.
        if hint == 0 {
            return Err(Refusal::Unsupported);
        }
        if !aligned(hint, align) {
            return Err(Refusal::Unsupported);
        }
        return Ok(Some(hint));
    }
    if hint != 0 {
        return Err(Refusal::Unsupported);
    }
    Ok(None)
}

/// The page range of `[addr, addr + len)`: start rounded down, end rounded
/// up. A range that wraps is EINVAL.
fn pages(addr: u64, len: u64) -> Refused<(u64, u64)> {
    let end = addr.checked_add(len).and_then(|e| align_up(e, PAGE));
    Ok((addr & !(PAGE - 1), end.ok_or(EINVAL)?))
}

/// Reads the 8-byte address a caller passes by pointer. The console library
/// dereferences it in the caller, so an unreadable pointer is a guest fault
/// that stops the session, never a returned code.
fn load(access: &mut ServiceAccess<'_, impl MemoryPort>, at: u64) -> Result<u64, Error> {
    let mut word = [0; 8];
    access.read(GuestVa(at), &mut word)?;
    Ok(u64::from_le_bytes(word))
}

/// What a call does after its checks.
enum Plan {
    Answer(Answer),
    /// Apply the change (in a topology edit when it touches an alias), then
    /// write `out`, then answer 0.
    Change {
        change: super::vm::Change,
        out: Option<(u64, u64)>,
    },
}

impl Service {
    /// Whether this service is a memory service served by [`serve`].
    pub(super) fn is_memory(self) -> bool {
        matches!(
            self,
            Self::DirectAllocate
                | Self::DirectAllocateMain
                | Self::DirectRelease
                | Self::DirectSize
                | Self::VirtualReserve
                | Self::DirectMap
                | Self::DirectMapTyped
                | Self::FlexibleMap
                | Self::FlexibleMapNamed
                | Self::MemoryUnmap
                | Self::MemoryProtect
                | Self::MemoryTypeProtect
                | Self::VirtualQuery
        )
    }
}

/// Serves one memory-service import of a sealed epoch and returns its RAX.
/// Every guest check runs before any change; a topology change runs as one
/// [`Coordinator::edit_service`] transaction; an output is checked before
/// the change and written after it. `Err` ends the session: a host failure,
/// a guest pointer fault, a refusal of behaviour outside the subset
/// (`UnsupportedProfile`, `Limit`), or `Busy` when another owner holds
/// memory the change needs (no canonical change; the session driver then
/// ends the coordinator with `Busy`).
/// O(log N + k) planning for N areas and k touched, plus the edit's
/// O(M log M) refreeze for M mappings.
pub(super) fn serve<P: MemoryPort + 'static>(
    vm: &mut Vm,
    coordinator: &Coordinator<P>,
    sealed: &mut Sealed,
    service: Service,
    request: &Request,
) -> Result<u64, Error> {
    coordinator.check_memory(vm.memory())?;
    let signature = service.signature();
    let args = coordinator
        .service(sealed, |access| decode(access, &signature, request))?
        // Integers cannot fault; the only pointer argument is a name, and
        // an unreadable or overlong name is outside the subset.
        .map_err(|_| Error::UnsupportedProfile)?;
    let plan = match plan(vm, coordinator, sealed, service, &args)? {
        Ok(plan) => plan,
        Err(Refusal::Guest(errno)) => Plan::Answer(Err(errno)),
        Err(refusal) => return Err(stop(refusal)),
    };
    match plan {
        Plan::Answer(answer) => Ok(answer.unwrap_or_else(code)),
        Plan::Change { change, out } => {
            // Foreign mappings in the arena or a full table stop the
            // session; the output stays writable through the change, so one
            // the change touches is refused rather than undone afterwards.
            let refused = match vm.audit(Some(&change)) {
                Err(error) => Some(Error::Memory(error)),
                Ok(Err(refusal)) => Some(stop(refusal)),
                Ok(Ok(())) => out.and_then(|(at, _)| {
                    match coordinator.service(sealed, |access| access.check(GuestVa(at), 8, true)) {
                        Err(error) => Some(error),
                        Ok(()) => vm
                            .touches(&change, at, at.saturating_add(8))
                            .then_some(Error::UnsupportedProfile),
                    }
                }),
            };
            if let Some(error) = refused {
                // The session ends; still free a backing made for the change.
                let _ = vm.abandon(change);
                return Err(error);
            }
            // A refusal from `apply` made no canonical change and freed its
            // backing, so the edit itself ends cleanly and refreezes. `Busy`
            // (another owner holds the memory) cannot be answered to the
            // guest and no caller retries a call, so the session driver
            // still stops and the coordinator ends failed with `Busy`, a
            // typed stop rather than a failed edit.
            let applied = if vm.needs_edit(&change) {
                let mut pending = Some(change);
                let edited = coordinator.edit_service(sealed, |memory| {
                    let change = pending.take().ok_or(Error::Host)?;
                    Ok(vm.apply(memory, change)?)
                });
                match edited {
                    Ok(applied) => applied,
                    Err(error) => {
                        // Refused before the edit ran (`apply` frees its own).
                        if let Some(change) = pending {
                            let _ = vm.abandon(change);
                        }
                        return Err(error);
                    }
                }
            } else {
                let memory = vm.memory().clone();
                vm.apply(&memory, change)?
            };
            applied.map_err(stop)?;
            if let Some((at, value)) = out {
                coordinator.service(sealed, |access| {
                    access.write(GuestVa(at), &value.to_le_bytes())
                })?;
            }
            Ok(0)
        }
    }
}

/// The session error for a refusal that is not a guest error.
fn stop(refusal: Refusal) -> Error {
    match refusal {
        Refusal::Limit => Error::Limit,
        Refusal::Busy => Error::Busy,
        Refusal::Guest(_) | Refusal::Unsupported => Error::UnsupportedProfile,
    }
}

/// The checks and the change of one call. The outer `Err` is a host failure
/// or guest pointer fault; the inner is a refusal before any change.
fn plan<P: MemoryPort + 'static>(
    vm: &mut Vm,
    coordinator: &Coordinator<P>,
    sealed: &mut Sealed,
    service: Service,
    args: &Args,
) -> Result<Refused<Plan>, Error> {
    let a = |i| int(args, i);
    // Reads `*addr` of an in/out address argument, checking it writable.
    let mut slot = |at: u64| {
        coordinator.service(sealed, |access| {
            access.check(GuestVa(at), 8, true)?;
            load(access, at)
        })
    };
    Ok(match service {
        Service::DirectSize => Ok(Plan::Answer(Ok(vm.config().direct_size))),
        Service::DirectAllocate | Service::DirectAllocateMain => {
            let (start, end, len, align, mtype, out) = match service {
                Service::DirectAllocate => (a(0)?, a(1)?, a(2)?, a(3)?, a(4)? as u32, a(5)?),
                _ => (
                    0,
                    vm.config().direct_size,
                    a(0)?,
                    a(1)?,
                    a(2)? as u32,
                    a(3)?,
                ),
            };
            allocate(vm, coordinator, sealed, start, end, len, align, mtype, out)?
        }
        Service::DirectRelease => {
            let (start, len) = (a(0)?, a(1)?);
            if (start as i64) < 0 || !aligned(start, PAGE) || !aligned(len, PAGE) {
                Err(EINVAL)
            } else if len == 0 {
                Err(Refusal::Unsupported)
            } else {
                vm.release(start, len)?.map(|()| Plan::Answer(Ok(0)))
            }
        }
        Service::VirtualReserve => {
            let (at, len, flags, align) = (a(0)?, a(1)?, a(2)? as u32, a(3)?);
            let hint = slot(at)?;
            (|| {
                let (fixed, no_overwrite, no_coalesce) = map_flags(flags)?;
                if len == 0 || !aligned(len, PAGE) {
                    return Err(EINVAL);
                }
                let align = alignment(align)?;
                let target = placement(hint, fixed, align, true)?;
                let area = Area::new(len, Kind::Reserved, 0, 0, no_coalesce);
                let (placed, change) = vm.plan_place(target, area, align, no_overwrite)?;
                Ok(Plan::Change {
                    change,
                    out: Some((at, placed)),
                })
            })()
        }
        Service::DirectMap | Service::DirectMapTyped => {
            let (at, len) = (a(0)?, a(1)?);
            let (mtype, prot, flags, phys, align) = match service {
                Service::DirectMap => (None, a(2)?, a(3)?, a(4)?, a(5)?),
                _ => (Some(a(2)? as u32), a(3)?, a(4)?, a(5)?, a(6)?),
            };
            let hint = slot(at)?;
            (|| {
                let (fixed, no_overwrite, no_coalesce) = map_flags(flags as u32)?;
                if len == 0
                    || !aligned(len, PAGE)
                    || (phys as i64) < 0
                    || !aligned(phys, PAGE)
                    || !aligned(hint, PAGE)
                {
                    return Err(EINVAL);
                }
                let align = alignment(align)?;
                let prot = map_prot(prot as u32, true)?;
                let target = placement(hint, fixed, align, true)?;
                // Pages outside one allocation: EACCES or ENOMEM, unmeasured.
                let (_, allocation) = vm.holding(phys, len).ok_or(Refusal::Unsupported)?;
                let current = allocation.mtype;
                // -1 keeps the type; retyping every alias is unmeasured.
                if mtype.is_some_and(|t| t != u32::MAX && t != current) {
                    return Err(Refusal::Unsupported);
                }
                // A second mapping of mapped pages succeeds on one console
                // report and is EBUSY without an aliasing call in emulators.
                if vm.aliases(phys, len) {
                    return Err(Refusal::Unsupported);
                }
                let area = Area::new(len, Kind::Direct { phys }, prot, current, no_coalesce);
                let (placed, change) = vm.plan_place(target, area, align, no_overwrite)?;
                Ok(Plan::Change {
                    change,
                    out: Some((at, placed)),
                })
            })()
        }
        Service::FlexibleMap | Service::FlexibleMapNamed => {
            let (at, len, prot, flags) = (a(0)?, a(1)?, a(2)? as u32, a(3)? as u32);
            let hint = slot(at)?;
            let planned = (|| {
                let (fixed, no_overwrite, no_coalesce) = map_flags(flags)?;
                if len == 0 || !aligned(len, PAGE) {
                    return Err(EINVAL);
                }
                let prot = map_prot(prot, false)?;
                let target = placement(hint, fixed, PAGE, false)?;
                Ok((target, prot, no_overwrite, no_coalesce))
            })();
            match planned {
                Err(refusal) => Err(refusal),
                Ok((target, prot, no_overwrite, no_coalesce)) => {
                    match vm.plan_flexible(target, len, prot, no_overwrite, no_coalesce)? {
                        Err(refusal) => Err(refusal),
                        Ok((placed, change)) => Ok(Plan::Change {
                            change,
                            out: Some((at, placed)),
                        }),
                    }
                }
            }
        }
        Service::MemoryUnmap => {
            let (addr, len) = (a(0)?, a(1)?);
            (|| {
                if len == 0 || addr < PAGE {
                    return Err(EINVAL);
                }
                let (start, end) = pages(addr, len)?;
                if end > USER_END {
                    return Err(EINVAL);
                }
                let change = vm.plan_unmap(start, end)?;
                Ok(Plan::Change { change, out: None })
            })()
        }
        Service::MemoryProtect | Service::MemoryTypeProtect => {
            let (addr, len) = (a(0)?, a(1)?);
            let (mtype, prot) = match service {
                Service::MemoryProtect => (None, a(2)? as u32),
                _ => (Some(a(2)? as u32), a(3)? as u32),
            };
            (|| {
                let prot = match mtype {
                    // Protect drops undefined bits silently.
                    None => prot & u32::from(PROT_DEFINED),
                    Some(_) if prot & !u32::from(PROT_DEFINED) != 0 => return Err(EINVAL),
                    Some(_) => prot,
                } as u16;
                if let Some(t) = mtype {
                    if t == u32::MAX || t == 127 {
                        return Err(EINVAL);
                    }
                    if !known_type(t) {
                        return Err(Refusal::Unsupported);
                    }
                }
                if prot & !PROT_MODELLED != 0 || len == 0 {
                    // Execute, other agents and empty ranges are unmeasured.
                    return Err(Refusal::Unsupported);
                }
                let (start, end) = pages(addr, len)?;
                let change = vm.plan_protect(start, end, implied(prot), mtype)?;
                Ok(Plan::Change { change, out: None })
            })()
        }
        Service::VirtualQuery => {
            let (addr, flags, info, size) = (a(0)?, a(1)? as u32, a(2)?, a(3)?);
            query(vm, coordinator, sealed, addr, flags, info, size)?
        }
        _ => return Err(Error::Host),
    })
}

/// Direct allocation: EINVAL for negative values, an empty or unaligned
/// length or a bad alignment; a type outside the subset, an empty or
/// zero-ended window or one above the direct size stops (sources conflict);
/// EAGAIN when nothing fits. The output is checked writable first and
/// written before answering; nothing is allocated if it faults.
#[expect(
    clippy::too_many_arguments,
    reason = "matches the 6-argument DirectAllocate guest ABI"
)]
fn allocate<P: MemoryPort + 'static>(
    vm: &mut Vm,
    coordinator: &Coordinator<P>,
    sealed: &mut Sealed,
    start: u64,
    end: u64,
    len: u64,
    align: u64,
    mtype: u32,
    out: u64,
) -> Result<Refused<Plan>, Error> {
    let checked = (|| {
        if [start, end, len].iter().any(|v| (*v as i64) < 0) {
            return Err(EINVAL);
        }
        if len == 0 || !aligned(len, PAGE) {
            return Err(EINVAL);
        }
        let align = alignment(align)?;
        if !known_type(mtype) || end <= start || end > vm.config().direct_size {
            return Err(Refusal::Unsupported);
        }
        Ok(align)
    })();
    let align = match checked {
        Ok(align) => align,
        Err(refusal) => return Ok(Err(refusal)),
    };
    coordinator.service(sealed, |access| access.check(GuestVa(out), 8, true))?;
    let phys = match vm.allocate(start, end, len, align, mtype)? {
        Ok(phys) => phys,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let written = coordinator.service(sealed, |access| {
        access.write(GuestVa(out), &phys.to_le_bytes())
    });
    if let Err(error) = written {
        // The session ends; still return the backing.
        let _ = vm.release(phys, len);
        return Err(error);
    }
    Ok(Ok(Plan::Answer(Ok(0))))
}

/// `VirtualQuery` of a direct mapping: flags other than find-next and
/// addresses at or above the query end are EINVAL; a hole (with nothing
/// above for find-next) is EACCES. Outside the arena, a record size other
/// than 72, a reservation or flexible area (whose reported bits conflict
/// between sources) and an area the console could have merged with a
/// neighbour stop the session.
fn query<P: MemoryPort + 'static>(
    vm: &Vm,
    coordinator: &Coordinator<P>,
    sealed: &mut Sealed,
    addr: u64,
    flags: u32,
    info: u64,
    size: u64,
) -> Result<Refused<Plan>, Error> {
    if flags & !QUERY_FIND_NEXT != 0 || addr >= QUERY_END {
        return Ok(Err(EINVAL));
    }
    if size != QUERY_INFO_LEN || !vm.in_arena(addr, addr + 1) {
        return Ok(Err(Refusal::Unsupported));
    }
    // A hole is only a hole if no other owner mapped into the arena.
    if let Err(refusal) = vm.audit(None)? {
        return Ok(Err(refusal));
    }
    let Some((start, area)) = vm.query(addr, flags & QUERY_FIND_NEXT != 0) else {
        // With find-next, a later area could still lie above the arena.
        return Ok(Err(if flags & QUERY_FIND_NEXT != 0 {
            Refusal::Unsupported
        } else {
            Refusal::Guest(Errno::EACCES)
        }));
    };
    let Kind::Direct { phys } = area.kind else {
        return Ok(Err(Refusal::Unsupported));
    };
    if vm.mergeable(start, area) {
        return Ok(Err(Refusal::Unsupported));
    }
    let mut record = [0u8; QUERY_INFO_LEN as usize];
    record[0..8].copy_from_slice(&start.to_le_bytes());
    record[8..16].copy_from_slice(&(start + area.len).to_le_bytes());
    record[16..24].copy_from_slice(&phys.to_le_bytes());
    record[24..28].copy_from_slice(&u32::from(area.prot).to_le_bytes());
    record[28..32].copy_from_slice(&area.mtype.to_le_bytes());
    record[32] = QUERY_DIRECT_COMMITTED;
    record[33..37].copy_from_slice(b"anon");
    coordinator.service(sealed, |access| {
        access.check(GuestVa(info), record.len(), true)?;
        access.write(GuestVa(info), &record)
    })?;
    Ok(Ok(Plan::Answer(Ok(0))))
}

#[cfg(test)]
#[path = "vm_calls_tests.rs"]
mod tests;
