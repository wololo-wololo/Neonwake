//! Guest wave modes from register values: the wave size each shader stage runs
//! in, and its wave-shared VGPR count.
//!
//! Field positions follow Mesa's gfx10.3 register database
//! (`src/amd/registers/gfx103.json`); see `docs/WAVE_LOWERING.md`. These are
//! pure field decoders. The command decoder applies [`shared_vgpr_blocks`] to
//! `COMPUTE_PGM_RSRC3` for dispatches; it does not track context registers, so
//! draw-time graphics state must call [`GraphicsWaves::from_registers`] itself.

use crate::decode::RegSpace;

/// A guest wave's lane count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WaveSize {
    Wave32,
    Wave64,
}

impl WaveSize {
    pub const fn lanes(self) -> u32 {
        match self {
            Self::Wave32 => 32,
            Self::Wave64 => 64,
        }
    }

    /// A stage's `*_W32_EN` bit: set is wave32, clear is wave64.
    const fn from_w32_bit(value: u32, bit: u32) -> Self {
        if value >> bit & 1 != 0 {
            Self::Wave32
        } else {
            Self::Wave64
        }
    }
}

/// Register offsets in their spaces ([`crate::decode::RegSpace`]).
pub mod reg {
    /// SH: `SHARED_VGPR_CNT` in bits 3:0.
    pub const COMPUTE_PGM_RSRC3: u32 = 0x228;
    /// SH: each has `SHARED_VGPR_CNT` in bits 31:28.
    pub const SPI_SHADER_PGM_RSRC2_PS: u32 = 0x00B;
    pub const SPI_SHADER_PGM_RSRC2_VS: u32 = 0x04B;
    pub const SPI_SHADER_PGM_RSRC2_GS: u32 = 0x08B;
    pub const SPI_SHADER_PGM_RSRC2_HS: u32 = 0x10B;
    /// Context: `HS_W32_EN` (21), `GS_W32_EN` (22), `VS_W32_EN` (23).
    pub const VGT_SHADER_STAGES_EN: u32 = 0x2D5;
    /// Context: `PS_W32_EN` (15).
    pub const SPI_PS_IN_CONTROL: u32 = 0x1B6;
}

const HS_W32_EN: u32 = 21;
const GS_W32_EN: u32 = 22;
const VS_W32_EN: u32 = 23;
const PS_W32_EN: u32 = 15;
const CS_W32_EN: u32 = 15;

/// The wave size of a dispatch from its `COMPUTE_DISPATCH_INITIATOR`.
pub const fn compute_wave(initiator: u32) -> WaveSize {
    WaveSize::from_w32_bit(initiator, CS_W32_EN)
}

/// The wave size of each graphics stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphicsWaves {
    /// LS-HS (hull) programs.
    pub hull: WaveSize,
    /// ES-GS programs, including NGG primitive shaders.
    pub geometry: WaveSize,
    /// Hardware vertex-stage programs.
    pub vertex: WaveSize,
    pub pixel: WaveSize,
}

impl GraphicsWaves {
    /// From `VGT_SHADER_STAGES_EN` and `SPI_PS_IN_CONTROL`. Other fields of
    /// either register do not affect the result.
    pub const fn from_registers(shader_stages_en: u32, ps_in_control: u32) -> Self {
        Self {
            hull: WaveSize::from_w32_bit(shader_stages_en, HS_W32_EN),
            geometry: WaveSize::from_w32_bit(shader_stages_en, GS_W32_EN),
            vertex: WaveSize::from_w32_bit(shader_stages_en, VS_W32_EN),
            pixel: WaveSize::from_w32_bit(ps_in_control, PS_W32_EN),
        }
    }
}

