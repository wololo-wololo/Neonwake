//! The Vulkan driver's recording of guest draws (#142): each draw's
//! pipeline, descriptor sets, pass and resolve (`docs/GPU_SCHEDULING.md`,
//! Guest draws).

use super::Vulkan;
use crate::check::{Bound, storage_set_ranges};
use crate::draw::{
    DrawPipeline, MAX_RESOLVE, Pass, Raster, Resolved, Targets, draw_pipeline, record_pass, targets,
};
use crate::gpu::Buffer;
use crate::schedule::{Error, GuestDraw, Plan, draw_extent};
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
    /// Records draw `d` with `pipeline` and its resolve into the target,
    /// drawing into the batch's `targets` (made at its first draw). Returns
    /// the stages' host-visible control buffers.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `cmd` came from `self.gpu.begin()` and is
    /// recording outside rendering, that `buffers` holds this plan's local
    /// buffers, that `pipeline` came from [`Self::draw_pipeline`] for `d`,
    /// that earlier accesses to `d`'s bindings are synchronized with its
    /// graphics storage, index and compute accesses, and that `targets` is
    /// `None` or was made by this function for `plan` in this batch, whose
    /// earlier commands are submitted before `cmd` on this queue.
    pub(super) unsafe fn guest_draw(
        &mut self,
        plan: &Plan,
        buffers: &[Buffer],
        cmd: vk::CommandBuffer,
        (d, pipeline): (&GuestDraw, DrawPipeline),
        targets: &mut Option<Targets>,
    ) -> Result<Vec<Buffer>, Error> {
        let l = self.limits;
        let [x, y, width, height] = d.viewport;
        let [vx, vy] = l.viewport_bounds_range;
        // The images' extent is checked when `draw_targets` makes them.
        let fits = width <= l.max_viewport_dimensions[0] as f32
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
        let targets = self.draw_targets(plan, targets)?;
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
        let scissor = vk::Rect2D {
            offset: vk::Offset2D {
                x: sx as i32,
                y: sy as i32,
            },
            extent: vk::Extent2D {
                width: sw,
                height: sh,
            },
        };
        let area = if sw == 0 || sh == 0 {
            vk::Rect2D::default().extent(vk::Extent2D {
                width: 1,
                height: 1,
            })
        } else {
            scissor
        };
        let pass = Pass {
            pipeline,
            sets,
            targets,
            area,
            viewport: vk::Viewport {
                x,
                y,
                width,
                height,
                min_depth: 0.0,
                max_depth: 0.0,
            },
            scissor,
            vertices: d.vertices,
            instances: d.instances,
            indices,
        };
        // SAFETY: the preconditions give `cmd` and the synchronization of
        // the bindings' earlier writes with the draw's storage and index
        // reads, and `pipeline` from `draw_pipeline`. The sets above match
        // its layouts, and the modules check every buffer index against
        // `OpArrayLength` and read control words below `control_words()`,
        // which validation checked against the control lengths. `targets`
        // came from `draw_targets`, whose invariant gives an extent covering
        // every scissor of `plan`'s draws, at least 1x1 (this function's
        // precondition makes `targets` this plan's), so the nonempty `area`
        // (the scissor, or 1x1 at the origin) is inside it and the scissor
        // inside `area` or empty. The viewport is within the viewport limits
        // (checked above), with zero depths. The only earlier accesses to
        // `targets` are earlier draws' passes in this batch, each ending in
        // `record_pass`'s barrier into the compute stage, and the resolves
        // recorded after them, which only read in that stage. The index
        // binding holds exactly `vertices` indices (validation) at a
        // 4-aligned slice offset (admission) of a local buffer with index
        // usage. Pipeline selection checked the enabled full-index-range
        // feature for a UINT32 binding.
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
        let into = Resolved {
            buffer: buffers[target.group],
            first: (target.offset / 4) as u32,
            pitch: d.width,
            bgra: d.bgra,
        };
        // SAFETY: `cmd` records outside rendering (precondition) and
        // `self.resolve` came from `Resolve::new` on `self.gpu`. `record_pass`
        // left both targets in `SHADER_READ_ONLY_OPTIMAL` with the draw's
        // writes visible to compute sampled reads; the scissor lies inside
        // them (above), whose sides `draw_targets` checked are at most
        // `MAX_RESOLVE`, and inside the target (validation). The local buffer has storage
        // usage and at most `MAX_BYTES` (2^26) bytes, within 2^27. The
        // target slice holds `width * height` pixels, `pitch = width`, from
        // the 4-aligned word `first` (admission), so every scissor pixel's
        // word is inside it. The plan's barriers and the one above order
        // earlier accesses to the target with compute writes.
        unsafe {
            self.resolve
                .record(&mut self.gpu, cmd, &targets, scissor, &into)
        }?;
        Ok(controls)
    }

    /// The batch's draw targets, made at its first draw: big enough for
    /// every draw's scissor (at least 1x1), checked against the device's
    /// image, framebuffer and resolve limits.
    ///
    /// # Safety-usable invariant
    ///
    /// If `*made` is `None`, a success returns, and stores in `made`, new
    /// targets of extent `draw_extent(&plan.guest().draws)`, each side within
    /// `maxImageDimension2D`, the framebuffer limit and [`MAX_RESOLVE`].
    /// Otherwise it returns `*made` unchanged.
    fn draw_targets(&mut self, plan: &Plan, made: &mut Option<Targets>) -> Result<Targets, Error> {
        if let Some(t) = *made {
            return Ok(t);
        }
        let l = self.limits;
        let [width, height] = draw_extent(&plan.guest().draws);
        let side = |n: u32, framebuffer: u32| {
            n <= l.max_image_dimension2_d.min(framebuffer).min(MAX_RESOLVE)
        };
        if !side(width, l.max_framebuffer_width) || !side(height, l.max_framebuffer_height) {
            return Err(Error::Unsupported);
        }
        // SAFETY: every device supports both formats with these usages and
        // optimal tiling (`targets`' precondition, met by the spec's required
        // format support); the extent is nonzero (`draw_extent`) and within
        // the limits checked above.
        let t = unsafe { targets(&mut self.gpu, vk::Extent2D { width, height }) }?;
        *made = Some(t);
        Ok(t)
    }
}
