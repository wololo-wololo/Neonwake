//! Relocated process and module parameter envelope admission.
use super::{
    Error, LinkedImage,
    admit::{View, views},
    charge, reserve,
};
use nw_loader::container::{
    dynamic::Relocation,
    parameters::{Kind, MAX_PARAMETER_BYTES, PREFIX_BYTES},
    sparse::Role,
};
use nw_memory::{BackingId, ByteRange, GuestVa, Mapping, Protection};
use std::fmt;

pub(super) const PROCESS_PARAMETERS: u32 = 0x6100_0001;
const MODULE_PARAMETERS: u32 = 0x6100_0002;

/// Why a parameter envelope was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParameterError {
    /// No biased declared range, a size outside 24..=64 KiB or above the
    /// descriptor's memory size, or no single final view and initialized LOAD
    /// extent holding the whole envelope.
    Extent,
    /// The size word could not be read from canonical memory.
    Unreadable,
    /// A relocation overlaps the 24-byte typed prefix.
    RelocatedPrefix,
    /// A relocation straddles the envelope's end.
    Straddle,
    /// A process envelope outside the main module.
    CompanionProcess,
    /// Two envelopes of one kind in one module.
    Duplicate,
}

/// One relocation target inside a parameter envelope. Every admitted
/// relocation writes one 64-bit word.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RelocatedField {
    /// Byte offset from the envelope start; at least 24.
    pub offset: u32,
    /// The raw relocation type.
    pub kind: u32,
}

/// A relocated process or module parameter envelope in canonical storage.
/// Only the raw prefix and the relocated-field list are typed; every other
/// byte stays opaque. Prefix values and protection are those observed at
/// admission. A clone stays bound to the issuing owner.
#[derive(Clone)]
pub struct ParameterRange {
    pub(super) owner: u64,
    module: usize,
    kind: Kind,
    range: ByteRange,
    mapping: Mapping,
    backing: BackingId,
    backing_offset: usize,
    protection: Protection,
    prefix: [u8; PREFIX_BYTES],
    fields: Box<[RelocatedField]>,
}
impl ParameterRange {
    pub(super) fn owner(&self) -> u64 {
        self.owner
    }
    /// The supplied module's position in the plan.
    pub fn module(&self) -> usize {
        self.module
    }
    pub fn kind(&self) -> Kind {
        self.kind
    }
    /// Biased, relocated guest range: `[bias + address, + size)`.
    pub fn range(&self) -> ByteRange {
        self.range
    }
    /// The final view holding the whole envelope.
    pub fn mapping(&self) -> Mapping {
        self.mapping
    }
    /// The canonical backing and the envelope's offset inside it.
    pub fn backing(&self) -> (BackingId, usize) {
        (self.backing, self.backing_offset)
    }
    /// The containing view's actual protection at admission.
    pub fn protection(&self) -> Protection {
        self.protection
    }
    pub fn size(&self) -> u64 {
        self.range.len()
    }
    pub fn raw_magic(&self) -> u32 {
        u32::from_le_bytes([
            self.prefix[8],
            self.prefix[9],
            self.prefix[10],
            self.prefix[11],
        ])
    }
    pub fn raw_revision(&self) -> u32 {
        u32::from_le_bytes([
            self.prefix[12],
            self.prefix[13],
            self.prefix[14],
            self.prefix[15],
        ])
    }
    pub fn raw_sdk_version(&self) -> u64 {
        let mut word = [0; 8];
        word.copy_from_slice(&self.prefix[16..24]);
        u64::from_le_bytes(word)
    }
    /// Relocation targets inside the envelope, by increasing offset.
    pub fn relocated_fields(&self) -> &[RelocatedField] {
        &self.fields
    }
}
impl fmt::Debug for ParameterRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParameterRange")
            .field("kind", &self.kind)
            .field("relocated_fields", &self.fields.len())
            .finish_non_exhaustive()
    }
}

