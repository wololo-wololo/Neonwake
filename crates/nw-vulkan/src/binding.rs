//! Resource binding without per-dispatch descriptor-set allocation (issue
//! #111).
//!
//! Decision: bind through `VK_EXT_descriptor_buffer`, because it keeps the
//! translated shaders' layout (one storage-buffer set per stage: the control
//! binding, then the plan buffers) unchanged, so emission needs no change,
//! and the validated benchmark measured lower recording cost than the
//! bindless array and per-dispatch pools on the tested discrete GPU. See
//! `docs/GPU_SCHEDULING.md`.
//!
//! [`check`] gates the model on the device profile and names the first
//! missing feature or limit. Only it makes the [`Supported`] proof that
//! [`crate::gpu::Features::descriptor_buffer`] needs, so a device is never
//! created for this model without the gate. The proof is not tied to one
//! device: callers pair it with the device whose profile they checked. There is no fallback to
//! per-dispatch descriptor pools.
//!
//! [`Ring`] hands out fixed-size records. Each holds one dispatch's control
//! words and descriptor-set bytes, and is tagged with the timeline value of
//! the submission that uses it. A record is written again only after the
//! timeline reached that value: the completion rule of the #22 scheduler.
//!
//! Per dispatch, the host work is O(b + c) for b bindings and c control words:
//! one fixed-size descriptor write per binding, one copy of the control words
//! and one `vkCmdSetDescriptorBufferOffsetsEXT`, with no Vulkan object created.
//! b and c are bounded by the module's interface, so this is O(1) per
//! dispatch in the number of dispatches, frames and live resources.

use std::collections::VecDeque;
use std::fmt;
use std::ptr;

use ash::vk;
use nw_shader::spirv::{FIRST_BUFFER_BINDING, Interface, Module};
use nw_shader::ssa::Stage;

use crate::check::{HOST_READ, SHADER_WRITE, compute_pipeline_with};
use crate::gpu::{Features, Gpu};
use crate::guest::{
    GuestBuffer, MAX_BUFFER_BYTES, Opened, ResolvedTable, check_support, compute_features,
    control_words, open, shared_bindings,
};
use crate::{Error, Profile};

/// `VK_EXT_descriptor_buffer` features and properties, as queried from the
/// device. Fields keep their Vulkan names in `snake_case`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DescriptorBufferProfile {
    pub descriptor_buffer: bool,
    pub storage_buffer_descriptor_size: u64,
    pub descriptor_buffer_offset_alignment: u64,
    pub max_descriptor_buffer_bindings: u32,
    pub max_resource_descriptor_buffer_bindings: u32,
    pub max_resource_descriptor_buffer_range: u64,
    pub resource_descriptor_buffer_address_space_size: u64,
}

impl DescriptorBufferProfile {
    pub(crate) fn new(
        features: &vk::PhysicalDeviceDescriptorBufferFeaturesEXT,
        p: &vk::PhysicalDeviceDescriptorBufferPropertiesEXT,
    ) -> Self {
        Self {
            descriptor_buffer: features.descriptor_buffer == vk::TRUE,
            storage_buffer_descriptor_size: p.storage_buffer_descriptor_size as u64,
            descriptor_buffer_offset_alignment: p.descriptor_buffer_offset_alignment,
            max_descriptor_buffer_bindings: p.max_descriptor_buffer_bindings,
            max_resource_descriptor_buffer_bindings: p.max_resource_descriptor_buffer_bindings,
            max_resource_descriptor_buffer_range: p.max_resource_descriptor_buffer_range,
            resource_descriptor_buffer_address_space_size: p
                .resource_descriptor_buffer_address_space_size,
        }
    }
}

/// The first constraint a device failed. [`fmt::Display`] names it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rejection {
    /// The device does not support Vulkan 1.3.
    Vulkan13,
    /// The device lacks the named extension.
    Extension(&'static str),
    /// The device lacks the named feature.
    Feature(&'static str),
    /// The named limit is below the requirement.
    Limit {
        name: &'static str,
        device: u64,
        required: u64,
    },
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Vulkan13 => f.write_str("Vulkan 1.3 is not supported"),
            Self::Extension(name) | Self::Feature(name) => write!(f, "{name} is not supported"),
            Self::Limit {
                name,
                device,
                required,
            } => write!(f, "{name} {device} < required {required}"),
        }
    }
}

/// What one descriptor ring needs from the device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Requirements {
    /// Bytes of the ring's resource descriptor buffer.
    pub descriptor_bytes: u64,
}

