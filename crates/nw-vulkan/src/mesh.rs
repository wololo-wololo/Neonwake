//! The device requirements of the mesh path (guest NGG programs that use
//! workgroup state, issue #88) and the gate that checks them.
//!
//! [`check`] compares a [`Requirements`] with a [`Profile`] and names the first
//! constraint the device fails. It reads only the profile, so it runs without
//! a device, and O(1) time and memory: the constraint list is fixed.

use std::fmt;

use ash::vk;

use crate::{Details, Profile};

/// `VK_EXT_mesh_shader` features and properties, as queried from the device.
/// Fields keep their Vulkan names in `snake_case`.
///
/// `max_mesh_work_group_count` and `max_mesh_work_group_total_count` limit
/// the workgroups of one draw, not a pipeline, so [`check`] does not use them:
/// the draw path must split a draw whose workgroups exceed them.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MeshProfile {
    pub mesh_shader: bool,
    pub task_shader: bool,
    pub max_mesh_work_group_total_count: u32,
    pub max_mesh_work_group_count: [u32; 3],
    pub max_mesh_work_group_invocations: u32,
    pub max_mesh_work_group_size: [u32; 3],
    pub max_mesh_shared_memory_size: u32,
    pub max_mesh_payload_and_shared_memory_size: u32,
    pub max_mesh_output_memory_size: u32,
    pub max_mesh_payload_and_output_memory_size: u32,
    pub max_mesh_output_components: u32,
    pub max_mesh_output_vertices: u32,
    pub max_mesh_output_primitives: u32,
    pub max_mesh_output_layers: u32,
    pub mesh_output_per_vertex_granularity: u32,
    pub mesh_output_per_primitive_granularity: u32,
    pub max_preferred_mesh_work_group_invocations: u32,
    pub prefers_local_invocation_vertex_output: bool,
    pub prefers_local_invocation_primitive_output: bool,
    pub prefers_compact_vertex_output: bool,
    pub prefers_compact_primitive_output: bool,
}

impl MeshProfile {
    pub(crate) fn new(
        features: &vk::PhysicalDeviceMeshShaderFeaturesEXT,
        properties: &vk::PhysicalDeviceMeshShaderPropertiesEXT,
    ) -> Self {
        let p = properties;
        Self {
            mesh_shader: features.mesh_shader == vk::TRUE,
            task_shader: features.task_shader == vk::TRUE,
            max_mesh_work_group_total_count: p.max_mesh_work_group_total_count,
            max_mesh_work_group_count: p.max_mesh_work_group_count,
            max_mesh_work_group_invocations: p.max_mesh_work_group_invocations,
            max_mesh_work_group_size: p.max_mesh_work_group_size,
            max_mesh_shared_memory_size: p.max_mesh_shared_memory_size,
            max_mesh_payload_and_shared_memory_size: p.max_mesh_payload_and_shared_memory_size,
            max_mesh_output_memory_size: p.max_mesh_output_memory_size,
            max_mesh_payload_and_output_memory_size: p.max_mesh_payload_and_output_memory_size,
            max_mesh_output_components: p.max_mesh_output_components,
            max_mesh_output_vertices: p.max_mesh_output_vertices,
            max_mesh_output_primitives: p.max_mesh_output_primitives,
            max_mesh_output_layers: p.max_mesh_output_layers,
            mesh_output_per_vertex_granularity: p.mesh_output_per_vertex_granularity,
            mesh_output_per_primitive_granularity: p.mesh_output_per_primitive_granularity,
            max_preferred_mesh_work_group_invocations: p.max_preferred_mesh_work_group_invocations,
            prefers_local_invocation_vertex_output: p.prefers_local_invocation_vertex_output
                == vk::TRUE,
            prefers_local_invocation_primitive_output: p.prefers_local_invocation_primitive_output
                == vk::TRUE,
            prefers_compact_vertex_output: p.prefers_compact_vertex_output == vk::TRUE,
            prefers_compact_primitive_output: p.prefers_compact_primitive_output == vk::TRUE,
        }
    }
}

