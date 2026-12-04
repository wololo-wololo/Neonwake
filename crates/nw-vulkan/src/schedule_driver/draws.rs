//! The Vulkan driver's recording of guest draws (#142): each draw's
//! pipeline, descriptor sets, pass and resolve (`docs/GPU_SCHEDULING.md`,
//! Guest draws).

use super::Vulkan;
use crate::check::{Bound, record_dispatch, storage_set_ranges};
use crate::draw::{DrawPipeline, Pass, Raster, draw_pipeline, record_pass};
use crate::gpu::Buffer;
use crate::schedule::{Error, GuestDraw, Plan};
use ash::vk;
use nw_shader::module_cache::Lowered;
use nw_shader::spirv::FIRST_BUFFER_BINDING;
use std::collections::HashMap;
use std::sync::Arc;
use vk::{
    AccessFlags2 as Flags, BufferUsageFlags as Usage, MemoryPropertyFlags as Memory,
    PipelineStageFlags2 as Stage,
};

/// A batch's draw pipelines by vertex module, pixel module and cull state.
pub(super) type DrawPipelines = HashMap<(*const Lowered, *const Lowered, Raster), DrawPipeline>;

/// A recorded draw's host-visible buffers: its stages' control buffers and
/// its resolve status.
pub(super) struct RecordedDraw {
    pub(super) controls: Vec<Buffer>,
    pub(super) status: Buffer,
}