/// Proof that [`check`] accepted a device profile. Only `check` makes one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Supported(());

fn limit(name: &'static str, device: u64, required: u64) -> Result<(), Rejection> {
    if required <= device {
        Ok(())
    } else {
        Err(Rejection::Limit {
            name,
            device,
            required,
        })
    }
}

/// Checks `required` against `profile`, in a fixed order: version,
/// `bufferDeviceAddress`, the extension, `descriptorBuffer`, then limits. Returns the first failure. O(f) for the f
/// features the profile lists, which is a fixed list.
pub fn check(profile: &Profile, required: &Requirements) -> Result<Supported, Rejection> {
    let details = profile.details.as_ref().ok_or(Rejection::Vulkan13)?;
    let address = "bufferDeviceAddress";
    if !details.features.iter().any(|&(n, on)| n == address && on) {
        return Err(Rejection::Feature(address));
    }
    let db = details
        .descriptor_buffer
        .as_ref()
        .ok_or(Rejection::Extension("VK_EXT_descriptor_buffer"))?;
    if !db.descriptor_buffer {
        return Err(Rejection::Feature("descriptorBuffer"));
    }
    // The ring binds one resource descriptor buffer.
    limit(
        "maxDescriptorBufferBindings",
        db.max_descriptor_buffer_bindings.into(),
        1,
    )?;
    limit(
        "maxResourceDescriptorBufferBindings",
        db.max_resource_descriptor_buffer_bindings.into(),
        1,
    )?;
    limit(
        "maxResourceDescriptorBufferRange",
        db.max_resource_descriptor_buffer_range,
        required.descriptor_bytes,
    )?;
    limit(
        "resourceDescriptorBufferAddressSpaceSize",
        db.resource_descriptor_buffer_address_space_size,
        required.descriptor_bytes,
    )?;
    Ok(Supported(()))
}

/// Fixed-size records reused in order. Each live record carries the
/// timeline value of the submission that uses it, and an item of the
/// caller's. Values must not decrease, so records retire in the order they
/// were reserved.
#[derive(Debug)]
pub(crate) struct Ring<T> {
    capacity: usize,
    /// The oldest live record, or the next one if none is live.
    head: usize,
    live: VecDeque<(u64, T)>,
}

impl<T> Ring<T> {
    /// A ring of `capacity` records, at least 1.
    pub(crate) fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "a ring needs a record");
        Self {
            capacity,
            head: 0,
            live: VecDeque::with_capacity(capacity),
        }
    }

    /// Reserves the next record for the submission with timeline `value`.
    /// `None` while every record is still live: the caller must wait for the
    /// oldest. O(1).
    pub(crate) fn reserve(&mut self, value: u64, item: T) -> Option<usize> {
        assert!(
            self.live.back().is_none_or(|&(last, _)| last <= value),
            "ring values must not decrease"
        );
        if self.live.len() == self.capacity {
            return None;
        }
        let slot = (self.head + self.live.len()) % self.capacity;
        self.live.push_back((value, item));
        Some(slot)
    }

    /// The value of the oldest live record.
    pub(crate) fn oldest(&self) -> Option<u64> {
        self.live.front().map(|&(value, _)| value)
    }

    pub(crate) fn live(&self) -> usize {
        self.live.len()
    }

    /// Frees, oldest first, every record whose value is at most `completed`,
    /// passing its slot and item to `retired`. O(1) per freed record.
    pub(crate) fn retire(&mut self, completed: u64, mut retired: impl FnMut(usize, T)) {
        while let Some((_, item)) = self.live.pop_front_if(|(value, _)| *value <= completed) {
            retired(self.head, item);
            self.head = (self.head + 1) % self.capacity;
        }
    }
}

/// Most records one ring may have. Keeps every ring size product far from
/// overflow.
pub const MAX_RECORDS: usize = 1 << 16;

/// One dispatch of [`run_compute_batch`]: its control inputs and bindings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dispatch {
    pub user_data: Vec<u32>,
    pub table: ResolvedTable,
    pub buffers: Vec<GuestBuffer>,
}

/// How the ring was used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RingStats {
    pub records: usize,
    pub submissions: u64,
    /// Reservations that found every record live and waited for the oldest.
    pub waits: u64,
    /// Reservations of a record that an earlier dispatch used.
    pub reused: u64,
    /// Descriptors written, one per binding of each dispatch.
    pub descriptor_writes: u64,
}

