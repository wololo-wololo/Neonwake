//! Compiler integration with canonical Neonwake memory.
//!
//! Capture under a CPU lease, then release it before compilation. Code and
//! descriptor reads during compilation see only those immutable captured bytes.
//! Version checks are advisory cache checks, not a submission authorization: a
//! runtime must retain fresh memory leases through its own submission boundary.

use crate::{CodeSource, Program, resources, translate};
use nw_memory::{BackingId, ByteRange, Mapping, Memory};

/// Bound the compiler's input before CFG construction. Larger programs need an
/// explicitly reviewed budget; the raw instruction inspector still accepts 1 MiB.
pub const MAX_COMPILE_INSTRUCTIONS: usize = 16_384;
pub const MAX_CONTROL_FLOW_INSTRUCTIONS: usize = 1_024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Memory(nw_memory::Error),
    InvalidRange,
    CompileBudget,
    InvalidOptions,
    Decode(crate::DecodeError),
    UnsupportedOpcode {
        pc: u32,
    },
    Translate(translate::TranslateError),
    MissingDescriptorData,
    InvalidUserData,
    Materialize(resources::MaterializationError),
    /// A thread with a large stack couldn't be started.
    NoLargeStack,
}

impl From<nw_memory::Error> for Error {
    fn from(error: nw_memory::Error) -> Self {
        Self::Memory(error)
    }
}

/// Canonical identity of captured code or resource data. A remap and an alias
/// write invalidate independently: mapping generation and backing version matter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub mapping: Mapping,
    pub range: ByteRange,
    pub backing: BackingId,
    pub version: u64,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    identity: Identity,
    bytes: Vec<u8>,
}

/// Capturing and checking take a shared read lease. Never do either while this
/// thread holds an exclusive lease on the same backing: it would wait for itself.
impl Snapshot {
    /// One mapping per snapshot. This rejects cross-mapping requests instead of
    /// combining bytes from different points in time or acquiring leases in a cycle.
    /// Multiple descriptor snapshots are not implicitly claimed to be simultaneous.
    pub fn capture(memory: &Memory, mapping: Mapping, range: ByteRange) -> Result<Self, Error> {
        Self::capture_with(memory, mapping, range, Memory::lease_read)
    }

    /// [`Self::capture`] without waiting: fails with `Busy` while a writer
    /// holds the backing, so it is safe on any thread.
    pub fn try_capture(memory: &Memory, mapping: Mapping, range: ByteRange) -> Result<Self, Error> {
        Self::capture_with(memory, mapping, range, Memory::try_lease_read)
    }

    fn capture_with(
        memory: &Memory,
        mapping: Mapping,
        range: ByteRange,
        lease: fn(&Memory, Mapping) -> Result<nw_memory::CpuLease, nw_memory::Error>,
    ) -> Result<Self, Error> {
        if range.len() > crate::MAX_CODE_BYTES as u64
            || !range.len().is_multiple_of(4)
            || !range.start().0.is_multiple_of(4)
        {
            return Err(Error::InvalidRange);
        }
        let lease = lease(memory, mapping)?;
        let mut bytes = vec![0; range.len() as usize];
        lease.read(range.start(), &mut bytes)?;
        let (backing, version) = lease.backing_version()?;
        Ok(Self {
            identity: Identity {
                mapping,
                range,
                backing,
                version,
            },
            bytes,
        })
    }