impl Vulkan {
    /// The pipeline of draw `d`, made once per batch for each module pair
    /// and cull state after checking that the device runs the modules with
    /// the features enabled here. The batch retains both modules.
    pub(super) fn draw_pipeline(
        &mut self,
        d: &GuestDraw,
        pipelines: &mut DrawPipelines,
        modules: &mut Vec<Arc<Lowered>>,
    ) -> Result<DrawPipeline, Error> {
        // Indices may come from an earlier GPU write. A CPU check of the
        // initial upload would not establish the values this draw uses.
        if d.indices.is_some_and(|(_, wide)| wide) && !self.features.full_draw_index_uint32 {
            return Err(Error::Unsupported);
        }
        let raster = Raster {
            cull_front: d.cull_front,
            cull_back: d.cull_back,
            front_clockwise: d.front_clockwise,
        };
        let key = (
            Arc::as_ptr(&d.vertex.module),
            Arc::as_ptr(&d.pixel.module),
            raster,
        );
        if let Some(&p) = pipelines.get(&key) {
            return Ok(p);
        }
        let (v, p) = (
            d.vertex.module.module.interface(),
            d.pixel.module.module.interface(),
        );
        let f = self.features;
        let per_stage = self.limits.max_per_stage_descriptor_storage_buffers;
        let enabled = f.graphics_stores
            && f.demote_to_helper
            && f.quad_control
            && f.maximal_reconvergence
            && (!p.barycentric || f.fragment_barycentric)
            && (!(v.int64 || p.int64) || f.shader_int64)
            && FIRST_BUFFER_BINDING + v.buffers.max(p.buffers) <= per_stage
            && 2 * FIRST_BUFFER_BINDING + v.buffers + p.buffers
                <= self.limits.max_descriptor_set_storage_buffers;
        if !enabled || crate::guest::graphics_support(&self.profile, &self.limits, v, p, 1).is_err()
        {
            return Err(Error::Unsupported);
        }
        // SAFETY: `validate_draw` checked a vertex and a pixel module from
        // the emitter (their interfaces' stages), the pixel one exporting
        // only target 0 and reading only params the vertex one exports.
        // `graphics_support` found the device runs both with one target,
        // and the checks above that every feature they need is enabled here
        // and that their bindings fit the descriptor limits.
        let pipeline = unsafe {
            draw_pipeline(
                &mut self.gpu,
                (&d.vertex.module.module, &d.pixel.module.module),
                raster,
            )
        }?;
        pipelines.insert(key, pipeline);
        modules.push(d.vertex.module.clone());
        modules.push(d.pixel.module.clone());
        Ok(pipeline)
    }
    /// Records draw `d` with `pipeline` and its resolve into the target.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `cmd` came from `self.gpu.begin()` and is
    /// recording outside rendering, that `buffers` holds this plan's local
    /// buffers, that `pipeline` came from [`Self::draw_pipeline`] for `d`,
    /// and that earlier accesses to `d`'s bindings are synchronized with its
    /// graphics storage, index and compute accesses.
    pub(super) unsafe fn guest_draw(
        &mut self,
        plan: &Plan,
        buffers: &[Buffer],
        cmd: vk::CommandBuffer,
        d: &GuestDraw,
        pipeline: DrawPipeline,
    ) -> Result<RecordedDraw, Error> {
        let l = self.limits;
        let [x, y, width, height] = d.viewport;
        let [vx, vy] = l.viewport_bounds_range;
        let fits = d.width <= l.max_image_dimension2_d.min(l.max_framebuffer_width)
            && d.height <= l.max_image_dimension2_d.min(l.max_framebuffer_height)
            && width <= l.max_viewport_dimensions[0] as f32
            && height.abs() <= l.max_viewport_dimensions[1] as f32
            && vx <= x
            && x + width <= vy
            && vx <= y.min(y + height)
            && y.max(y + height) <= vy;
        if !fits {
            return Err(Error::Unsupported);
        }
        let align = l.min_storage_buffer_offset_alignment.max(4);
        let mut controls = Vec::with_capacity(2);
        let mut sets = [vk::DescriptorSet::null(); 2];
        for (k, stage) in [&d.vertex, &d.pixel].into_iter().enumerate() {
            let bytes: Vec<u8> = stage.control.iter().flat_map(|w| w.to_le_bytes()).collect();
            // SAFETY: nonempty (the status word), one storage usage.
            let control = unsafe {
                self.gpu
                    .buffer(bytes.len(), Usage::STORAGE_BUFFER, Memory::HOST_VISIBLE)
            }?;
            // SAFETY: new unmapped host-visible buffer of exactly this
            // length; submission makes the host write visible.
            unsafe { self.gpu.upload(control, &bytes) }?;
            let mut bound = Vec::with_capacity(1 + stage.buffers.len());
            bound.push(Bound::whole(control));
            for &b in &stage.buffers {
                let s = plan.slices()[b];
                // As for a dispatch: a V# base is element 0 of its binding.
                if !(s.offset as u64).is_multiple_of(align) || s.len > 1 << 27 {
                    return Err(Error::Unsupported);
                }
                bound.push(Bound {
                    buffer: buffers[s.group],
                    offset: s.offset as u64,
                    range: s.len as u64,
                });
            }
            // SAFETY: `draw_pipeline` made set layout k with
            // `storage_set_layout` and one binding per range: the control
            // buffer and each of the stage's buffers. Each range is a
            // STORAGE_BUFFER range inside its local buffer (admission bounds
            // slices), aligned to the device's minimum and at most 2^27
            // bytes, checked above; the control buffer is whole.
            sets[k] = unsafe { storage_set_ranges(&mut self.gpu, pipeline.sets[k], &bound) }?;
            controls.push(control);
        }
        let pixels = d.width as usize * d.height as usize;
        // SAFETY: nonzero sizes (`validate_draw` checked a nonempty target);
        // storage and transfer usages only.
        let (colors, depth, status) = unsafe {
            (
                self.gpu.buffer(
                    pixels * 16,
                    Usage::STORAGE_BUFFER | Usage::TRANSFER_DST,
                    Memory::DEVICE_LOCAL,
                )?,
                self.gpu.buffer(
                    (pixels * 2).next_multiple_of(4),
                    Usage::STORAGE_BUFFER | Usage::TRANSFER_DST,
                    Memory::DEVICE_LOCAL,
                )?,
                self.gpu
                    .buffer(4, Usage::STORAGE_BUFFER, Memory::HOST_VISIBLE)?,
            )
        };
        // SAFETY: new unmapped host-visible buffer of four bytes.
        unsafe { self.gpu.upload(status, &[0; 4]) }?;
        let indices = d.indices.map(|(i, wide)| {
            let s = plan.slices()[i];
            let kind = if wide {
                vk::IndexType::UINT32
            } else {
                vk::IndexType::UINT16
            };
            (buffers[s.group], s.offset as u64, kind)
        });
        let [sx, sy, sw, sh] = d.scissor;
        let pass = Pass {
            pipeline,
            sets,
            extent: vk::Extent2D {
                width: d.width,
                height: d.height,
            },
            viewport: vk::Viewport {
                x,
                y,
                width,
                height,
                min_depth: 0.0,
                max_depth: 0.0,
            },
            scissor: vk::Rect2D {
                offset: vk::Offset2D {
                    x: sx as i32,
                    y: sy as i32,
                },
                extent: vk::Extent2D {
                    width: sw,
                    height: sh,
                },
            },
            vertices: d.vertices,
            instances: d.instances,
            indices,
            colors,
            depth,
        };
        // SAFETY: the preconditions give `cmd` and the synchronization of
        // the bindings' earlier writes with the draw's storage and index
        // reads, and `pipeline` from `draw_pipeline`. The sets above match
        // its layouts, and the modules check every buffer index against
        // `OpArrayLength` and read control words below `control_words()`,
        // which validation checked against the control lengths. The extent
        // is nonzero (validation) and within the image and framebuffer
        // limits, the scissor inside it (validation) and the viewport within
        // the viewport limits (both checked above), with zero depths. The
        // index binding holds exactly `vertices` indices (validation) at a
        // 4-aligned slice offset (admission) of a local buffer with index
        // usage. Pipeline selection checked the enabled full-index-range
        // feature for a UINT32 binding. `colors` and `depth` are new storage
        // and transfer buffers that hold the render extent's pixels, with
        // the depth copy padded to whole words.
        unsafe { record_pass(&mut self.gpu, cmd, &pass) }?;
        // The draw's storage writes, before the host reads the statuses and
        // before the resolve writes the target, which may share a local
        // buffer with a stage's buffers.
        // SAFETY: recording outside rendering; fixed supported scopes.
        unsafe {
            self.gpu.barrier(
                cmd,
                (
                    Stage::VERTEX_SHADER | Stage::FRAGMENT_SHADER,
                    Flags::SHADER_STORAGE_WRITE,
                ),
                (
                    Stage::HOST | Stage::COMPUTE_SHADER,
                    Flags::HOST_READ | Flags::SHADER_STORAGE_READ | Flags::SHADER_STORAGE_WRITE,
                ),
            )
        };
        let target = plan.slices()[d.target];
        // SAFETY: `record_dispatch` needs `cmd` recording outside rendering
        // (precondition); `self.resolve` with four bindings and 12 push
        // bytes, matching four buffers and three words; storage buffers of
        // at most 2^27 bytes. A target of at most 8 MiB has at most 2^21
        // pixels, so `colors` holds at most 2^25 bytes and `depth` 2^22
        // bytes. The local buffer is at most 8 MiB and `status` four
        // bytes. The shader skips invocations from `pixels` on and reads
        // one `uvec4` and half a depth word per pixel. `record_pass` copies
        // the pixels, initializes any depth padding and makes both buffers
        // visible to compute reads. The resolve writes word `first + i`
        // for pixel `i` inside the target slice of `pixels * 4` bytes at
        // a 4-aligned offset (admission). The plan's barriers and the one
        // above order earlier accesses to the target. At most 2^21 pixels
        // need at most 32768 groups.
        unsafe {
            record_dispatch(
                &mut self.gpu,
                cmd,
                self.resolve,
                &[colors, depth, buffers[target.group], status],
                &[pixels as u32, target.offset as u32 / 4, u32::from(d.bgra)],
                None,
                pixels.div_ceil(64) as u32,
            )
        }?;
        // SAFETY: recording outside rendering; fixed stages.
        unsafe {
            self.gpu.barrier(
                cmd,
                (Stage::COMPUTE_SHADER, Flags::SHADER_STORAGE_WRITE),
                (Stage::HOST, Flags::HOST_READ),
            )
        };
        Ok(RecordedDraw { controls, status })
    }
}