#[derive(Debug)]
pub struct BatchRun {
    pub profile: Profile,
    /// Each dispatch's [`nw_shader::spirv::status`] bits.
    pub status: Vec<u32>,
    /// Each dispatch's bindings' words afterwards.
    pub buffers: Vec<Vec<Vec<u32>>>,
    /// Validation messages, including teardown. A run with any is not a pass.
    pub messages: Vec<String>,
    pub stats: RingStats,
}

impl BatchRun {
    pub fn passed(&self) -> bool {
        self.status.iter().all(|&s| s == 0) && self.messages.is_empty()
    }
}

/// A pointer to host-mapped bytes owned by `Gpu`. This wrapper owns no
/// mapping, and dropping it does not access the allocation.
struct Mapped {
    pointer: *mut u8,
    len: usize,
}

impl Mapped {
    /// # Safety
    ///
    /// The caller must ensure that `pointer` is non-null and valid for reads
    /// and writes of `len` bytes in one allocation during initialization and
    /// every later access, including the full lifetime of each returned
    /// slice. No other access may overlap the bytes being initialized or
    /// the range of any live slice. Finish, retirement or destruction of
    /// the owner may unmap the allocation after its last access. The caller
    /// must stop using this wrapper for access before then.
    unsafe fn new(pointer: *mut u8, len: usize) -> Self {
        assert!(len <= isize::MAX as usize);
        // SAFETY: the caller provides the full writable range with no other
        // access during initialization. Raw writes need no initialized bytes.
        unsafe { pointer.write_bytes(0, len) };
        Self { pointer, len }
    }

    /// The bytes at `offset..offset + len`, which must be in range.
    fn range(&mut self, offset: usize, len: usize) -> &mut [u8] {
        assert!(offset.checked_add(len).is_some_and(|end| end <= self.len));
        // SAFETY: the range is inside the mapping, by the check above and
        // `new`'s precondition, which also excludes concurrent access. `new`
        // initialized these bytes and `&mut self` makes this slice the only one.
        unsafe { std::slice::from_raw_parts_mut(self.pointer.add(offset), len) }
    }

    fn write(&mut self, offset: usize, words: &[u32]) {
        write_words(self.range(offset, words.len() * 4), words);
    }

    fn read_u32(&mut self, offset: usize) -> u32 {
        let source = self.range(offset, 4);
        // SAFETY: `source` is four readable bytes; `read_unaligned` needs no
        // alignment, and any bit pattern is a `u32`. The volatile-free read
        // is fine: the device finished writing before this call.
        u32::from_le(unsafe { ptr::read_unaligned(source.as_ptr().cast::<u32>()) })
    }
}

/// Writes `words` little-endian over the start of `target`.
fn write_words(target: &mut [u8], words: &[u32]) {
    for (chunk, word) in target.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *chunk = word.to_le_bytes();
    }
}

fn align(value: u64, alignment: u64) -> u64 {
    value.next_multiple_of(alignment.max(1))
}

fn mapped_size(bytes: u64) -> Result<usize, Error> {
    if bytes == 0 || bytes > isize::MAX as u64 {
        return Err(Error::InvalidMemoryRange);
    }
    Ok(bytes as usize)
}