/// What one mesh pipeline needs from the device. Task shaders are not used,
/// so the task payload is zero bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Requirements {
    /// The mesh workgroup's local size.
    pub local_size: [u32; 3],
    pub output_vertices: u32,
    pub output_primitives: u32,
    /// Minimum `maxMeshOutputComponents`, allowing for built-ins and the
    /// span through the highest declared output location.
    pub output_components: u32,
    /// Bytes of one output vertex and of one output primitive, counting every
    /// output except the primitive indices, with each location as 4 scalars of
    /// 4 bytes, as the spec's mesh-output formula counts them.
    pub vertex_output_bytes: u32,
    pub primitive_output_bytes: u32,
    /// Bytes of `Workgroup` variables.
    pub shared_memory_bytes: u32,
    /// Whether a `Workgroup` variable has a zero initializer, as lowered
    /// guest LDS does.
    pub zero_initialize_workgroup_memory: bool,
    /// The host subgroup size the pipeline requires, if any.
    pub subgroup_size: Option<u32>,
    /// Whether the pipeline requires full subgroups.
    pub full_subgroups: bool,
    /// Raw `VkSubgroupFeatureFlags` bits of the operations the mesh stage uses.
    pub subgroup_operations: u32,
    pub maximal_reconvergence: bool,
}

/// What a lowered guest mesh module needs ([`nw_shader::mesh`]), field for
/// field: `nw-shader` states the requirements without depending on this
/// crate, and the draw path checks them here before it builds a pipeline.
impl From<nw_shader::mesh::MeshRequirements> for Requirements {
    fn from(r: nw_shader::mesh::MeshRequirements) -> Self {
        Self {
            local_size: r.local_size,
            output_vertices: r.output_vertices,
            output_primitives: r.output_primitives,
            output_components: r.output_components,
            vertex_output_bytes: r.vertex_output_bytes,
            primitive_output_bytes: r.primitive_output_bytes,
            shared_memory_bytes: r.shared_memory_bytes,
            zero_initialize_workgroup_memory: r.zero_initialize_workgroup_memory,
            subgroup_size: r.subgroup_size,
            full_subgroups: r.full_subgroups,
            subgroup_operations: r.subgroup_operations,
            maximal_reconvergence: r.maximal_reconvergence,
        }
    }
}

impl Requirements {
    /// Output memory as the spec's mesh-output formula computes it: each
    /// count padded to the device's granularity, times its element size.
    /// Saturates at `u64::MAX` for oversized requirements, which remains above
    /// every Vulkan `u32` output-memory limit.
    pub fn output_memory(&self, mesh: &MeshProfile) -> u64 {
        let padded = |count: u32, granularity: u32| {
            u64::from(count).next_multiple_of(u64::from(granularity.max(1)))
        };
        let vertices = padded(
            self.output_vertices,
            mesh.mesh_output_per_vertex_granularity,
        )
        .saturating_mul(u64::from(self.vertex_output_bytes));
        let primitives = padded(
            self.output_primitives,
            mesh.mesh_output_per_primitive_granularity,
        )
        .saturating_mul(u64::from(self.primitive_output_bytes));
        vertices.saturating_add(primitives)
    }

    fn invocations(&self) -> u64 {
        self.local_size
            .iter()
            .fold(1_u64, |n, &d| n.saturating_mul(u64::from(d)))
    }
}