/// Typed parameter ranges, after relocation and sealing. Two O(R) scans
/// per envelope for R relocation records of its module, plus O(V) view
/// lookups. At most one envelope of each kind per module.
pub(super) fn admit_parameters(
    image: &LinkedImage<'_>,
    owner: u64,
    cap: usize,
    workspace: &mut usize,
) -> Result<Vec<ParameterRange>, Error> {
    let plan = image.plan();
    let total = plan
        .modules()
        .iter()
        .flat_map(|m| m.layout().descriptors())
        .filter(|d| matches!(d.kind, PROCESS_PARAMETERS | MODULE_PARAMETERS))
        .count();
    charge(workspace, total * size_of::<ParameterRange>(), cap)?;
    let mut out: Vec<ParameterRange> = reserve(total)?;
    let mut view_list = Vec::new();
    for view in views(image) {
        view_list.push(view?);
    }
    let find_view = |module: usize, start: u64, end: u64| -> Option<&View> {
        view_list.iter().find(|v| {
            let r = v.mapping.range();
            v.module == module
                && r.start().0 <= start
                && end <= r.start().0 + r.len()
                && end <= v.initialized_end
        })
    };
    let refuse = |e| Err(Error::Parameters(e));
    for (m, module) in plan.modules().iter().enumerate() {
        let bias = module.layout().placement().bias;
        for d in module.layout().descriptors() {
            let kind = match d.kind {
                PROCESS_PARAMETERS => Kind::Process,
                MODULE_PARAMETERS => Kind::Module,
                _ => continue,
            };
            if kind == Kind::Process && module.layout().placement().role != Role::Main {
                return refuse(ParameterError::CompanionProcess);
            }
            if out.iter().any(|p| p.module == m && p.kind == kind) {
                return refuse(ParameterError::Duplicate);
            }
            let Some(start) = d
                .memory
                .as_ref()
                .filter(|r| r.start < r.end)
                .map(|r| r.start)
            else {
                return refuse(ParameterError::Extent);
            };
            if d.declared_memory_bytes < PREFIX_BYTES as u64 {
                return refuse(ParameterError::Extent);
            }
            let Some(min_end) = start.checked_add(PREFIX_BYTES as u64) else {
                return refuse(ParameterError::Extent);
            };
            let Some(prefix_view) = find_view(m, start, min_end) else {
                return refuse(ParameterError::Extent);
            };
            // Keep the size and the rest of the prefix in one generation of
            // the final linked mapping, including when its backing is writable.
            let lease = image
                .memory()
                .try_lease_read(prefix_view.mapping)
                .map_err(|_| Error::Parameters(ParameterError::Unreadable))?;
            let mut prefix = [0; PREFIX_BYTES];
            lease
                .read(GuestVa(start), &mut prefix[..8])
                .map_err(|_| Error::Parameters(ParameterError::Unreadable))?;
            let size = u64::from_le_bytes([
                prefix[0], prefix[1], prefix[2], prefix[3], prefix[4], prefix[5], prefix[6],
                prefix[7],
            ]);
            if size < PREFIX_BYTES as u64
                || size > MAX_PARAMETER_BYTES as u64
                || size > d.declared_memory_bytes
            {
                return refuse(ParameterError::Extent);
            }
            // Bounded by the 64 KiB cap and a sub-2^47 placement.
            let end = start + size;
            let Some(view) = find_view(m, start, end) else {
                return refuse(ParameterError::Extent);
            };
            lease
                .read(GuestVa(start + 8), &mut prefix[8..])
                .map_err(|_| Error::Parameters(ParameterError::Unreadable))?;
            drop(lease);
            let relocations = module.metadata().relocations();
            let count =
                relocated_fields(relocations, bias, start, end).map_err(Error::Parameters)?;
            charge(workspace, count * size_of::<RelocatedField>(), cap)?;
            let mut fields = reserve(count)?;
            fields.extend(inside(relocations, bias, start, end).map(|(target, kind)| {
                RelocatedField {
                    offset: (target - start) as u32,
                    kind,
                }
            }));
            fields.sort_unstable_by_key(|f| f.offset);
            out.push(ParameterRange {
                owner,
                module: m,
                kind,
                range: ByteRange::new(GuestVa(start), size).map_err(Error::Memory)?,
                mapping: view.mapping,
                backing: view.backing,
                backing_offset: view.backing_offset
                    + (start - view.mapping.range().start().0) as usize,
                protection: image
                    .memory()
                    .protection(view.mapping)
                    .map_err(Error::Memory)?,
                prefix,
                fields: fields.into_boxed_slice(),
            });
        }
    }
    Ok(out)
}

/// Relocation records whose 64-bit word overlaps `[start, end)`, as biased
/// targets. Relocation targets are in module coordinates; every admitted
/// relocation writes one 64-bit word.
fn inside(
    relocations: &[Relocation],
    bias: u64,
    start: u64,
    end: u64,
) -> impl Iterator<Item = (u64, u32)> + '_ {
    relocations.iter().filter_map(move |r| {
        let target = bias.checked_add(r.target)?;
        (r.kind != 0 && target < end && target.saturating_add(8) > start)
            .then_some((target, r.kind))
    })
}

/// Counts the relocated fields of an envelope, refusing a relocation that
/// overlaps its typed prefix or straddles its end. O(R).
pub(super) fn relocated_fields(
    relocations: &[Relocation],
    bias: u64,
    start: u64,
    end: u64,
) -> Result<usize, ParameterError> {
    let mut count = 0;
    for (target, _) in inside(relocations, bias, start, end) {
        if target < start + PREFIX_BYTES as u64 {
            return Err(ParameterError::RelocatedPrefix);
        }
        if target + 8 > end {
            return Err(ParameterError::Straddle);
        }
        count += 1;
    }
    Ok(count)
}