    pub fn identity(&self) -> Identity {
        self.identity
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Revalidate the original mapping (including read permission) and backing.
    /// Conservatively invalidates on any write to the same canonical backing.
    pub fn is_current(&self, memory: &Memory) -> Result<bool, Error> {
        self.identity.is_current(memory)
    }
}

impl Identity {
    /// Whether bytes captured with this identity are still current: see
    /// [`Snapshot::is_current`]. Takes the same shared read lease.
    pub fn is_current(&self, memory: &Memory) -> Result<bool, Error> {
        let lease = memory.lease_read(self.mapping)?;
        lease.read(self.range.start(), &mut [0u8; 1])?;
        let current = lease.backing_version()?;
        Ok(current == (self.backing, self.version))
    }
}

impl CodeSource for Snapshot {
    fn read_u32(&self, address: u64) -> Option<u32> {
        if !address.is_multiple_of(4) {
            return None;
        }
        let offset = usize::try_from(address.checked_sub(self.identity.range.start().0)?).ok()?;
        let bytes = self.bytes.get(offset..offset.checked_add(4)?)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }
}

/// Verified SSA and the exact code snapshot that produced it. No device objects,
/// host pointers, live mapping leases, or interpreted data memory are retained.
#[derive(Clone, Debug)]
pub struct CompiledShader {
    pub source: Snapshot,
    pub program: Program,
    pub compiled: translate::Compiled,
}

/// Compile the captured program to structured, verified SSA. The low-level
/// compiler remains available for synthetic experiments; guest-facing use goes
/// through this strict boundary. Runtime loads stay symbolic except reads from
/// this explicit immutable code object, including its embedded constant tables.
pub fn compile(
    source: Snapshot,
    options: &translate::TranslateOptions,
) -> Result<CompiledShader, Error> {
    check_options(options)?;
    let program = decode(&source)?;
    translate_program(source, program, options)
}

/// Rejects options outside the strict compiler profile.
pub(crate) fn check_options(options: &translate::TranslateOptions) -> Result<(), Error> {
    use translate::InputValue;
    if !matches!(options.wave_size, 32 | 64)
        || !options.strict_mode_writes
        || options.fast_transcendental
        || options.native_ftz
        || options.host_float != crate::opt::denorm::HostFloat::NONE
        || options.float_rules != translate::float_rules::ALL
        || options.sgprs.len() > 128
        || options.vgprs.len() > 256
        || options
            .sgprs
            .iter()
            .any(|(r, v)| *r >= 128 || matches!(v, InputValue::UserData(n) if *n >= 128))
        || options
            .vgprs
            .iter()
            .any(|(r, v)| *r >= 256 || matches!(v, InputValue::UserData(n) if *n >= 128))
    {
        return Err(Error::InvalidOptions);
    }
    Ok(())
}

fn check_code_budget(source: &Snapshot) -> Result<(), Error> {
    // A one-dword minimum means this also bounds decoding before any CFG work.
    if source.bytes.len() / 4 > MAX_COMPILE_INSTRUCTIONS {
        return Err(Error::CompileBudget);
    }
    Ok(())
}

/// Decodes the captured program within the compile budgets.
pub(crate) fn decode(source: &Snapshot) -> Result<Program, Error> {
    check_code_budget(source)?;
    let (program, _) = crate::program::decode_segment(
        source,
        source.identity.range.start().0,
        Some(source.bytes.len() as u32),
        true,
    )
    .map_err(Error::Decode)?;
    let mut control_flow = 0;
    for instruction in &program.instructions {
        if instruction.opcode.is_raw() {
            return Err(Error::UnsupportedOpcode { pc: instruction.pc });
        }
        if crate::ir::branch::is_branch(instruction)
            || crate::cfg::calls::is_call(instruction)
            || crate::ir::branch::is_computed_jump(instruction)
        {
            control_flow += 1;
        }
    }
    if control_flow > MAX_CONTROL_FLOW_INSTRUCTIONS {
        return Err(Error::CompileBudget);
    }
    Ok(program)
}

/// Translates a program [`decode`] returned for `source` with options
/// [`check_options`] accepted.
pub(crate) fn translate_program(
    source: Snapshot,
    program: Program,
    options: &translate::TranslateOptions,
) -> Result<CompiledShader, Error> {
    let compiled = crate::stack::with_large_stack(|| {
        translate::compile_checked(&program, options, Some(&source))
    })
    .map_err(|_| Error::NoLargeStack)?
    .map_err(Error::Translate)?;
    Ok(CompiledShader {
        source,
        program,
        compiled,
    })
}

/// Check the compiler's input before decoding or retaining it in a queued job.
pub(crate) fn check_compile_input(
    source: &Snapshot,
    options: &translate::TranslateOptions,
) -> Result<(), Error> {
    check_options(options)?;
    check_code_budget(source)
}

/// Resolve descriptors from one explicit memory snapshot. No live reader or
/// speculative GPU-owned data is supplied. Even if an upstream fallback could
/// produce a placeholder descriptor, a missing snapshot read fails this boundary.
pub fn materialize(
    plan: &resources::ShaderResourcePlan,
    user_data: &[u32],
    snapshot: &Snapshot,
) -> Result<
    (
        resources::ResourceSnapshot,
        resources::ResourceSpecialization,
    ),
    Error,
> {
    materialize_with(plan, user_data, &|address| snapshot.read_u32(address))
}

/// [`materialize`] reading descriptor words through `read`, which returns
/// `None` for a word it cannot supply. The caller owns the reads' timing: an
/// executor reads canonical memory at the launch's execution point, after
/// every earlier command that could write those words has published. As with
/// a snapshot, any missing word fails with [`Error::MissingDescriptorData`].
pub fn materialize_with(
    plan: &resources::ShaderResourcePlan,
    user_data: &[u32],
    read: &(dyn Fn(u64) -> Option<u32> + Sync),
) -> Result<
    (
        resources::ResourceSnapshot,
        resources::ResourceSpecialization,
    ),
    Error,
> {
    if user_data.len() < plan.user_data_count() as usize || user_data.len() > 128 {
        return Err(Error::InvalidUserData);
    }
    crate::stack::with_large_stack(|| materialize_checked(plan, user_data, read))
        .map_err(|_| Error::NoLargeStack)?
}

fn materialize_checked(
    plan: &resources::ShaderResourcePlan,
    user_data: &[u32],
    source: &(dyn Fn(u64) -> Option<u32> + Sync),
) -> Result<
    (
        resources::ResourceSnapshot,
        resources::ResourceSpecialization,
    ),
    Error,
> {
    let missing = std::cell::Cell::new(false);
    let read = |address| {
        let value = source(address);
        if value.is_none() {
            missing.set(true);
        }
        value
    };
    let mut inputs = resources::ResourceRuntimeInputs::new(user_data, plan.graph.program().address);
    inputs.read_memory = Some(&read);
    inputs.read_clean_memory = Some(&read);
    inputs.reads_clean = true;
    let result = resources::materialize(plan, &inputs);
    if missing.get() {
        return Err(Error::MissingDescriptorData);
    }
    result.map_err(Error::Materialize)
}