/// The first constraint a device failed. [`fmt::Display`] names it with the
/// device's value and the required one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rejection {
    /// The device does not support Vulkan 1.3.
    Vulkan13,
    /// The device lacks the named extension.
    Extension(&'static str),
    /// The device lacks the named feature.
    Feature(&'static str),
    /// A workgroup dimension must contain at least one invocation.
    ZeroLocalSize { axis: usize },
    /// The named limit is below the requirement.
    Limit {
        name: &'static str,
        device: u64,
        required: u64,
    },
    /// The named stage mask lacks the mesh stage.
    Stage(&'static str),
    /// The required subgroup size is not a power of two in the device's range.
    SubgroupSize { size: u32, min: u32, max: u32 },
    /// Full subgroups need the workgroup's X size to be a multiple of the
    /// subgroup size.
    PartialSubgroup { local_x: u32, size: u32 },
    /// Raw `VkSubgroupFeatureFlags` bits the device does not support.
    SubgroupOperations { missing: u32 },
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Vulkan13 => f.write_str("Vulkan 1.3 is not supported"),
            Self::Extension(name) => write!(f, "{name} is not supported"),
            Self::Feature(name) => write!(f, "{name} is not supported"),
            Self::ZeroLocalSize { axis } => write!(f, "local size[{axis}] must be nonzero"),
            Self::Limit {
                name,
                device,
                required,
            } => write!(f, "{name} {device} < required {required}"),
            Self::Stage(name) => write!(f, "{name} does not include MESH"),
            Self::SubgroupSize { size, min, max } => write!(
                f,
                "required subgroup size {size} is not a power of two in {min}..={max}"
            ),
            Self::PartialSubgroup { local_x, size } => write!(
                f,
                "full subgroups: local size X {local_x} is not a multiple of subgroup size {size}"
            ),
            Self::SubgroupOperations { missing } => {
                write!(f, "subgroupSupportedOperations lacks bits {missing:#x}")
            }
        }
    }
}

fn feature(details: &Details, name: &'static str) -> Result<(), Rejection> {
    let on = details.features.iter().any(|&(n, on)| n == name && on);
    if on {
        Ok(())
    } else {
        Err(Rejection::Feature(name))
    }
}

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

