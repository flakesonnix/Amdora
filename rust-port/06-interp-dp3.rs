// Slice 06: AArch64 data-processing (3-source) -- MADD/MSUB family,
// SMADDL/UMADDL/SMSUBL/UMSUBL, SMULH/UMULH.
//
// C sources ported:
//   - src/interp.c:5-7    get_reg / set_reg / mask_sz (only the
//                         use_sp=false paths this block exercises, plus
//                         the sp forms for completeness of the helpers)
//   - src/interp.c:310-323 the DP-3 block inside run_interp():
//                         `if ((insn & 0x1F000000) == 0x1B000000) { ... }`
//   - src/interp.c:1154-1156 the `undef:` landing pad, represented here
//                         by Dp3Exec::Undef (the C code prints a diagnostic
//                         and returns 126; see TODO below)
//   - src/tl.h:61         Cpu layout (x[31], sp, pc, N/Z/C/V, v[32][2])
//
// No extern "C" calls are needed in this slice: all arithmetic is native
// wrapping u64/u128/i128, so the diagnostic output is left to the caller
// (std only, no crates).
//
// TODO(integration):
//   - Deduplicate Cpu / get_reg / set_reg / mask_sz with the other slices
//     (each slice defines them locally for now, per instructions).
//   - In the run loop: Handled => pc was already set to `next`, continue;
//     Undef => print the C `undef:` diagnostic (insn, pc, x0/x1/sp/lr/
//     x19/x20) and return 126; NotDp3 => fall through to the next decoder.
//   - The C block deliberately performs NO further validation, and that
//     leniency is preserved here: bits 30-29 are ignored; for the long
//     and multiply-high forms sf is not required to be 1 and Ra/sub are
//     not required to be 31/0. Consequences kept faithfully: sources are
//     read with get_reg(sf) first, so a (malformed) sf=0 long form uses a
//     32-bit-truncated accumulator Ra, and sf=0 SMULH/UMULH multiply only
//     the low 32 bits of Rn/Rm. ARM would decode several of these as
//     UNDEFINED instead; changing that is a separate decision.
//   - grp values 3, 4, 7 (bits 23-21) are Undef in C, as here.

/// Exit code the C `undef:` pad returns from run_interp().
pub const UNDEF_EXIT_CODE: i32 = 126;

/// Mask/value identifying the DP-3-source class: bits 28-24 == 11011.
pub const DP3_MASK: u32 = 0x1F00_0000;
pub const DP3_VALUE: u32 = 0x1B00_0000;

/// CPU state, mirroring `Cpu` in src/tl.h. Only `x`/`sp`/`pc` are touched
/// by this slice; the flags and vector registers are defined so this type
/// can become the shared one unchanged.
#[repr(C)]
#[derive(Clone, Debug, Default)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v_flag: bool, // C's `V` (overflow)
    pub v: [[u64; 2]; 32],
}

impl Cpu {
    /// C `get_reg(r, sf, use_sp)`: r == 31 reads SP if `use_sp`, else the
    /// zero register (always 0). With sf == false the result is the low
    /// 32 bits, zero-extended. `r` must be in 0..=31 (decoders mask & 31).
    pub fn get_reg(&self, r: u32, sf: bool, use_sp: bool) -> u64 {
        if r == 31 {
            return if use_sp { self.sp } else { 0 };
        }
        let v = self.x[r as usize];
        if sf { v } else { v as u32 as u64 }
    }

    /// C `set_reg(r, sf, use_sp, v)`: r == 31 writes SP only if `use_sp`,
    /// otherwise the value is discarded (ZR sink). With sf == false the
    /// stored value is truncated to 32 bits. DP-3 always passes
    /// use_sp == false, so Rd == 31 never touches SP.
    pub fn set_reg(&mut self, r: u32, sf: bool, use_sp: bool, val: u64) {
        if r == 31 {
            if use_sp {
                self.sp = val;
            }
            return;
        }
        self.x[r as usize] = if sf { val } else { val as u32 as u64 };
    }
}

/// C `mask_sz(sf)`.
pub fn mask_sz(sf: bool) -> u64 {
    if sf { u64::MAX } else { 0xFFFF_FFFF }
}

/// DP-3 group, selected by bits 23-21 (`grp` in C).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dp3Group {
    /// grp 0: MADD (sub == false) / MSUB (sub == true); Ra == 31 is MUL/MNEG.
    MaddMsub,
    /// grp 1: SMADDL / SMSUBL -- sign-extended 32x32 -> 64, plus Ra.
    SmaddlSmsubl,
    /// grp 5: UMADDL / UMSUBL -- zero-extended 32x32 -> 64, plus Ra.
    UmaddlUmsubl,
    /// grp 2: SMULH -- high 64 (bits 127:64) of signed product; sub/Ra ignored.
    Smulh,
    /// grp 6: UMULH -- high 64 of the 128-bit product; sub/Ra ignored.
    Umulh,
}

/// A decoded DP-3 instruction (fields exactly as extracted in C).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dp3 {
    pub sf: bool,
    pub group: Dp3Group,
    pub sub: bool,
    pub rm: u32,
    pub ra: u32,
    pub rn: u32,
    pub rd: u32,
}