/// Runs `module` once per dispatch, as `groups` workgroups each, binding
/// every dispatch's control words and buffers through a descriptor ring of
/// `records` records, with at most `per_submit` dispatches per submission.
/// The ring is reused in order; a record is rewritten only after the
/// submission that used it completed, waiting for it if every record is
/// live. Every binding is a range of one host buffer, so dispatches change
/// bindings without creating any Vulkan object.
///
/// Inputs are checked as [`crate::guest::run_compute`] checks them, except
/// that bindings within one dispatch must not overlap: aliases are rejected
/// with [`Error::GuestInterface`], as are non-compute modules, an empty batch, `groups` outside
/// `1..=65535`, `records` outside `1..=MAX_RECORDS`, `per_submit` outside
/// `1..=records` and more
/// than `2^27` bytes of buffers in all. A device without the descriptor
/// buffer model fails with [`Error::UnsupportedBinding`], naming what it
/// lacks: an explicit skip, never a pass.
///
/// O(d (b log b + c) + w) host time and O(d (b + c) + w) host memory for d
/// dispatches of b bindings and c control words, and w buffer words.
/// O(r (b + c) + w) device memory for r
/// records. No
/// descriptor set, pool or other Vulkan object is created per dispatch; one
/// command buffer is created per submission and freed when it retires.
pub fn run_compute_batch(
    index: usize,
    module: &Module,
    dispatches: &[Dispatch],
    groups: u32,
    records: usize,
    per_submit: usize,
) -> Result<BatchRun, Error> {
    let interface = module.interface();
    if interface.stage != Stage::Compute
        || dispatches.is_empty()
        || !(1..=65535).contains(&groups)
        || !(1..=MAX_RECORDS).contains(&records)
        || !(1..=records).contains(&per_submit)
    {
        return Err(Error::GuestInterface);
    }
    let mut controls = Vec::with_capacity(dispatches.len());
    for dispatch in dispatches {
        let words = control_words(
            interface,
            &dispatch.user_data,
            dispatch.table.words(),
            &dispatch.buffers,
        )?;
        let shared = shared_bindings(&dispatch.buffers)?;
        if shared.iter().enumerate().any(|(i, &owner)| owner != i) {
            return Err(Error::GuestInterface);
        }
        controls.push(words);
    }
    let Opened {
        context,
        physical,
        profile,
        family,
        limits,
        messages,
    } = open(index)?;
    let subgroup = check_support(&profile, &limits, interface)?;
    let bindings = FIRST_BUFFER_BINDING + interface.buffers;
    // The layout size is only known from the device; this estimate gates the
    // device, and the real size is checked again below.
    let estimate = profile
        .details
        .as_ref()
        .and_then(|d| d.descriptor_buffer.as_ref())
        .map_or(0, |db| {
            align(
                u64::from(bindings) * db.storage_buffer_descriptor_size,
                db.descriptor_buffer_offset_alignment,
            )
            .saturating_mul(records as u64)
        });
    let gate = |descriptor_bytes| {
        check(&profile, &Requirements { descriptor_bytes }).map_err(Error::UnsupportedBinding)
    };
    let supported = gate(estimate)?;
    let features = Features {
        descriptor_buffer: Some(supported),
        ..compute_features(interface)
    };
    let extensions = [
        ash::khr::shader_maximal_reconvergence::NAME,
        ash::ext::descriptor_buffer::NAME,
    ];
    // SAFETY: `open` gives a `physical` from `context` with a supported
    // profile and a graphics and compute family of it. `check_support` found
    // the compute features supported and `check` the descriptor-buffer ones;
    // both extensions are the device's, needing no instance extension.
    let mut gpu = unsafe { Gpu::new(context, physical, family, &extensions, features) }?;
    let db = profile
        .details
        .as_ref()
        .and_then(|d| d.descriptor_buffer)
        .ok_or(Error::UnsupportedDevice)?;
    // SAFETY: as for `guest::run_compute`'s pipeline: a module from the
    // emitter, supported by the device with its features enabled, whose
    // resources are `bindings` storage buffers at set 0. The profile admits
    // the selected host subgroup and full subgroups, and `descriptorBuffer`
    // is enabled.
    let pipeline = unsafe {
        compute_pipeline_with(&mut gpu, &module.bytes(), bindings, 0, Some(subgroup), true)
    }?;
    let functions = gpu.descriptor_buffer()?;
    // SAFETY: both queries need `descriptorBuffer` and a live set layout made
    // with the descriptor-buffer flag, and the binding exists in it.
    let (set_bytes, offsets) = unsafe {
        let size = functions.get_descriptor_set_layout_size(pipeline.set_layout);
        let offsets: Vec<u64> = (0..bindings)
            .map(|b| functions.get_descriptor_set_layout_binding_offset(pipeline.set_layout, b))
            .collect();
        (size, offsets)
    };
    let descriptor_stride = align(set_bytes, db.descriptor_buffer_offset_alignment);
    // Saturating: a product past the device's range fails the gate.
    let descriptor_bytes = descriptor_stride.saturating_mul(records as u64);
    gate(descriptor_bytes)?;
    let descriptor_bytes = mapped_size(descriptor_bytes)?;
    let storage_alignment = limits.min_storage_buffer_offset_alignment;
    let control_len = u64::from(interface.control_words()) * 4;
    let control_stride = align(control_len, storage_alignment);
    let control_bytes = mapped_size(control_stride.saturating_mul(records as u64))?;
    // Each binding of each dispatch at an aligned offset of one buffer.
    let mut data_offsets = Vec::with_capacity(dispatches.len());
    let mut cursor = 0u64;
    for dispatch in dispatches {
        let mut offsets = Vec::with_capacity(dispatch.buffers.len());
        for buffer in &dispatch.buffers {
            cursor = align(cursor, storage_alignment);
            offsets.push(cursor);
            cursor += buffer.words.len() as u64 * 4;
            if cursor > MAX_BUFFER_BYTES as u64 {
                return Err(Error::GuestInterface);
            }
        }
        data_offsets.push(offsets);
    }
    let storage = vk::BufferUsageFlags::STORAGE_BUFFER;
    let address = vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS;
    let host = vk::MemoryPropertyFlags::HOST_VISIBLE;
    let coherent = host | vk::MemoryPropertyFlags::HOST_COHERENT;
    let mut stats = RingStats {
        records,
        ..RingStats::default()
    };
    // A dispatch without buffers still gets a one-word data buffer, so the
    // buffer is never empty; nothing binds it then.
    let mut data_bytes = vec![0u8; cursor.max(4) as usize];
    for (dispatch, offsets) in dispatches.iter().zip(&data_offsets) {
        for (buffer, &offset) in dispatch.buffers.iter().zip(offsets) {
            let target = &mut data_bytes[offset as usize..][..buffer.words.len() * 4];
            write_words(target, &buffer.words);
        }
    }
    // SAFETY: every size is non-zero. The usages are storage, device-address
    // and resource-descriptor-buffer flags on a device with
    // `descriptor_buffer` enabled.
    let (data, control, descriptors) = unsafe {
        (
            gpu.buffer(data_bytes.len(), storage | address, host)?,
            gpu.buffer(control_bytes, storage | address, coherent)?,
            gpu.buffer(
                descriptor_bytes,
                vk::BufferUsageFlags::RESOURCE_DESCRIPTOR_BUFFER_EXT | address,
                coherent,
            )?,
        )
    };
    // SAFETY: `data` is new, unmapped and host-visible, with exactly
    // `data_bytes.len()` bytes, and nothing has been submitted.
    unsafe { gpu.upload(data, &data_bytes) }?;
    drop(data_bytes);
    // SAFETY: each buffer came from `gpu.buffer` with `SHADER_DEVICE_ADDRESS`
    // and `bufferDeviceAddress` enabled.
    let (data_address, control_address, descriptor_address) = unsafe {
        (
            gpu.address(data)?,
            gpu.address(control)?,
            gpu.address(descriptors)?,
        )
    };
    if descriptor_address % db.descriptor_buffer_offset_alignment.max(1) != 0 {
        return Err(Error::InvalidMemoryRange);
    }
    // SAFETY: both are new, unmapped and host-visible. They remain mapped
    // through the last access before owner finalization. The ring keeps
    // device accesses disjoint from the host's current record.
    let (mut control_map, mut descriptor_map) = unsafe {
        (
            Mapped::new(gpu.map_persistent(control)?, control.size),
            Mapped::new(gpu.map_persistent(descriptors)?, descriptors.size),
        )
    };
    let descriptor_size = db.storage_buffer_descriptor_size as usize;
    let mut ring = Ring::new(records);
    let mut status = vec![0; dispatches.len()];
    let mut batches = VecDeque::new();
    let mut value = 0u64;
    let status_offset = Interface::STATUS_WORD as usize * 4;
    let device = gpu.device().clone();
    let mut used = vec![false; records];
    let mut retire = |gpu: &mut Gpu,
                      ring: &mut Ring<usize>,
                      batches: &mut VecDeque<u64>,
                      control_map: &mut Mapped,
                      completed: u64| {
        ring.retire(completed, |slot, dispatch| {
            let offset = slot * control_stride as usize + status_offset;
            status[dispatch] = control_map.read_u32(offset);
        });
        while let Some(id) = batches.pop_front_if(|id| *id <= completed) {
            // SAFETY: the timeline reached `id`, so batch `id`'s command
            // buffer has completed and nothing pending uses it.
            unsafe { gpu.retire(id) };
        }
    };
    for (chunk, first) in (0..dispatches.len()).step_by(per_submit).enumerate() {
        // Nothing else was submitted on this new `Gpu`, so its timeline
        // values are this loop's.
        value = chunk as u64 + 1;
        let checkpoint = gpu.checkpoint();
        let commands = gpu.begin()?;
        let bind_point = vk::PipelineBindPoint::COMPUTE;
        let buffer_infos = [vk::DescriptorBufferBindingInfoEXT::default()
            .address(descriptor_address)
            .usage(vk::BufferUsageFlags::RESOURCE_DESCRIPTOR_BUFFER_EXT | address)];
        // SAFETY: `commands` is recording outside rendering, with exclusive
        // access through `&mut gpu`. The pipeline is live and was made for
        // descriptor buffers. The descriptor buffer's address is aligned, it
        // has resource-descriptor usage, and is the only one bound.
        unsafe {
            device.cmd_bind_pipeline(commands, bind_point, pipeline.pipeline);
            functions.cmd_bind_descriptor_buffers(commands, &buffer_infos);
        }
        for k in first..dispatches.len().min(first + per_submit) {
            let slot = loop {
                if let Some(slot) = ring.reserve(value, k) {
                    break slot;
                }
                // Every record is live, so the oldest is from an earlier,
                // submitted chunk: `per_submit <= records`.
                let oldest = ring.oldest().ok_or(Error::GuestInterface)?;
                stats.waits += 1;
                let completed = gpu.wait(oldest)?;
                retire(
                    &mut gpu,
                    &mut ring,
                    &mut batches,
                    &mut control_map,
                    completed,
                );
            };
            if std::mem::replace(&mut used[slot], true) {
                stats.reused += 1;
            }
            let control_offset = slot as u64 * control_stride;
            control_map.write(control_offset as usize, &controls[k]);
            let base = slot as u64 * descriptor_stride;
            let ranges = std::iter::once((control_address + control_offset, control_len)).chain(
                dispatches[k]
                    .buffers
                    .iter()
                    .zip(&data_offsets[k])
                    .map(|(b, &offset)| (data_address + offset, b.words.len() as u64 * 4)),
            );
            for ((address, range), &binding_offset) in ranges.zip(&offsets) {
                let info = vk::DescriptorAddressInfoEXT::default()
                    .address(address)
                    .range(range);
                let get = vk::DescriptorGetInfoEXT::default()
                    .ty(vk::DescriptorType::STORAGE_BUFFER)
                    .data(vk::DescriptorDataEXT {
                        p_storage_buffer: &info,
                    });
                let target =
                    descriptor_map.range((base + binding_offset) as usize, descriptor_size);
                // SAFETY: `vkGetDescriptorEXT` needs `descriptorBuffer`, a
                // storage-buffer address range of a live buffer with
                // device-address usage, aligned to and within the storage
                // limits, and `storageBufferDescriptorSize` bytes of output.
                // Offsets are aligned to `minStorageBufferOffsetAlignment`, and
                // Vulkan guarantees the same alignment for storage-buffer
                // addresses bound at memory offset zero. Each range fits and is at
                // most 2^27 bytes, the minimum range limit.
                unsafe { functions.get_descriptor(&get, target) };
                stats.descriptor_writes += 1;
            }
            // SAFETY: the record at `base` is the layout's set, written above,
            // and `base` is a multiple of `descriptorBufferOffsetAlignment`.
            // The dispatch's accesses are within its bindings, as for
            // `guest::run_compute`, and dispatches of one submission write
            // disjoint ranges, so they need no barrier between them.
            unsafe {
                functions.cmd_set_descriptor_buffer_offsets(
                    commands,
                    bind_point,
                    pipeline.layout,
                    0,
                    &[0],
                    &[base],
                );
                device.cmd_dispatch(commands, groups, 1, 1);
            }
        }
        // SAFETY: `commands` is recording outside rendering. Compute and host
        // stages with these accesses need no optional feature.
        unsafe { gpu.barrier(commands, SHADER_WRITE, HOST_READ) };
        // SAFETY: a recording command buffer outside rendering and queries,
        // with exclusive access to its pool through `&mut gpu`.
        unsafe { device.end_command_buffer(commands) }?;
        if !messages.is_empty() {
            return Err(Error::Validation);
        }
        // SAFETY: this checkpoint preceded only the newly recorded command
        // buffer. Its pool, pipeline and backing buffers are persistent, and
        // the command buffer has not been submitted.
        unsafe { gpu.seal(checkpoint, value) }?;
        // SAFETY: `commands` is executable, owned by the batch just sealed and
        // never submitted, and `value` is the next timeline value. The
        // barrier orders the shader writes before host reads, and the wait on
        // the previous value orders this chunk after earlier ones.
        unsafe { gpu.enqueue(&[commands], value) }?;
        batches.push_back(value);
        stats.submissions += 1;
    }
    let completed = gpu.wait(value)?;
    retire(
        &mut gpu,
        &mut ring,
        &mut batches,
        &mut control_map,
        completed,
    );
    if ring.live() != 0 {
        return Err(Error::CompletionUnknown);
    }
    // SAFETY: `data` is unmapped and host-visible. The upload initialized it,
    // every submission completed, and the barriers made the dispatches'
    // writes available to the host. Nothing is pending.
    let bytes = unsafe { gpu.download(data) }?;
    let buffers = dispatches
        .iter()
        .zip(&data_offsets)
        .map(|(dispatch, offsets)| {
            dispatch
                .buffers
                .iter()
                .zip(offsets)
                .map(|(b, &offset)| {
                    bytes[offset as usize..][..b.words.len() * 4]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|w| u32::from_le_bytes(*w))
                        .collect()
                })
                .collect()
        })
        .collect();
    gpu.finish()?;
    drop(gpu);
    Ok(BatchRun {
        profile,
        status,
        buffers,
        messages: messages.take(),
        stats,
    })
}