/// Checks `required` against `profile`, in a fixed order: version, extension,
/// features, workgroup limits, output limits, memory, subgroups, then
/// reconvergence. Returns the first failure. O(1).
pub fn check(profile: &Profile, required: &Requirements) -> Result<(), Rejection> {
    let details = profile.details.as_ref().ok_or(Rejection::Vulkan13)?;
    let mesh = details
        .mesh
        .as_ref()
        .ok_or(Rejection::Extension("VK_EXT_mesh_shader"))?;
    if !mesh.mesh_shader {
        return Err(Rejection::Feature("meshShader"));
    }
    let [x, y, z] = required.local_size;
    if let Some(axis) = required.local_size.iter().position(|&size| size == 0) {
        return Err(Rejection::ZeroLocalSize { axis });
    }
    let [max_x, max_y, max_z] = mesh.max_mesh_work_group_size;
    limit("maxMeshWorkGroupSize[0]", max_x.into(), x.into())?;
    limit("maxMeshWorkGroupSize[1]", max_y.into(), y.into())?;
    limit("maxMeshWorkGroupSize[2]", max_z.into(), z.into())?;
    let invocations = required.invocations();
    limit(
        "maxMeshWorkGroupInvocations",
        mesh.max_mesh_work_group_invocations.into(),
        invocations,
    )?;
    limit(
        "maxMeshOutputVertices",
        mesh.max_mesh_output_vertices.into(),
        required.output_vertices.into(),
    )?;
    limit(
        "maxMeshOutputPrimitives",
        mesh.max_mesh_output_primitives.into(),
        required.output_primitives.into(),
    )?;
    limit(
        "maxMeshOutputComponents",
        mesh.max_mesh_output_components.into(),
        required.output_components.into(),
    )?;
    let shared = u64::from(required.shared_memory_bytes);
    limit(
        "maxMeshSharedMemorySize",
        mesh.max_mesh_shared_memory_size.into(),
        shared,
    )?;
    // No task shader, so the payload is empty.
    limit(
        "maxMeshPayloadAndSharedMemorySize",
        mesh.max_mesh_payload_and_shared_memory_size.into(),
        shared,
    )?;
    if required.zero_initialize_workgroup_memory {
        feature(details, "shaderZeroInitializeWorkgroupMemory")?;
    }
    let output = required.output_memory(mesh);
    limit(
        "maxMeshOutputMemorySize",
        mesh.max_mesh_output_memory_size.into(),
        output,
    )?;
    limit(
        "maxMeshPayloadAndOutputMemorySize",
        mesh.max_mesh_payload_and_output_memory_size.into(),
        output,
    )?;
    let stage = vk::ShaderStageFlags::MESH_EXT.as_raw();
    if let Some(size) = required.subgroup_size {
        feature(details, "subgroupSizeControl")?;
        if details.required_subgroup_stages & stage == 0 {
            return Err(Rejection::Stage("requiredSubgroupSizeStages"));
        }
        let (min, max) = (details.min_subgroup_size, details.max_subgroup_size);
        if !size.is_power_of_two() || !(min..=max).contains(&size) {
            return Err(Rejection::SubgroupSize { size, min, max });
        }
        // VUID-VkPipelineShaderStageCreateInfo-pNext-02756 applies
        // `maxComputeWorkgroupSubgroups` to mesh stages too.
        limit(
            "maxComputeWorkgroupSubgroups",
            details.max_workgroup_subgroups.into(),
            invocations.div_ceil(size.into()),
        )?;
    }
    if required.full_subgroups {
        feature(details, "computeFullSubgroups")?;
        // With a required size, the X size must be a multiple of it (VUID
        // 02757). Decision: without one, require a multiple of
        // `maxSubgroupSize`, the rule when the size may vary (02758), because
        // SPIR-V 1.6 modules, which `nw-shader` emits, may run with a varying
        // subgroup size as if `ALLOW_VARYING_SUBGROUP_SIZE` were set. A
        // multiple of the maximum is also a multiple of the default size
        // (02759), as both are powers of two, so the stricter rule is always
        // valid.
        let size = required.subgroup_size.unwrap_or(details.max_subgroup_size);
        if size == 0 || x % size != 0 {
            return Err(Rejection::PartialSubgroup { local_x: x, size });
        }
    }
    let operations = required.subgroup_operations;
    if operations != 0 {
        if details.subgroup_stages & stage == 0 {
            return Err(Rejection::Stage("subgroupSupportedStages"));
        }
        let missing = operations & !details.subgroup_operations;
        if missing != 0 {
            return Err(Rejection::SubgroupOperations { missing });
        }
    }
    if required.maximal_reconvergence {
        feature(details, "shaderMaximalReconvergence")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vk::SubgroupFeatureFlags as Ops;

    /// A device with the RTX 4070 Ti SUPER's mesh limits as recorded in the docs.
    fn device() -> Profile {
        let mut profile = crate::tests::profile(Some(Vec::new()));
        let details = profile.details.as_mut().unwrap();
        details.features = vec![
            ("subgroupSizeControl", true),
            ("computeFullSubgroups", true),
            ("shaderMaximalReconvergence", true),
            ("shaderZeroInitializeWorkgroupMemory", true),
        ];
        details.subgroup_size = 32;
        details.min_subgroup_size = 32;
        details.max_subgroup_size = 32;
        details.max_workgroup_subgroups = 32;
        let mesh = vk::ShaderStageFlags::MESH_EXT.as_raw();
        details.required_subgroup_stages = mesh;
        details.subgroup_stages = mesh;
        details.subgroup_operations = (Ops::BASIC | Ops::BALLOT).as_raw();
        details.mesh = Some(MeshProfile {
            mesh_shader: true,
            max_mesh_work_group_invocations: 128,
            max_mesh_work_group_size: [128, 128, 128],
            max_mesh_shared_memory_size: 28672,
            max_mesh_payload_and_shared_memory_size: 28672,
            max_mesh_output_memory_size: 32768,
            max_mesh_payload_and_output_memory_size: 48128,
            max_mesh_output_components: 128,
            max_mesh_output_vertices: 256,
            max_mesh_output_primitives: 256,
            mesh_output_per_vertex_granularity: 32,
            mesh_output_per_primitive_granularity: 32,
            ..MeshProfile::default()
        });
        profile
    }

    /// The Paired shape at host subgroup size 32: four guest wave64 waves in
    /// 128 invocations, 256 vertices and primitives. On the RTX 4070 Ti SUPER its
    /// 32768 output bytes leave 128 bytes per vertex and primitive pair at
    /// 256/256. `CullPrimitiveEXT` takes 16 bytes per primitive, so each
    /// vertex has 112: `Position` and six params. More exports need a smaller
    /// guest subgroup.
    fn requirements() -> Requirements {
        Requirements {
            local_size: [128, 1, 1],
            output_vertices: 256,
            output_primitives: 256,
            // `Position`, six params and `CullPrimitiveEXT`, 4 each.
            output_components: 32,
            vertex_output_bytes: 112,
            primitive_output_bytes: 16,
            shared_memory_bytes: 16384,
            // Lowered guest LDS is zero-initialized.
            zero_initialize_workgroup_memory: true,
            subgroup_size: Some(32),
            full_subgroups: true,
            subgroup_operations: (Ops::BASIC | Ops::BALLOT).as_raw(),
            maximal_reconvergence: true,
        }
    }

    fn mesh(profile: &mut Profile) -> &mut MeshProfile {
        profile.details.as_mut().unwrap().mesh.as_mut().unwrap()
    }

    fn details(profile: &mut Profile) -> &mut Details {
        profile.details.as_mut().unwrap()
    }

    fn rejected(profile: &Profile, required: &Requirements) -> String {
        check(profile, required).unwrap_err().to_string()
    }

    #[test]
    fn the_paired_shape_at_subgroup_32_fits_the_recorded_device() {
        assert_eq!(check(&device(), &requirements()), Ok(()));
    }

    /// The emitter's own requirements, converted: every authored NGG
    /// fixture lowered `Paired` fits the recorded device, and the same
    /// module lowered `Native` is refused by its subgroup size.
    #[test]
    fn lowered_fixtures_convert_and_meet_the_gate() {
        use nw_shader::{
            mesh::{MeshLowering, MeshShape},
            spirv,
            testing::{compile_planned, ngg},
            wave::WaveLowering,
        };
        let mut profile = device();
        // The fixtures read other lanes (`v_readlane`), which needs SHUFFLE
        // in the mesh stage; both local GPUs report it.
        details(&mut profile).subgroup_operations |= Ops::SHUFFLE.as_raw();
        for (fixture, waves) in ngg::all() {
            let (function, plan) =
                compile_planned(&fixture.code(), ngg::CODE_ADDRESS, &fixture.options()).unwrap();
            let lowered = |wave| {
                let shape = MeshShape::new(&fixture.module, MeshLowering { wave, waves }).unwrap();
                let module = spirv::emit_mesh(&function, &plan, shape).unwrap();
                let shader = module.interface().mesh_requirements().unwrap();
                let required = Requirements::from(shader);
                assert_eq!(required.local_size, shader.local_size);
                assert_eq!(required.subgroup_size, shader.subgroup_size);
                required
            };
            let paired = lowered(WaveLowering::Paired);
            assert_eq!(paired.local_size, [32, waves, 1]);
            assert_eq!(check(&profile, &paired), Ok(()), "{}", fixture.name);
            // Native: twice the invocations, past the device's 128 at four
            // waves, and a subgroup size it lacks.
            let native = lowered(WaveLowering::Native { subgroup: 64 });
            let refusal = if waves * 64 > 128 {
                Rejection::Limit {
                    name: "maxMeshWorkGroupInvocations",
                    device: 128,
                    required: u64::from(waves * 64),
                }
            } else {
                Rejection::SubgroupSize {
                    size: 64,
                    min: 32,
                    max: 32,
                }
            };
            assert_eq!(check(&profile, &native), Err(refusal), "{}", fixture.name);
        }
    }

    #[test]
    fn emitted_mesh_cull_location_counts_toward_both_output_memory_limits() {
        use nw_gpu::ngg::{OutputPrimitive, Passthrough, ProvokingVertex};
        use nw_shader::{
            mesh::{MeshLowering, MeshShape},
            spirv,
            testing::{asm::*, compile_planned, ngg},
            translate::TranslateOptions,
            wave::WaveLowering,
        };

        // Position plus eleven user locations and the per-primitive cull
        // location. At 256 vertices and primitives this exceeds even the
        // minimum maxMeshPayloadAndOutputMemorySize of 48,128 bytes.
        let mut stage = ngg::module(
            OutputPrimitive::TriStrip,
            ProvokingVertex::First,
            Passthrough::NoMessage,
        );
        stage.exports.param_count_minus_one = 10;
        let mut code = vec![vop1(OP_V_MOV_B32, 20, F_ONE)];
        for target in 32..43 {
            code.extend(exp(target, 0xF, [20; 4], false, false));
        }
        code.extend(exp(12, 0xF, [20; 4], true, false));
        code.push(S_ENDPGM);
        let options = TranslateOptions::ngg(&stage);
        let (function, plan) = compile_planned(&code, ngg::CODE_ADDRESS, &options).unwrap();
        let shape = MeshShape::new(
            &stage,
            MeshLowering {
                wave: WaveLowering::Paired,
                waves: 4,
            },
        )
        .unwrap();
        let module = spirv::emit_mesh(&function, &plan, shape).unwrap();
        let required = Requirements::from(module.interface().mesh_requirements().unwrap());
        assert_eq!(required.output_components, 13 * 4);
        const OUTPUT_MEMORY: u32 = 256 * 13 * 16;
        let mut profile = device();
        mesh(&mut profile).max_mesh_output_memory_size = OUTPUT_MEMORY;
        mesh(&mut profile).max_mesh_payload_and_output_memory_size = OUTPUT_MEMORY;
        assert_eq!(check(&profile, &required), Ok(()));

        mesh(&mut profile).max_mesh_output_memory_size -= 1;
        assert_eq!(
            check(&profile, &required),
            Err(Rejection::Limit {
                name: "maxMeshOutputMemorySize",
                device: u64::from(OUTPUT_MEMORY - 1),
                required: u64::from(OUTPUT_MEMORY),
            })
        );
        mesh(&mut profile).max_mesh_output_memory_size = OUTPUT_MEMORY;
        mesh(&mut profile).max_mesh_payload_and_output_memory_size -= 1;
        assert_eq!(
            check(&profile, &required),
            Err(Rejection::Limit {
                name: "maxMeshPayloadAndOutputMemorySize",
                device: u64::from(OUTPUT_MEMORY - 1),
                required: u64::from(OUTPUT_MEMORY),
            })
        );
    }

    #[test]
    fn oversized_invocation_count_never_wraps_or_panics() {
        let mut required = requirements();
        required.local_size = [u32::MAX; 3];
        assert_eq!(required.invocations(), u64::MAX);
    }

    #[test]
    fn oversized_output_memory_never_wraps_or_panics() {
        let mut required = requirements();
        required.output_vertices = u32::MAX;
        required.output_primitives = u32::MAX;
        required.vertex_output_bytes = u32::MAX;
        required.primitive_output_bytes = u32::MAX;
        assert_eq!(
            required.output_memory(device().details.as_ref().unwrap().mesh.as_ref().unwrap()),
            u64::MAX
        );
        let mut profile = device();
        mesh(&mut profile).mesh_output_per_vertex_granularity = u32::MAX - 1;
        required.output_primitives = 0;
        assert_eq!(required.output_memory(mesh(&mut profile)), u64::MAX);
        required.output_primitives = u32::MAX;
        required.output_vertices = 0;
        mesh(&mut profile).mesh_output_per_primitive_granularity = u32::MAX - 1;
        assert_eq!(required.output_memory(mesh(&mut profile)), u64::MAX);
    }

    #[test]
    fn zero_local_dimensions_are_rejected() {
        for axis in 0..3 {
            let mut required = requirements();
            required.local_size[axis] = 0;
            assert_eq!(
                check(&device(), &required),
                Err(Rejection::ZeroLocalSize { axis })
            );
        }
    }

    #[test]
    fn a_seventh_param_needs_a_smaller_subgroup() {
        let mut required = requirements();
        required.vertex_output_bytes += 16;
        required.output_components += 4;
        assert_eq!(
            rejected(&device(), &required),
            "maxMeshOutputMemorySize 32768 < required 36864"
        );
        required.output_vertices = 128;
        required.output_primitives = 128;
        assert_eq!(check(&device(), &required), Ok(()));
    }

    #[test]
    fn missing_version_extension_and_features_are_named() {
        let required = requirements();
        assert_eq!(
            rejected(&crate::tests::profile(None), &required),
            "Vulkan 1.3 is not supported"
        );
        let mut profile = device();
        details(&mut profile).mesh = None;
        assert_eq!(
            rejected(&profile, &required),
            "VK_EXT_mesh_shader is not supported"
        );
        let mut profile = device();
        mesh(&mut profile).mesh_shader = false;
        assert_eq!(rejected(&profile, &required), "meshShader is not supported");
        for name in [
            "shaderZeroInitializeWorkgroupMemory",
            "subgroupSizeControl",
            "computeFullSubgroups",
            "shaderMaximalReconvergence",
        ] {
            let mut profile = device();
            details(&mut profile).features.retain(|&(n, _)| n != name);
            assert_eq!(
                rejected(&profile, &required),
                format!("{name} is not supported")
            );
            // A feature listed as unsupported is rejected the same way.
            let mut profile = device();
            details(&mut profile).features.push((name, false));
            details(&mut profile)
                .features
                .retain(|&(n, on)| n != name || !on);
            assert_eq!(
                rejected(&profile, &required),
                format!("{name} is not supported")
            );
        }
    }

    #[test]
    fn each_limit_names_the_device_value_and_the_requirement() {
        type Case = (fn(&mut MeshProfile), fn(&mut Requirements), &'static str);
        let cases: [Case; 13] = [
            (
                |m| m.max_mesh_work_group_size[0] = 64,
                |_| {},
                "maxMeshWorkGroupSize[0] 64 < required 128",
            ),
            (
                |m| m.max_mesh_work_group_size[1] = 1,
                |r| r.local_size = [32, 2, 1],
                "maxMeshWorkGroupSize[1] 1 < required 2",
            ),
            (
                |m| m.max_mesh_work_group_size[2] = 0,
                |_| {},
                "maxMeshWorkGroupSize[2] 0 < required 1",
            ),
            (
                |m| m.max_mesh_work_group_invocations = 127,
                |_| {},
                "maxMeshWorkGroupInvocations 127 < required 128",
            ),
            (
                |m| m.max_mesh_output_vertices = 128,
                |_| {},
                "maxMeshOutputVertices 128 < required 256",
            ),
            (
                |m| m.max_mesh_output_primitives = 255,
                |_| {},
                "maxMeshOutputPrimitives 255 < required 256",
            ),
            (
                |m| m.max_mesh_output_components = 31,
                |_| {},
                "maxMeshOutputComponents 31 < required 32",
            ),
            (
                |m| m.max_mesh_shared_memory_size = 16383,
                |_| {},
                "maxMeshSharedMemorySize 16383 < required 16384",
            ),
            (
                |m| m.max_mesh_payload_and_shared_memory_size = 1,
                |_| {},
                "maxMeshPayloadAndSharedMemorySize 1 < required 16384",
            ),
            (
                |m| m.max_mesh_output_memory_size = 32767,
                |_| {},
                "maxMeshOutputMemorySize 32767 < required 32768",
            ),
            (
                |m| m.max_mesh_payload_and_output_memory_size = 100,
                |_| {},
                "maxMeshPayloadAndOutputMemorySize 100 < required 32768",
            ),
            // 3 vertices pad to 32 at 32-vertex granularity: 32 * 112 + 0.
            (
                |m| m.max_mesh_output_memory_size = 3583,
                |r| {
                    r.output_vertices = 3;
                    r.output_primitives = 1;
                    r.primitive_output_bytes = 0;
                },
                "maxMeshOutputMemorySize 3583 < required 3584",
            ),
            // Per-primitive bytes count too: 32 * 112 + 32 * 16.
            (
                |m| m.max_mesh_output_memory_size = 4095,
                |r| {
                    r.output_vertices = 3;
                    r.output_primitives = 1;
                },
                "maxMeshOutputMemorySize 4095 < required 4096",
            ),
        ];
        for (device_change, requirement_change, message) in cases {
            let mut profile = device();
            device_change(mesh(&mut profile));
            let mut required = requirements();
            requirement_change(&mut required);
            assert_eq!(rejected(&profile, &required), message);
        }
    }

    #[test]
    fn subgroup_constraints_are_named() {
        let mut profile = device();
        details(&mut profile).required_subgroup_stages = vk::ShaderStageFlags::COMPUTE.as_raw();
        assert_eq!(
            rejected(&profile, &requirements()),
            "requiredSubgroupSizeStages does not include MESH"
        );

        let mut required = requirements();
        required.subgroup_size = Some(64);
        assert_eq!(
            rejected(&device(), &required),
            "required subgroup size 64 is not a power of two in 32..=32"
        );
        let mut profile = device();
        details(&mut profile).max_subgroup_size = 64;
        required.subgroup_size = Some(48);
        assert_eq!(
            rejected(&profile, &required),
            "required subgroup size 48 is not a power of two in 32..=64"
        );

        let mut profile = device();
        details(&mut profile).max_workgroup_subgroups = 3;
        assert_eq!(
            rejected(&profile, &requirements()),
            "maxComputeWorkgroupSubgroups 3 < required 4"
        );

        let mut required = requirements();
        required.local_size = [48, 1, 1];
        assert_eq!(
            rejected(&device(), &required),
            "full subgroups: local size X 48 is not a multiple of subgroup size 32"
        );
        // Without a required size, the maximum subgroup size applies.
        required.subgroup_size = None;
        assert_eq!(
            rejected(&device(), &required),
            "full subgroups: local size X 48 is not a multiple of subgroup size 32"
        );
        required.full_subgroups = false;
        assert_eq!(check(&device(), &required), Ok(()));
        // A multiple of the default size is not enough when the size can
        // reach 64.
        let mut profile = device();
        details(&mut profile).max_subgroup_size = 64;
        let mut required = requirements();
        required.subgroup_size = None;
        required.local_size = [32, 1, 1];
        assert_eq!(
            rejected(&profile, &required),
            "full subgroups: local size X 32 is not a multiple of subgroup size 64"
        );
        required.local_size = [64, 1, 1];
        assert_eq!(check(&profile, &required), Ok(()));

        let mut profile = device();
        details(&mut profile).subgroup_stages = vk::ShaderStageFlags::COMPUTE.as_raw();
        assert_eq!(
            rejected(&profile, &requirements()),
            "subgroupSupportedStages does not include MESH"
        );
        let mut profile = device();
        details(&mut profile).subgroup_operations = Ops::BASIC.as_raw();
        assert_eq!(
            rejected(&profile, &requirements()),
            "subgroupSupportedOperations lacks bits 0x8"
        );
    }

    #[test]
    fn unrequested_capabilities_are_not_checked() {
        let mut profile = device();
        let details = details(&mut profile);
        details.features.clear();
        details.required_subgroup_stages = 0;
        details.subgroup_stages = 0;
        details.subgroup_operations = 0;
        let required = Requirements {
            subgroup_size: None,
            full_subgroups: false,
            subgroup_operations: 0,
            maximal_reconvergence: false,
            zero_initialize_workgroup_memory: false,
            ..requirements()
        };
        assert_eq!(check(&profile, &required), Ok(()));
    }

    #[test]
    fn the_first_failing_constraint_is_reported() {
        let mut profile = device();
        mesh(&mut profile).max_mesh_output_vertices = 1;
        mesh(&mut profile).max_mesh_output_primitives = 1;
        details(&mut profile).features.clear();
        assert_eq!(
            rejected(&profile, &requirements()),
            "maxMeshOutputVertices 1 < required 256"
        );
    }
}