/// Outcome of attempting this slice. On `Undef` the CPU (including pc) is
/// left untouched, matching C's `goto undef`; the caller owns the
/// diagnostic print and the 126 return (see UNDEF_EXIT_CODE).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dp3Exec {
    /// Executed; cpu.pc has been set to the caller's `next_pc`.
    Handled,
    /// bits 28-24 are not 11011: not this instruction class at all.
    NotDp3,
    /// DP-3 class encoding with a reserved grp (3, 4 or 7): C `undef`.
    Undef,
}

/// Decode bits 28-24 and 23-21 exactly as the C block does. No other
/// bits are validated (see TODO at the top of the file).
pub fn decode_dp3(insn: u32) -> Result<Dp3, Dp3Exec> {
    if insn & DP3_MASK != DP3_VALUE {
        return Err(Dp3Exec::NotDp3);
    }
    let group = match (insn >> 21) & 7 {
        0 => Dp3Group::MaddMsub,
        1 => Dp3Group::SmaddlSmsubl,
        5 => Dp3Group::UmaddlUmsubl,
        2 => Dp3Group::Smulh,
        6 => Dp3Group::Umulh,
        _ => return Err(Dp3Exec::Undef),
    };
    Ok(Dp3 {
        sf: (insn >> 31) & 1 != 0,
        group,
        sub: (insn >> 15) & 1 != 0,
        rm: (insn >> 16) & 31,
        ra: (insn >> 10) & 31,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    })
}

/// MADD/MSUB core: `c +/- a*b` in wrapping u64, masked to sf bits.
/// `a`, `b`, `c` are get_reg(.., sf, ..) results (already sf-truncated);
/// masking here mirrors the C `r & mask_sz(sf)` before set_reg.
pub fn madd_msub(a: u64, b: u64, c: u64, sf: bool, sub: bool) -> u64 {
    let prod = a.wrapping_mul(b);
    let r = if sub {
        c.wrapping_sub(prod)
    } else {
        c.wrapping_add(prod)
    };
    r & mask_sz(sf)
}

/// SMADDL/SMSUBL core: sign-extend the low 32 bits of `a`/`b` to i128,
/// multiply, add/subtract `c` (a u64 taken as a non-negative i128, as in
/// C's `(__int128)c`), truncate to u64. `c` must already be the
/// get_reg(.., sf, ..) result if the C sf=0 quirk is to be preserved.
pub fn smaddl_smsubl(a: u64, b: u64, c: u64, sub: bool) -> u64 {
    let p = i128::from(a as u32 as i32) * i128::from(b as u32 as i32);
    let acc = i128::from(c);
    let r = if sub {
        acc.wrapping_sub(p)
    } else {
        acc.wrapping_add(p)
    };
    r as u64
}

/// UMADDL/UMSUBL core: zero-extend the low 32 bits of `a`/`b` to u128,
/// multiply, wrapping add/subtract `c`, truncate to u64. As with the
/// signed form, `c` should be the get_reg(.., sf, ..) result.
pub fn umaddl_umsubl(a: u64, b: u64, c: u64, sub: bool) -> u64 {
    let p = u128::from(a as u32) * u128::from(b as u32);
    let acc = u128::from(c);
    let r = if sub {
        acc.wrapping_sub(p)
    } else {
        acc.wrapping_add(p)
    };
    r as u64
}

/// SMULH core: arithmetic >>64 of the i128 product of the i64 operands.
pub fn smulh(a: u64, b: u64) -> u64 {
    (((a as i64 as i128) * (b as i64 as i128)) >> 64) as u64
}

/// UMULH core: >>64 of the u128 product of the u64 operands.
pub fn umulh(a: u64, b: u64) -> u64 {
    ((u128::from(a) * u128::from(b)) >> 64) as u64
}

/// Execute one DP-3 instruction if `insn` is in that class.
///
/// Register rules (all groups): Rn/Rm/Ra == 31 read as zero register
/// (never SP) via get_reg(.., sf, false), with Ra additionally forced to
/// 0 in C when ra == 31; Rd == 31 discards the result (never writes SP).
/// No flags are touched. MADD/MSUB write back at sf width; the long and
/// multiply-high forms always write a full 64-bit register, as in C.
/// On Handled, `cpu.pc` is set to `next_pc` (the C `cpu.pc = next`).
pub fn exec_dp3(cpu: &mut Cpu, insn: u32, next_pc: u64) -> Dp3Exec {
    let d = match decode_dp3(insn) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let a = cpu.get_reg(d.rn, d.sf, false);
    let b = cpu.get_reg(d.rm, d.sf, false);
    // C reads c for every group, but SMULH/UMULH ignore it (and sub).
    let c = if d.ra == 31 {
        0
    } else {
        cpu.get_reg(d.ra, d.sf, false)
    };
    match d.group {
        Dp3Group::MaddMsub => {
            let r = madd_msub(a, b, c, d.sf, d.sub);
            cpu.set_reg(d.rd, d.sf, false, r);
        }
        Dp3Group::SmaddlSmsubl => {
            let r = smaddl_smsubl(a, b, c, d.sub);
            cpu.set_reg(d.rd, true, false, r);
        }
        Dp3Group::UmaddlUmsubl => {
            let r = umaddl_umsubl(a, b, c, d.sub);
            cpu.set_reg(d.rd, true, false, r);
        }
        Dp3Group::Smulh => {
            let r = smulh(a, b);
            cpu.set_reg(d.rd, true, false, r);
        }
        Dp3Group::Umulh => {
            let r = umulh(a, b);
            cpu.set_reg(d.rd, true, false, r);
        }
    }
    cpu.pc = next_pc;
    Dp3Exec::Handled
}
