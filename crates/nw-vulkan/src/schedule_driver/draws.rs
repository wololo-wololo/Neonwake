//! The Vulkan driver's recording of guest draws (#142): each draw's
//! pipeline, descriptor sets, pass and resolve (`docs/GPU_SCHEDULING.md`,
//! Guest draws).

use super::Vulkan;
use crate::check::{Bound, storage_set_ranges};
use crate::draw::{
    DrawPipeline, MAX_RESOLVE, Pass, Raster, Resolved, Targets, draw_pipeline, record_pass, targets,
};
use crate::gpu::Buffer;
use crate::schedule::{Error, GuestDraw, GuestMesh, Plan};
use ash::vk;
use nw_shader::module_cache::Lowered;
use nw_shader::spirv::FIRST_BUFFER_BINDING;
use std::collections::HashMap;
use std::sync::Arc;
use vk::{
    AccessFlags2 as Flags, BufferUsageFlags as Usage, MemoryPropertyFlags as Memory,
    PipelineStageFlags2 as Stage,
};

/// The most workgroups one mesh draw launches with records of `words`
/// words: within `maxMeshWorkGroupCount[0]` (`count`),
/// `maxMeshWorkGroupTotalCount` (`total`) and 2^25 words (2^27 bytes, the
/// minimum `maxStorageBufferRange`), or `None` if that is zero. O(1).
pub(super) fn mesh_chunk(count: u32, total: u32, words: u32) -> Option<u32> {
    let records = (1u32 << 25).checked_div(words)?;
    Some(count.min(total).min(records)).filter(|&n| n > 0)
}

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
        // A mesh module's launch buffer is one more binding.
        let launch = u32::from(v.mesh.is_some());
        let enabled = f.graphics_stores
            && f.demote_to_helper
            && f.quad_control
            && f.maximal_reconvergence
            && (!p.barycentric || f.fragment_barycentric)
            && (!(v.int64 || p.int64) || f.shader_int64)
            && FIRST_BUFFER_BINDING + (v.buffers + launch).max(p.buffers) <= per_stage
            && 2 * FIRST_BUFFER_BINDING + v.buffers + launch + p.buffers
                <= self.limits.max_descriptor_set_storage_buffers;
        if !enabled {
            return Err(Error::Unsupported);
        }
        match v.mesh_requirements() {
            // The executor checked the mesh gate before admission; this is
            // the pipeline's own precondition.
            Some(r) => {
                self.mesh_check(&r.into()).map_err(Error::Mesh)?;
                crate::guest::mesh_pixel_support(&self.profile, &self.limits, v, p)
                    .map_err(|_| Error::Unsupported)?;
            }
            None => crate::guest::graphics_support(&self.profile, &self.limits, v, p, 1)
                .map_err(|_| Error::Unsupported)?,
        }
        // SAFETY: `validate_draw` checked a vertex or mesh module and a
        // pixel module from the emitter (their interfaces' stages), the
        // pixel one exporting only target 0 and reading only params the
        // other exports. For a vertex module `graphics_support` found the
        // device runs both with one target; for a mesh module `mesh_check`
        // passed `mesh::check` with `meshShader` enabled here, and
        // `mesh_pixel_support` the pixel module's own support. The checks
        // above found every feature they need enabled here and their
        // bindings, the launch binding included, within the descriptor
        // limits.
        // Validation caps each stage at 32 guest buffers. Those buffers,
        // one control binding and either the mesh launch binding or the
        // pixel attachment fit the mandatory per-stage resource limit of 128.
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
    /// recording outside rendering, that `d` is the draw selected by this
    /// operation in `plan`, that `buffers` holds this plan's local buffers,
    /// that `pipeline` came from [`Self::draw_pipeline`] for `d`,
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
        // A mesh module's control and buffer ranges; each chunk of its
        // launch records gets a set of its own below.
        let mut mesh_bound = Vec::new();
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
            controls.push(control);
            if k == 0 && d.mesh.is_some() {
                mesh_bound = bound;
                continue;
            }
            // SAFETY: `draw_pipeline` made set layout k with
            // `storage_set_layout` and one binding per range: the control
            // buffer and each of the stage's buffers. Each range is a
            // STORAGE_BUFFER range inside its local buffer (admission bounds
            // slices), aligned to the device's minimum and at most 2^27
            // bytes, checked above; the control buffer is whole.
            sets[k] = unsafe { storage_set_ranges(&mut self.gpu, pipeline.sets[k], &bound) }?;
        }
        let mesh = match &d.mesh {
            // SAFETY: admission validates `m` for the mesh module. Its set 0
            // layout has the control binding, the aligned, in-range stage
            // buffers above, then the launch binding. All are storage
            // bindings, and `record_pass` binds each chunk's set 0.
            Some(m) => unsafe { self.mesh_sets(m, pipeline.sets[0], mesh_bound) }?,
            None => Vec::new(),
        };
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
            mesh,
        };
        // SAFETY: the preconditions give `cmd` and the synchronization of
        // the bindings' earlier writes with the draw's storage and index
        // reads, and `pipeline` from `draw_pipeline`. The sets above match
        // its layouts, and the modules check every buffer index against
        // `OpArrayLength` and read control words below `control_words()`,
        // which validation checked against the control lengths. The targets
        // cover the plan's nonempty scissors, with at least 1x1 for an empty
        // one's render area. The validated target geometry bounds the
        // nonnegative scissor offsets and endpoints to i32. The viewport is
        // within the device's limits (checked above), with zero depths. The
        // earlier passes in this batch each made their attachment writes
        // available for compute reads, and their resolves only read the
        // images in that stage. The index slice holds exactly `vertices`
        // indices at a 4-aligned offset with index usage (admission), and
        // pipeline selection checked the full index range for UINT32.
        // For a mesh pipeline, validation excludes index drawing and
        // `mesh_sets` supplies live sets with whole launch records covering
        // each valid group count. `mesh_check` confirmed `meshShader` was
        // enabled, so `self.mesh` holds commands for this device. The
        // vertex path has no mesh chunks.
        unsafe { record_pass(&mut self.gpu, cmd, &pass, self.mesh.as_ref()) }?;
        let geometry = if d.mesh.is_some() {
            Stage::MESH_SHADER_EXT
        } else {
            Stage::VERTEX_SHADER
        };
        // The draw's storage writes, before the host reads the statuses and
        // before the resolve writes the target, which may share a local
        // buffer with a stage's buffers.
        // SAFETY: recording outside rendering; fixed supported scopes (the
        // mesh stage only for a mesh draw, whose `meshShader` is enabled).
        unsafe {
            self.gpu.barrier(
                cmd,
                (
                    geometry | Stage::FRAGMENT_SHADER,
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
        // writes visible to compute sampled reads. A nonempty scissor lies
        // inside those images, and their checked extent bounds its sides
        // by `MAX_RESOLVE`. The target slice holds `width * height` pixels
        // at pitch `width` from the 4-byte-aligned offset `first * 4`, and
        // validation puts every scissor pixel within it. The local buffer
        // has storage usage and at most `MAX_BYTES` (2^26) bytes, within
        // 2^27. The plan's barriers and the one above order earlier accesses
        // to the target with compute writes.
        unsafe {
            self.resolve
                .record(&mut self.gpu, cmd, &targets, scissor, &into)
        }?;
        Ok(controls)
    }

    /// A mesh draw's launches: its records split into chunks of at most
    /// `maxMeshWorkGroupCount[0]` and `maxMeshWorkGroupTotalCount`
    /// workgroups and 2^27 bytes (within `max_workgroups_per_dispatch`, as
    /// a chunk's word indices are below 2^25), each uploaded to a launch
    /// buffer of its own and bound after `bound` (the stage's control and
    /// buffer ranges) in a set of `layout`. O(records).
    ///
    /// # Safety
    ///
    /// `layout` must be a live set 0 of this device with one storage binding
    /// per range in `bound` and a final launch binding. `bound` starts with
    /// the mesh control range and holds only live storage buffer ranges
    /// meeting this device's alignment and size limits. `m` holds complete
    /// launch records of the module's validated layout.
    ///
    /// # Safety-usable invariant
    ///
    /// A success returns at least one entry (empty records are refused).
    /// Each entry's set is a new set
    /// of `layout` holding `bound` and then a whole host-visible storage
    /// buffer of exactly its count of records, a count from 1 to both mesh
    /// work-group count limits.
    unsafe fn mesh_sets(
        &mut self,
        m: &GuestMesh,
        layout: vk::DescriptorSetLayout,
        bound: Vec<Bound>,
    ) -> Result<Vec<(vk::DescriptorSet, u32)>, Error> {
        let limits = self
            .profile
            .details
            .as_ref()
            .and_then(|d| d.mesh.as_ref())
            .ok_or(Error::Unsupported)?;
        if m.records.is_empty() {
            return Err(Error::Invalid);
        }
        let per_chunk = mesh_chunk(
            limits.max_mesh_work_group_count[0],
            limits.max_mesh_work_group_total_count,
            m.words,
        )
        .ok_or(Error::Unsupported)?;
        let chunks = m.records.chunks(per_chunk as usize * m.words as usize);
        let mut draws = Vec::with_capacity(chunks.len());
        // The last range is each chunk's launch buffer in turn.
        let mut set_bound = bound;
        set_bound.push(set_bound[0]);
        for chunk in chunks {
            let bytes: Vec<u8> = chunk.iter().flat_map(|w| w.to_le_bytes()).collect();
            // SAFETY: nonempty (`validate_draw` refuses empty records, and
            // chunks are nonempty), one storage usage.
            let launch = unsafe {
                self.gpu
                    .buffer(bytes.len(), Usage::STORAGE_BUFFER, Memory::HOST_VISIBLE)
            }?;
            // SAFETY: new unmapped host-visible buffer of exactly this
            // length; submission makes the host write visible.
            unsafe { self.gpu.upload(launch, &bytes) }?;
            *set_bound.last_mut().expect("pushed above") = Bound::whole(launch);
            // SAFETY: `draw_pipeline` made `layout` with `storage_set_layout`
            // and one binding per range: the control buffer, each of the
            // stage's buffers and the launch buffer (the module's
            // `launch_binding`). The stage's ranges are as `guest_draw`
            // checked them; the launch buffer is whole, with storage usage,
            // and at most 2^27 bytes (`per_chunk`).
            let set = unsafe { storage_set_ranges(&mut self.gpu, layout, &set_bound) }?;
            draws.push((set, (chunk.len() / m.words as usize) as u32));
        }
        Ok(draws)
    }

    /// The batch's draw targets, made at its first draw: big enough for
    /// every draw's scissor (at least 1x1), checked against the device's
    /// image, framebuffer and resolve limits.
    ///
    /// # Safety-usable invariant
    ///
    /// If `*made` is `None`, a success returns, and stores in `made`, new
    /// targets of the plan's validated draw extent, each side within
    /// `maxImageDimension2D`, the framebuffer limit and [`MAX_RESOLVE`].
    /// Otherwise it returns `*made` unchanged.
    fn draw_targets(&mut self, plan: &Plan, made: &mut Option<Targets>) -> Result<Targets, Error> {
        if let Some(t) = *made {
            return Ok(t);
        }
        let l = self.limits;
        let [width, height] = plan.draw_extent().ok_or(Error::Invalid)?;
        let side = |n: u32, framebuffer: u32| {
            n <= l.max_image_dimension2_d.min(framebuffer).min(MAX_RESOLVE)
        };
        if !side(width, l.max_framebuffer_width) || !side(height, l.max_framebuffer_height) {
            return Err(Error::Unsupported);
        }
        // SAFETY: every device supports both formats with these usages and
        // optimal tiling (`targets`' precondition, met by the spec's required
        // format support). The plan's draw extent is nonzero and within
        // the limits checked above.
        let t = unsafe { targets(&mut self.gpu, vk::Extent2D { width, height }) }?;
        *made = Some(t);
        Ok(t)
    }
}

#[cfg(test)]
mod tests {
    use super::mesh_chunk;

    #[test]
    fn mesh_chunks_stay_within_every_limit() {
        // The smallest of the two counts and the 2^27-byte buffer bound.
        assert_eq!(mesh_chunk(1 << 22, 1 << 22, 1154), Some((1 << 25) / 1154));
        assert_eq!(mesh_chunk(100, 1 << 22, 1154), Some(100));
        assert_eq!(mesh_chunk(1 << 22, 7, 1154), Some(7));
        // A chunk's last word is inside its 2^27-byte buffer.
        let n = mesh_chunk(u32::MAX, u32::MAX, 1154).unwrap();
        assert!(u64::from(n) * 1154 <= 1 << 25);
        assert!(u64::from(n + 1) * 1154 > 1 << 25);
        // Nothing fits: refused, never a zero-sized chunk.
        assert_eq!(mesh_chunk(0, 1, 1), None);
        assert_eq!(mesh_chunk(1, 1, (1 << 25) + 1), None);
        assert_eq!(mesh_chunk(1, 1, 0), None);
    }
}