/// A program's wave-shared VGPR blocks (of 8 VGPRs) from the register that
/// holds them: `COMPUTE_PGM_RSRC3` (bits 3:0) or a stage's
/// `SPI_SHADER_PGM_RSRC2_*` (bits 31:28), all in the SH space. `register` is
/// the register's offset in `space`. Returns `None` for any other register,
/// including the same offsets in another space. Other bits of the register,
/// reserved on gfx10.3 in `COMPUTE_PGM_RSRC3`, are not inspected.
pub const fn shared_vgpr_blocks(space: RegSpace, register: u32, value: u32) -> Option<u8> {
    if !matches!(space, RegSpace::Sh) {
        return None;
    }
    match register {
        reg::COMPUTE_PGM_RSRC3 => Some((value & 0xF) as u8),
        reg::SPI_SHADER_PGM_RSRC2_PS
        | reg::SPI_SHADER_PGM_RSRC2_VS
        | reg::SPI_SHADER_PGM_RSRC2_GS
        | reg::SPI_SHADER_PGM_RSRC2_HS => Some((value >> 28) as u8),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use WaveSize::{Wave32, Wave64};

    #[test]
    fn each_stage_reads_only_its_own_w32_bit() {
        assert_eq!(
            GraphicsWaves::from_registers(0, 0),
            GraphicsWaves {
                hull: Wave64,
                geometry: Wave64,
                vertex: Wave64,
                pixel: Wave64,
            }
        );
        // Every other bit set: still all wave64.
        let others = !(1 << 21 | 1 << 22 | 1 << 23);
        assert_eq!(
            GraphicsWaves::from_registers(others, !(1 << 15)),
            GraphicsWaves::from_registers(0, 0)
        );
        // One bit at a time, worked out from the gfx10.3 field table.
        let cases = [
            (1 << 21, 0, [Wave32, Wave64, Wave64, Wave64]),
            (1 << 22, 0, [Wave64, Wave32, Wave64, Wave64]),
            (1 << 23, 0, [Wave64, Wave64, Wave32, Wave64]),
            (0, 1 << 15, [Wave64, Wave64, Wave64, Wave32]),
            // A pixel bit in VGT_SHADER_STAGES_EN or a stage bit in
            // SPI_PS_IN_CONTROL means nothing.
            (1 << 15, 1 << 22, [Wave64; 4]),
        ];
        for (stages, ps, [hull, geometry, vertex, pixel]) in cases {
            assert_eq!(
                GraphicsWaves::from_registers(stages, ps),
                GraphicsWaves {
                    hull,
                    geometry,
                    vertex,
                    pixel
                },
                "{stages:#x} {ps:#x}"
            );
        }
        assert_eq!(compute_wave(1 << 15), Wave32);
        assert_eq!(compute_wave(!(1 << 15)), Wave64);
        assert_eq!((Wave32.lanes(), Wave64.lanes()), (32, 64));
    }

    #[test]
    fn shared_vgpr_counts_come_from_their_fields_only() {
        assert_eq!(
            shared_vgpr_blocks(RegSpace::Sh, reg::COMPUTE_PGM_RSRC3, 0xFFFF_FFF0),
            Some(0)
        );
        assert_eq!(
            shared_vgpr_blocks(RegSpace::Sh, reg::COMPUTE_PGM_RSRC3, 0x9),
            Some(9)
        );
        for register in [
            reg::SPI_SHADER_PGM_RSRC2_PS,
            reg::SPI_SHADER_PGM_RSRC2_VS,
            reg::SPI_SHADER_PGM_RSRC2_GS,
            reg::SPI_SHADER_PGM_RSRC2_HS,
        ] {
            assert_eq!(
                shared_vgpr_blocks(RegSpace::Sh, register, 0x0FFF_FFFF),
                Some(0)
            );
            assert_eq!(
                shared_vgpr_blocks(RegSpace::Sh, register, 0xA000_0000),
                Some(10)
            );
            assert_eq!(
                shared_vgpr_blocks(RegSpace::Sh, register, 0xF000_0000),
                Some(15)
            );
        }
        // Not a register that holds the count.
        for register in [
            reg::VGT_SHADER_STAGES_EN,
            reg::SPI_PS_IN_CONTROL,
            0x00A,
            0x229,
        ] {
            assert_eq!(shared_vgpr_blocks(RegSpace::Sh, register, u32::MAX), None);
        }
        // The right offsets in another register space are other registers.
        for space in [RegSpace::Config, RegSpace::Context, RegSpace::Uconfig] {
            for register in [reg::COMPUTE_PGM_RSRC3, reg::SPI_SHADER_PGM_RSRC2_PS] {
                assert_eq!(shared_vgpr_blocks(space, register, u32::MAX), None);
            }
        }
    }
}
