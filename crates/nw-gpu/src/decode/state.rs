//! Shadow register file with per-group dirty bits and an incremental
//! state key.
//!
//! Every `SET_*_REG` value lands in the shadow and marks its register's group
//! dirty. A draw or dispatch rehashes only the dirty groups; the key is the
//! wrapping sum of every group's mixed hash, so a group's old contribution is
//! subtracted and its new one added. Equal keys mean equal register state up
//! to 64-bit hash collisions.
//!
//! Groups partition every register of the four spaces. Named groups cover
//! the ranges below; every other register falls into an "other" group of its
//! aligned 64-register chunk, so a write to an unnamed register rehashes at
//! most 64 values.
use super::RegSpace;

const fn size(space: RegSpace) -> usize {
    space.bounds().1 as usize
}

/// Registers of all four spaces, flattened in `RegSpace` order.
pub(super) const REGISTERS: usize =
    size(RegSpace::Config) + size(RegSpace::Sh) + size(RegSpace::Context) + size(RegSpace::Uconfig);

const fn flat_base(space: RegSpace) -> usize {
    match space {
        RegSpace::Config => 0,
        RegSpace::Sh => size(RegSpace::Config),
        RegSpace::Context => size(RegSpace::Config) + size(RegSpace::Sh),
        RegSpace::Uconfig => size(RegSpace::Config) + size(RegSpace::Sh) + size(RegSpace::Context),
    }
}

/// The key a group contributes to.
const GRAPHICS: u8 = 1;
const COMPUTE: u8 = 2;
const BOTH: u8 = GRAPHICS | COMPUTE;

/// SH registers from here on are compute state.
const SH_COMPUTE: u32 = 0x200;

type Ranges = &'static [(RegSpace, u32, u32)];

/// Named groups: half-open register offset ranges in their space, following
/// AMD's public GFX10 register map. Each group stays in one space. State that
/// changes per draw (user data, viewports) is kept in small groups, so a draw
/// rehashes few registers.
const NAMED: [(&str, Ranges); 40] = {
    use RegSpace::{Context as C, Sh as S, Uconfig as U};
    [
        // DB_* surface and control, stencil control and reference masks,
        // DB_DEPTH_CONTROL, DB_EQAA and DB_SHADER_CONTROL.
        (
            "depth-stencil",
            &[
                (C, 0x000, 0x020),
                (C, 0x10B, 0x10F),
                (C, 0x200, 0x202),
                (C, 0x203, 0x204),
            ],
        ),
        // Window offset and scissors, per-viewport scissors and depth ranges.
        ("scissor", &[(C, 0x080, 0x08E), (C, 0x090, 0x0D4)]),
        // PA_CL_VPORT_XSCALE..ZOFFSET for 16 viewports.
        ("viewport", &[(C, 0x10F, 0x16F)]),
        // PA_CL_UCP_0..5.
        ("clip-planes", &[(C, 0x16F, 0x187)]),
        // CB_TARGET_MASK, CB_SHADER_MASK, blend constants, CB_BLEND0..7_CONTROL
        // and CB_COLOR_CONTROL.
        (
            "blend",
            &[
                (C, 0x08E, 0x090),
                (C, 0x105, 0x109),
                (C, 0x1E0, 0x1E8),
                (C, 0x202, 0x203),
            ],
        ),
        // PA_CL_CLIP_CNTL, PA_SU_SC_MODE_CNTL, PA_CL_VTE_CNTL and the
        // PA_SU/PA_SC/VGT block from PA_SU_POINT_SIZE.
        ("raster", &[(C, 0x204, 0x210), (C, 0x280, 0x300)]),
        // SPI_PS_INPUT_CNTL_0..31 through SPI_SHADER_COL_FORMAT.
        ("pixel-interface", &[(C, 0x191, 0x1C6)]),
        // CB_COLOR0..7 surface registers.
        ("render-targets", &[(C, 0x318, 0x390)]),
        // Each graphics stage has 64 SH registers: program and resource
        // registers, then 32 user-data registers at +0x0C, grouped by eight.
        ("ps-program", &[(S, 0x000, 0x00C), (S, 0x02C, 0x040)]),
        ("ps-user-data", &[(S, 0x00C, 0x014)]),
        ("ps-user-data", &[(S, 0x014, 0x01C)]),
        ("ps-user-data", &[(S, 0x01C, 0x024)]),
        ("ps-user-data", &[(S, 0x024, 0x02C)]),
        ("vs-program", &[(S, 0x040, 0x04C), (S, 0x06C, 0x080)]),
        ("vs-user-data", &[(S, 0x04C, 0x054)]),
        ("vs-user-data", &[(S, 0x054, 0x05C)]),
        ("vs-user-data", &[(S, 0x05C, 0x064)]),
        ("vs-user-data", &[(S, 0x064, 0x06C)]),
        // GS and ES.
        (
            "gs-program",
            &[(S, 0x080, 0x08C), (S, 0x0AC, 0x0CC), (S, 0x0EC, 0x100)],
        ),
        ("gs-user-data", &[(S, 0x08C, 0x094)]),
        ("gs-user-data", &[(S, 0x094, 0x09C)]),
        ("gs-user-data", &[(S, 0x09C, 0x0A4)]),
        ("gs-user-data", &[(S, 0x0A4, 0x0AC)]),
        ("es-user-data", &[(S, 0x0CC, 0x0D4)]),
        ("es-user-data", &[(S, 0x0D4, 0x0DC)]),
        ("es-user-data", &[(S, 0x0DC, 0x0E4)]),
        ("es-user-data", &[(S, 0x0E4, 0x0EC)]),
        // HS and LS.
        (
            "hs-program",
            &[(S, 0x100, 0x10C), (S, 0x12C, 0x14C), (S, 0x16C, 0x180)],
        ),
        ("hs-user-data", &[(S, 0x10C, 0x114)]),
        ("hs-user-data", &[(S, 0x114, 0x11C)]),
        ("hs-user-data", &[(S, 0x11C, 0x124)]),
        ("hs-user-data", &[(S, 0x124, 0x12C)]),
        ("ls-user-data", &[(S, 0x14C, 0x154)]),
        ("ls-user-data", &[(S, 0x154, 0x15C)]),
        ("ls-user-data", &[(S, 0x15C, 0x164)]),
        ("ls-user-data", &[(S, 0x164, 0x16C)]),
        // COMPUTE_* dispatch, program and resource registers.
        ("compute-program", &[(S, 0x200, 0x240)]),
        ("compute-user-data", &[(S, 0x240, 0x248)]),
        ("compute-user-data", &[(S, 0x248, 0x250)]),
        // VGT_PRIMITIVE_TYPE, VGT_INDEX_TYPE, VGT_NUM_INSTANCES and GE_CNTL.
        ("primitive", &[(U, 0x240, 0x260)]),
    ]
};

