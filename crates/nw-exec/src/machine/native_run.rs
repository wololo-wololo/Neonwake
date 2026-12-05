//! Native arithmetic/vector execution inside the existing canonical service loop.
use super::*;
use nw_host::{
    native::block::{Block, MAX_SOURCE_BYTES},
    worker::native::{BlockProcess, Registers as NativeRegisters},
};
use std::time::Duration;

const MAX_BLOCKS: usize = 65536;

/// Explicit opt-in; no environment variable changes execution architecture.
#[derive(Clone, Debug)]
pub struct NativeConfig {
    pub process_memory: usize,
    pub block_timeout: Duration,
}
impl Machine {
    /// Completed native blocks and source instructions, across this Machine's
    /// calls. Authored fences/traps and checked fallback are excluded.
    pub fn native_counts(&self) -> [u64; 2] {
        self.native_counts
            .each_ref()
            .map(|n| n.load(std::sync::atomic::Ordering::Relaxed))
    }
    pub fn enable_native(&mut self, config: NativeConfig) -> Result<(), Error> {
        if config.process_memory == 0
            || config.block_timeout.is_zero()
            || config.block_timeout > Duration::from_secs(5)
        {
            return Err(Error::UnsupportedProfile);
        }
        self.native = Some(config);
        Ok(())
    }
}

pub(super) struct Runner {
    process: BlockProcess,
    blocks: BTreeMap<(u64, usize), Option<Block>>,
    slots: BTreeMap<u64, u64>,
    timeout: Duration,
}
impl Runner {
    pub fn new(config: &NativeConfig) -> Result<Self, Error> {
        let process = BlockProcess::launch(config.process_memory, Duration::from_secs(10))
            .map_err(|_| Error::Host)?;
        Ok(Self {
            process,
            blocks: BTreeMap::new(),
            slots: BTreeMap::new(),
            timeout: config.block_timeout,
        })
    }

    /// O(log K) cache lookup; O(N) compilation on miss, N<=128. One memory
    /// instruction per block permits exact TCB/epoch validation before execution.
    /// Refusals before resume may use the checked interpreter. Native faults
    /// after resume are terminal and are never replayed.
    pub fn step<P: MemoryPort>(
        &mut self,
        machine: &Machine,
        p: &mut Participant<P>,
        registers: &mut Registers,
        remaining: u64,
    ) -> Result<u64, (Phase, Error)> {
        let phase = Phase::Instruction;
        let limit = remaining.min(nw_host::native::block::MAX_INSTRUCTIONS as u64) as usize;
        let key = (registers.rip, limit);
        if !self.blocks.contains_key(&key) {
            if self.blocks.len() >= MAX_BLOCKS {
                return Err((phase, Error::Limit));
            }
            let range = machine
                .range(registers.rip)
                .map_err(|e| (Phase::Fetch, e))?;
            let len = (range.range.start().0 + range.range.len() - registers.rip)
                .min(MAX_SOURCE_BYTES as u64) as usize;
            let mut bytes = vec![0; len];
            p.read_code(&range.lease, GuestVa(registers.rip), &mut bytes)
                .map_err(|e| (Phase::Fetch, e))?;
            // Diagnostic module placement uses 4 GiB slots. Keep each cache
            // within signed RIP-relative reach, and let exact placement refuse
            // any overlap with a guest mapping or another owned allocation.
            let band = registers.rip & !0xffff_ffff;
            let slot = self.slots.entry(band).or_default();
            if (*slot & 65535) + (MAX_SOURCE_BYTES + 4) as u64 > 65536 {
                *slot = slot.next_multiple_of(65536);
            }
            if *slot >= 32 << 20 {
                return Err((phase, Error::Limit));
            }
            let destination = band
                .checked_add(0x7000_0000 + *slot)
                .ok_or((phase, Error::Range))?;
            let block = Block::compile_limit(registers.rip, &bytes, destination, limit)
                .map_err(|_| (phase, Error::UnsupportedProfile))?;
            if let Some(block) = &block {
                *slot += (block.bytes().len() as u64).next_multiple_of(16);
            }
            self.blocks.insert(key, block);
        }
        let Some(block) = self.blocks.get(&key).expect("cached") else {
            machine.step_reported(p, registers)?;
            return Ok(1);
        };
        if block.instructions() as u64 > remaining {
            return Err((Phase::Budget, Error::Limit));
        }
        if let Some(operand) = block
            .access(&registers.gpr)
            .map_err(|_| (phase, Error::Range))?
        {
            access(registers.tcb, operand.address, operand.len, operand.write)
                .map_err(|e| (phase, e))?;
        }
        let _cpu = p.instruction_cpu().map_err(|e| (Phase::Safepoint, e))?;
        self.process
            .set_vectors(&registers.ymm)
            .map_err(|_| (phase, Error::Host))?;
        let result = p.run_native_block(
            &mut self.process,
            block,
            NativeRegisters {
                gpr: registers.gpr,
                rip: registers.rip,
                flags: registers.flags as u32,
            },
            self.timeout,
        );
        let after = match result {
            Ok(after) => after,
            Err(error) => {
                if let Some(fault) = self.process.fault() {
                    registers.rip = fault.source;
                    return Err((phase, Error::NativeFault(fault.code)));
                }
                return Err((phase, error));
            }
        };
        registers.gpr = after.gpr;
        registers.rip = after.rip;
        registers.flags = u64::from(after.flags);
        registers.ymm = self.process.vectors().map_err(|_| (phase, Error::Host))?;
        for (counter, value) in machine
            .native_counts
            .iter()
            .zip([1, block.instructions() as u64])
        {
            counter
                .fetch_update(
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                    |n| n.checked_add(value),
                )
                .map_err(|_| (phase, Error::Limit))?;
        }
        Ok(block.instructions() as u64)
    }
    pub fn close(&mut self) -> Result<(), Error> {
        self.process.terminate().map_err(|_| Error::Host)
    }
}
