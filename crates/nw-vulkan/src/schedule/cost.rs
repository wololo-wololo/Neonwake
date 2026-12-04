//! Pure bounded logical allocation estimates shared with the command builder.
//! No payload access, publication reservation or Vulkan allocation.

use super::{Error, GuestDraw, GuestGroups, GuestLaunch, MAX_BINDINGS, MAX_OPERATIONS, Operation};
use std::collections::BTreeMap;

/// One raw-color and one coverage image, charged once for the admitted extent.
pub(super) fn draw_image_bytes(extent: Option<[u32; 2]>) -> Result<usize, Error> {
    match extent {
        None => Ok(0),
        Some([width, height]) => (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(16 + 2))
            .ok_or(Error::Capacity),
    }
}

pub(super) fn include_draw_extent(
    extent: &mut Option<[u32; 2]>,
    scissor: [u32; 4],
) -> Result<(), Error> {
    let size = extent.get_or_insert([1, 1]);
    let [x, y, width, height] = scissor;
    if width != 0 && height != 0 {
        size[0] = size[0].max(x.checked_add(width).ok_or(Error::Invalid)?);
        size[1] = size[1].max(y.checked_add(height).ok_or(Error::Invalid)?);
    }
    Ok(())
}

/// Auxiliary bytes and shared draw images, without payload copies or ownership.
/// The executor uses the same accounting before committing a command's bindings.
#[derive(Clone, Copy, Default)]
pub(crate) struct OperationCost {
    extra: usize,
    extent: Option<[u32; 2]>,
}

impl OperationCost {
    pub(crate) fn compute(control_words: usize, indirect: bool) -> Result<Self, Error> {
        let extra = control_words
            .checked_mul(4)
            .and_then(|bytes| bytes.checked_add(if indirect { 40 } else { 0 }))
            .ok_or(Error::Capacity)?;
        Ok(Self {
            extra,
            extent: None,
        })
    }

    pub(crate) fn draw(
        vertex_words: usize,
        pixel_words: usize,
        mesh_words: usize,
        scissor: [u32; 4],
    ) -> Result<Self, Error> {
        let extra = vertex_words
            .checked_add(pixel_words)
            .and_then(|words| words.checked_add(mesh_words))
            .and_then(|words| words.checked_mul(4))
            .ok_or(Error::Capacity)?;
        let mut extent = None;
        include_draw_extent(&mut extent, scissor)?;
        Ok(Self { extra, extent })
    }

    pub(crate) fn checked_add(self, other: Self) -> Result<Self, Error> {
        let extra = self.extra.checked_add(other.extra).ok_or(Error::Capacity)?;
        let extent = match (self.extent, other.extent) {
            (Some(a), Some(b)) => Some([a[0].max(b[0]), a[1].max(b[1])]),
            (a, b) => a.or(b),
        };
        Ok(Self { extra, extent })
    }

    /// Upload/device/snapshot representations and device/CPU output readbacks.
    /// Logical allocation accounting, not measured OS or VRAM residency.
    pub(crate) fn bytes(self, input: usize, output: usize) -> Result<usize, Error> {
        let images = draw_image_bytes(self.extent)?;
        input
            .checked_mul(3)
            .and_then(|bytes| bytes.checked_add(output.checked_mul(2)?))
            .and_then(|bytes| bytes.checked_add(self.extra)?.checked_add(images))
            .ok_or(Error::Capacity)
    }
}

/// Only referenced side tables are visited, with a bound checked before the scan.
pub(crate) fn operation_cost(
    operations: &[Operation],
    launches: &[GuestLaunch],
    draws: &[GuestDraw],
    walk: Option<(usize, usize)>,
) -> Result<OperationCost, Error> {
    if operations.len() > MAX_OPERATIONS {
        return Err(Error::Capacity);
    }
    operations
        .iter()
        .try_fold(OperationCost::default(), |total, op| {
            let extra = match *op {
                Operation::Draw { arguments, .. } => {
                    64 * 64 * 4 + if arguments.is_some() { 40 } else { 0 }
                }
                Operation::DispatchIndirect { .. } => 40,
                Operation::Guest { launch } => {
                    let launch = launches.get(launch).ok_or(Error::Invalid)?;
                    return total.checked_add(OperationCost::compute(
                        launch.control.len(),
                        matches!(launch.groups, GuestGroups::Indirect(_)),
                    )?);
                }
                Operation::GuestDraw { draw } => {
                    let draw = draws.get(draw).ok_or(Error::Invalid)?;
                    return total.checked_add(OperationCost::draw(
                        draw.vertex.control.len(),
                        draw.pixel.control.len(),
                        draw.mesh.as_ref().map_or(0, |mesh| mesh.records.len()),
                        draw.scissor,
                    )?);
                }
                Operation::Walk { .. } => {
                    let (bytes, table_words) = walk.ok_or(Error::Invalid)?;
                    table_words
                        .checked_mul(12)
                        .and_then(|table| table.checked_add(bytes)?.checked_add(60))
                        .ok_or(Error::Capacity)?
                }
                _ => 0,
            };
            total.checked_add(OperationCost {
                extra,
                extent: None,
            })
        })
}

/// Raw binding bytes, canonical input windows (including holes), and writable
/// windows. At most MAX_BINDINGS items; O(B log B) time and O(B) metadata.
pub(crate) fn canonical_bytes<K: Ord>(
    bindings: impl IntoIterator<Item = (K, u64, u64, bool)>,
) -> Result<(usize, usize, usize), Error> {
    let mut groups = BTreeMap::<K, (u64, u64, bool)>::new();
    let mut raw = 0usize;
    for (index, (backing, start, end, write)) in bindings.into_iter().enumerate() {
        if index >= MAX_BINDINGS {
            return Err(Error::Capacity);
        }
        let len = end
            .checked_sub(start)
            .filter(|len| *len != 0)
            .ok_or(Error::Invalid)?;
        raw = raw
            .checked_add(usize::try_from(len).map_err(|_| Error::Capacity)?)
            .ok_or(Error::Capacity)?;
        groups
            .entry(backing)
            .and_modify(|group| {
                group.0 = group.0.min(start);
                group.1 = group.1.max(end);
                group.2 |= write;
            })
            .or_insert((start, end, write));
    }
    let (mut input, mut output) = (0usize, 0usize);
    for (start, end, write) in groups.into_values() {
        let len = usize::try_from(end - start).map_err(|_| Error::Capacity)?;
        input = input.checked_add(len).ok_or(Error::Capacity)?;
        if write {
            output = output.checked_add(len).ok_or(Error::Capacity)?;
        }
    }
    Ok((raw, input, output))
}