const CHUNK: usize = 64;
pub(super) const GROUPS: usize = NAMED.len() + REGISTERS / CHUNK;
const WORDS: usize = GROUPS.div_ceil(64);

const fn group_of() -> [u16; REGISTERS] {
    let mut group = [0u16; REGISTERS];
    let mut i = 0;
    while i < REGISTERS {
        group[i] = (NAMED.len() + i / CHUNK) as u16;
        i += 1;
    }
    let mut n = 0;
    while n < NAMED.len() {
        let ranges = NAMED[n].1;
        let mut r = 0;
        while r < ranges.len() {
            let (space, start, end) = ranges[r];
            assert!(start < end && end as usize <= size(space));
            assert!(matches!(
                (space, ranges[0].0),
                (RegSpace::Config, RegSpace::Config)
                    | (RegSpace::Sh, RegSpace::Sh)
                    | (RegSpace::Context, RegSpace::Context)
                    | (RegSpace::Uconfig, RegSpace::Uconfig)
            ));
            let mut x = start as usize;
            while x < end as usize {
                let flat = flat_base(space) + x;
                assert!(group[flat] as usize >= NAMED.len(), "named groups overlap");
                group[flat] = n as u16;
                x += 1;
            }
            r += 1;
        }
        n += 1;
    }
    group
}

/// Each register's group.
static GROUP_OF: [u16; REGISTERS] = group_of();

/// Group members in register order: group `g` owns
/// `REGS[START[g]..START[g + 1]]`. A counting sort of `GROUP_OF`.
struct Members {
    start: [u16; GROUPS + 1],
    regs: [u16; REGISTERS],
}

const fn members() -> Members {
    let group = group_of();
    let mut start = [0u16; GROUPS + 1];
    let mut i = 0;
    while i < REGISTERS {
        start[group[i] as usize + 1] += 1;
        i += 1;
    }
    let mut g = 0;
    while g < GROUPS {
        start[g + 1] += start[g];
        g += 1;
    }
    let mut next = start;
    let mut regs = [0u16; REGISTERS];
    i = 0;
    while i < REGISTERS {
        let g = group[i] as usize;
        regs[next[g] as usize] = i as u16;
        next[g] += 1;
        i += 1;
    }
    Members { start, regs }
}

static MEMBERS: Members = members();

const fn members_of(g: usize) -> (usize, usize) {
    (MEMBERS.start[g] as usize, MEMBERS.start[g + 1] as usize)
}