#[cfg(test)]
mod measure;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::profile;

    #[test]
    fn mapped_slices_start_with_initialized_bytes() {
        let mut bytes = [0xffu8; 12];
        // SAFETY: this live array is writable and is not otherwise accessed
        // while the mapping is used. It has no device access.
        let mut mapped = unsafe { Mapped::new(bytes.as_mut_ptr(), bytes.len()) };
        assert_eq!(mapped.range(0, 12), [0; 12]);
        mapped.write(4, &[0x0102_0304]);
        assert_eq!(mapped.read_u32(4), 0x0102_0304);
    }

    #[test]
    fn mapped_sizes_fit_the_slice_address_space() {
        assert!(matches!(mapped_size(0), Err(Error::InvalidMemoryRange)));
        assert!(matches!(
            mapped_size(isize::MAX as u64 + 1),
            Err(Error::InvalidMemoryRange)
        ));
        assert_eq!(mapped_size(isize::MAX as u64).unwrap(), isize::MAX as usize);
    }

    #[test]
    #[ignore = "requires Vulkan and synchronization validation"]
    fn timeline_wait_reports_only_the_waited_prefix() {
        let Opened {
            context,
            physical,
            family,
            messages,
            ..
        } = open(0).unwrap();
        // SAFETY: open supplies a supported device from this context, its
        // graphics and compute queue family, and the required base features.
        let mut gpu =
            unsafe { Gpu::new(context, physical, family, &[], Features::default()) }.unwrap();
        for value in [1, 2] {
            let checkpoint = gpu.checkpoint();
            let cmd = gpu.begin().unwrap();
            // SAFETY: a recording command buffer with no rendering or query
            // scope, and exclusive access through gpu.
            unsafe { gpu.device().end_command_buffer(cmd) }.unwrap();
            // SAFETY: the checkpoint preceded only this command buffer.
            // Its pool is persistent, and this work has not been submitted.
            unsafe { gpu.seal(checkpoint, value) }.unwrap();
            // SAFETY: cmd is executable, never submitted, in the sealed
            // batch, and value is the next timeline value.
            unsafe { gpu.enqueue(&[cmd], value) }.unwrap();
        }
        assert_eq!(gpu.wait(2), Ok(2));
        assert_eq!(gpu.wait(1), Ok(1));
        assert_eq!(gpu.wait(3), Err(Error::CompletionUnknown));
        gpu.finish().unwrap();
        assert_eq!(gpu.wait(2), Err(Error::InvalidState));
        assert!(matches!(gpu.descriptor_buffer(), Err(Error::InvalidState)));
        assert!(messages.is_empty());
    }

    fn with_descriptor_buffer(db: Option<DescriptorBufferProfile>, address: bool) -> Profile {
        let mut p = profile(Some(Vec::new()));
        let details = p.details.as_mut().unwrap();
        details.features = vec![("bufferDeviceAddress", address)];
        details.descriptor_buffer = db;
        p
    }

    fn capable() -> DescriptorBufferProfile {
        DescriptorBufferProfile {
            descriptor_buffer: true,
            storage_buffer_descriptor_size: 16,
            descriptor_buffer_offset_alignment: 64,
            max_descriptor_buffer_bindings: 32,
            max_resource_descriptor_buffer_bindings: 32,
            max_resource_descriptor_buffer_range: 1 << 20,
            resource_descriptor_buffer_address_space_size: 1 << 27,
        }
    }

    #[test]
    fn the_gate_names_the_first_missing_requirement() {
        let need = Requirements {
            descriptor_bytes: 1 << 20,
        };
        assert!(check(&with_descriptor_buffer(Some(capable()), true), &need).is_ok());
        assert_eq!(
            check(&profile(None), &need).unwrap_err(),
            Rejection::Vulkan13
        );
        assert_eq!(
            check(&with_descriptor_buffer(Some(capable()), false), &need).unwrap_err(),
            Rejection::Feature("bufferDeviceAddress")
        );
        assert_eq!(
            check(&with_descriptor_buffer(None, true), &need).unwrap_err(),
            Rejection::Extension("VK_EXT_descriptor_buffer")
        );
        let off = DescriptorBufferProfile {
            descriptor_buffer: false,
            ..capable()
        };
        assert_eq!(
            check(&with_descriptor_buffer(Some(off), true), &need).unwrap_err(),
            Rejection::Feature("descriptorBuffer")
        );
        for (db, name) in [
            (
                DescriptorBufferProfile {
                    max_descriptor_buffer_bindings: 0,
                    ..capable()
                },
                "maxDescriptorBufferBindings",
            ),
            (
                DescriptorBufferProfile {
                    max_resource_descriptor_buffer_bindings: 0,
                    ..capable()
                },
                "maxResourceDescriptorBufferBindings",
            ),
            (
                DescriptorBufferProfile {
                    max_resource_descriptor_buffer_range: (1 << 20) - 1,
                    ..capable()
                },
                "maxResourceDescriptorBufferRange",
            ),
            (
                DescriptorBufferProfile {
                    resource_descriptor_buffer_address_space_size: 1 << 19,
                    ..capable()
                },
                "resourceDescriptorBufferAddressSpaceSize",
            ),
        ] {
            match check(&with_descriptor_buffer(Some(db), true), &need) {
                Err(Rejection::Limit { name: n, .. }) => assert_eq!(n, name),
                other => panic!("{name}: {other:?}"),
            }
        }
        let text = Rejection::Limit {
            name: "maxResourceDescriptorBufferRange",
            device: 1,
            required: 2,
        }
        .to_string();
        assert_eq!(text, "maxResourceDescriptorBufferRange 1 < required 2");
    }

    #[test]
    fn a_record_is_reused_only_after_its_submission_completes() {
        let mut ring = Ring::new(3);
        assert_eq!(ring.reserve(1, 'a'), Some(0));
        assert_eq!(ring.reserve(1, 'b'), Some(1));
        assert_eq!(ring.reserve(2, 'c'), Some(2));
        // Full: nothing is reused while its submission may run.
        assert_eq!(ring.reserve(2, 'd'), None);
        let mut freed = Vec::new();
        ring.retire(0, |slot, item| freed.push((slot, item)));
        assert!(freed.is_empty());
        assert_eq!(ring.reserve(2, 'd'), None);
        // Value 1 completed: exactly its two records come back, in order.
        ring.retire(1, |slot, item| freed.push((slot, item)));
        assert_eq!(freed, [(0, 'a'), (1, 'b')]);
        assert_eq!(ring.oldest(), Some(2));
        assert_eq!(ring.reserve(3, 'd'), Some(0));
        assert_eq!(ring.reserve(3, 'e'), Some(1));
        assert_eq!(ring.reserve(3, 'f'), None);
        ring.retire(3, |slot, item| freed.push((slot, item)));
        assert_eq!(&freed[2..], [(2, 'c'), (0, 'd'), (1, 'e')]);
        assert_eq!(ring.live(), 0);
        assert_eq!(ring.reserve(4, 'g'), Some(2));
    }

    #[test]
    fn ring_slots_never_alias_a_live_record() {
        // Randomized: every live slot is distinct, and a slot comes back
        // only after the timeline passed the value it was reserved for.
        let mut seed = 0x9e37_79b9u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for capacity in [1, 2, 7, 64] {
            let mut ring = Ring::new(capacity);
            let mut live = vec![None; capacity];
            let (mut value, mut completed) = (1u64, 0u64);
            for _ in 0..10_000 {
                if next() % 3 == 0 {
                    value += 1;
                }
                if next() % 4 == 0 && completed < value {
                    completed += u64::from(next() % 2) + 1;
                    completed = completed.min(value);
                    ring.retire(completed, |slot, v: u64| {
                        assert!(v <= completed);
                        assert_eq!(live[slot].take(), Some(v));
                    });
                }
                if let Some(slot) = ring.reserve(value, value) {
                    assert!(live[slot].is_none(), "slot {slot} reused while live");
                    live[slot] = Some(value);
                } else {
                    assert_eq!(ring.live(), capacity);
                }
            }
        }
    }

    #[test]
    #[should_panic(expected = "ring values must not decrease")]
    fn ring_values_must_not_decrease() {
        let mut ring = Ring::new(2);
        ring.reserve(2, ());
        ring.reserve(1, ());
    }
}