/// Which keys group `g` contributes to: graphics for context and graphics SH
/// registers, compute for compute SH registers, both for config and
/// uconfig, which either kind of work may read.
const fn keys_of(g: usize) -> u8 {
    let (first, end) = members_of(g);
    if first == end {
        // A chunk wholly covered by named groups: never written, so its
        // contribution is a constant.
        return BOTH;
    }
    let flat = MEMBERS.regs[first] as usize;
    if flat < flat_base(RegSpace::Sh) || flat >= flat_base(RegSpace::Uconfig) {
        BOTH
    } else if flat >= flat_base(RegSpace::Context) {
        GRAPHICS
    } else if flat >= flat_base(RegSpace::Sh) + SH_COMPUTE as usize {
        COMPUTE
    } else {
        GRAPHICS
    }
}

const fn group_keys() -> [u8; GROUPS] {
    let mut keys = [0; GROUPS];
    let mut g = 0;
    while g < GROUPS {
        keys[g] = keys_of(g);
        // Groups never straddle the compute boundary or a space.
        let (first, end) = members_of(g);
        let mut m = first;
        while m < end {
            let flat = MEMBERS.regs[m] as usize;
            let compute_sh = flat >= flat_base(RegSpace::Sh) + SH_COMPUTE as usize
                && flat < flat_base(RegSpace::Context);
            let graphics = flat >= flat_base(RegSpace::Sh) && flat < flat_base(RegSpace::Uconfig);
            let expected = if compute_sh {
                COMPUTE
            } else if graphics {
                GRAPHICS
            } else {
                BOTH
            };
            assert!(expected == keys[g]);
            m += 1;
        }
        g += 1;
    }
    keys
}

const KEYS_OF: [u8; GROUPS] = group_keys();

/// Words of the per-register written bitset.
const BITS: usize = REGISTERS.div_ceil(64);

/// Register `r`'s value for hashing: its value, with bit 32 set once
/// written, so an unwritten register never hashes like a written zero.
const fn hashed(values: &[u32], written: &[u64; BITS], r: usize) -> u64 {
    values[r] as u64 | (written[r / 64] >> (r % 64) & 1) << 32
}

const fn mix(mut h: u64) -> u64 {
    // SplitMix64 finalizer.
    h ^= h >> 30;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^ h >> 31
}

/// Group `g`'s contribution to a key, from its member values in order:
/// O(members), at most 64 for an unnamed chunk. Members are folded into four
/// independent lanes, so consecutive registers don't wait on one chain of
/// multiplies.
const fn contribution(g: usize, values: &[u32], written: &[u64; BITS]) -> u64 {
    const fn step(h: u64, value: u64) -> u64 {
        (h.rotate_left(23) ^ value).wrapping_mul(0x100_0000_01B3)
    }
    let (mut m, end) = members_of(g);
    let seed = (g as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let (mut a, mut b, mut c, mut d) = (seed, !seed, seed.rotate_left(17), seed.rotate_left(41));
    while m + 4 <= end {
        a = step(a, hashed(values, written, MEMBERS.regs[m] as usize));
        b = step(b, hashed(values, written, MEMBERS.regs[m + 1] as usize));
        c = step(c, hashed(values, written, MEMBERS.regs[m + 2] as usize));
        d = step(d, hashed(values, written, MEMBERS.regs[m + 3] as usize));
        m += 4;
    }
    while m < end {
        a = step(a, hashed(values, written, MEMBERS.regs[m] as usize));
        m += 1;
    }
    mix(a ^ mix(b ^ mix(c ^ mix(d))))
}

/// Contributions and keys of the all-unwritten state, evaluated at compile
/// time so constructing a shadow never hashes every register.
const ZERO: ([u64; GROUPS], [u64; 2]) = {
    let zeros = [0u32; REGISTERS];
    let mut contrib = [0u64; GROUPS];
    let mut keys = [0u64; 2];
    let mut g = 0;
    while g < GROUPS {
        let c = contribution(g, &zeros, &[0; BITS]);
        contrib[g] = c;
        if KEYS_OF[g] & GRAPHICS != 0 {
            keys[0] = keys[0].wrapping_add(c);
        }
        if KEYS_OF[g] & COMPUTE != 0 {
            keys[1] = keys[1].wrapping_add(c);
        }
        g += 1;
    }
    (contrib, keys)
};

/// The groups of context registers, which `CLEAR_STATE` unwrites.
const CONTEXT_GROUPS: [u64; WORDS] = {
    let mut mask = [0u64; WORDS];
    let mut g = 0;
    while g < GROUPS {
        let (first, end) = members_of(g);
        if first < end {
            let flat = MEMBERS.regs[first] as usize;
            if flat >= flat_base(RegSpace::Context) && flat < flat_base(RegSpace::Uconfig) {
                mask[g / 64] |= 1 << (g % 64);
            }
        }
        g += 1;
    }
    mask
};

/// Which work a key is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Graphics = 0,
    Compute = 1,
}

pub(super) struct Shadow {
    values: Box<[u32]>,
    written: [u64; BITS],
    /// Each group's contribution as of its last refresh.
    contrib: [u64; GROUPS],
    /// Groups whose contribution is stale.
    dirty: [u64; WORDS],
    /// Groups holding a written value, so a reset only clears those.
    touched: [u64; WORDS],
    keys: [u64; 2],
}

/// Group `g`'s registers become unwritten and the group dirty.
fn unwrite(values: &mut [u32], written: &mut [u64; BITS], dirty: &mut [u64; WORDS], g: usize) {
    let (first, end) = members_of(g);
    for &r in &MEMBERS.regs[first..end] {
        let r = r as usize;
        values[r] = 0;
        written[r / 64] &= !(1 << (r % 64));
    }
    set(dirty, g);
}

fn set(bits: &mut [u64; WORDS], g: usize) {
    bits[g / 64] |= 1 << (g % 64);
}

/// Calls `f` for each set bit, clearing them: O(WORDS + set bits).
fn drain(bits: &mut [u64; WORDS], mut f: impl FnMut(usize)) {
    for (w, word) in bits.iter_mut().enumerate() {
        while *word != 0 {
            let bit = word.trailing_zeros() as usize;
            *word &= *word - 1;
            f(w * 64 + bit);
        }
    }
}

impl Shadow {
    pub(super) fn new() -> Self {
        Self {
            values: vec![0; REGISTERS].into_boxed_slice(),
            written: [0; BITS],
            contrib: ZERO.0,
            dirty: [0; WORDS],
            touched: [0; WORDS],
            keys: ZERO.1,
        }
    }

    fn index(space: RegSpace, offset: u32) -> usize {
        flat_base(space) + offset as usize
    }

    /// Every register becomes unwritten. O(WORDS + members of touched
    /// groups).
    pub(super) fn reset(&mut self) {
        let Self {
            values,
            written,
            dirty,
            touched,
            ..
        } = self;
        drain(touched, |g| unwrite(values, written, dirty, g));
    }

    /// `CLEAR_STATE`: context registers become unwritten. Their defaults
    /// aren't modelled, so a later read of one finds no value rather than a
    /// guessed default. O(WORDS + members of touched context groups).
    pub(super) fn clear_context(&mut self) {
        let Self {
            values,
            written,
            dirty,
            touched,
            ..
        } = self;
        let mut context = [0; WORDS];
        for ((c, t), &mask) in context
            .iter_mut()
            .zip(touched.iter_mut())
            .zip(&CONTEXT_GROUPS)
        {
            *c = *t & mask;
            *t &= !mask;
        }
        drain(&mut context, |g| unwrite(values, written, dirty, g));
    }

    /// O(1). Rewriting a register's current value changes nothing.
    pub(super) fn write(&mut self, space: RegSpace, offset: u32, value: u32) {
        let i = Self::index(space, offset);
        let bit = 1 << (i % 64);
        if self.written[i / 64] & bit == 0 || self.values[i] != value {
            self.values[i] = value;
            self.written[i / 64] |= bit;
            let g = GROUP_OF[i] as usize;
            set(&mut self.dirty, g);
            set(&mut self.touched, g);
        }
    }

    pub(super) fn get(&self, space: RegSpace, offset: u32) -> Option<u32> {
        let i = Self::index(space, offset);
        (self.written[i / 64] >> (i % 64) & 1 != 0).then_some(self.values[i])
    }

    /// Rehashes the dirty groups and returns the key for `kind`, with the
    /// number of groups rehashed. O(WORDS + members of dirty groups).
    pub(super) fn key(&mut self, kind: Kind) -> (u64, u64) {
        let Self {
            values,
            written,
            contrib,
            dirty,
            keys,
            ..
        } = self;
        let mut rehashed = 0;
        drain(dirty, |g| {
            let new = contribution(g, values, written);
            let old = std::mem::replace(&mut contrib[g], new);
            for (k, bit) in [(0, GRAPHICS), (1, COMPUTE)] {
                if KEYS_OF[g] & bit != 0 {
                    keys[k] = keys[k].wrapping_sub(old).wrapping_add(new);
                }
            }
            rehashed += 1;
        });
        (keys[kind as usize], rehashed)
    }

    /// Both keys recomputed from every group: O(REGISTERS).
    #[cfg(test)]
    pub(super) fn full(&self) -> [u64; 2] {
        let mut keys = [0u64; 2];
        for (g, &of) in KEYS_OF.iter().enumerate() {
            let c = contribution(g, &self.values, &self.written);
            for (k, bit) in [(0, GRAPHICS), (1, COMPUTE)] {
                if of & bit != 0 {
                    keys[k] = keys[k].wrapping_add(c);
                }
            }
        }
        keys
    }
}

#[cfg(test)]
mod tests;
