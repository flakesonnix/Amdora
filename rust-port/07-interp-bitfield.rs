//! Slice 07 — AArch64 generic bitfield move: SBFM / BFM / UBFM, and the
//! preferred-alias classification for them (ASR/SBFIZ/SBFX/SXTB/SXTH/SXTW,
//! BFI/BFXIL, LSL/LSR/UBFIZ/UBFX/UXTB/UXTH).
//!
//! Ported from:
//! - `TranslationLayer/src/interp.c`, `run_interp`: the register helpers
//!   `get_reg`/`set_reg`/`mask_sz` (lines 5-7) and the generic
//!   SBFM/BFM/UBFM block (lines 338-359; the empty probe `if` at lines
//!   334-337 had no effect and is omitted). In C the aliases below are
//!   not separate code — the generic block executes them all.
//! - `TranslationLayer/src/tl.h`: `sext` (line 35) and `Cpu` (line 61).
//!
//! TODOs / C quirks preserved faithfully (do not "fix" without a
//! deliberate semantics change):
//! - Bit 22 (`N`) is ignored, exactly as the C mask `0x7F800000` does;
//!   the ARM-valid `N`/`sf` combination is not checked.
//! - For `sf == 0`, `immr`/`imms` are truncated with `& 31` instead of
//!   being UNDEFINED, as in C.
//! - `opc == 3` cannot be reached through [`is_bitfield_insn`] (the C
//!   entry mask lists only opc 0/1/2 patterns); a direct core call with
//!   it reports [`BitfieldError::Undefined`], mirroring C's `goto undef`.
//!   Emitting the C diagnostic/exit code is the caller's dispatch tail.
//! - The preceding C code reads `Rd` (destination) even for SBFM/UBFM,
//!   where it is unused; kept here so `Rd == Rn` reads see the old value.
//! - Alias classification is descriptive only and never changes the
//!   executed result. Full-width shift-by-0 forms (the MOV alias) are
//!   classified as generic; naming that alias is left to a disassembler.
//! - No NZCV flags are touched (bitfield moves never set them in C).

/// CPU state needed by this slice, mirroring `Cpu` in `tl.h`
/// (there: `x[31], sp, pc, N, Z, C, V, v[32][2]`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    /// Overflow flag (C `V`).
    pub v_flag: bool,
    /// NEON registers (C `v[32][2]`, lane 0 low); unused by this slice.
    pub v: [[u64; 2]; 32],
}

impl Cpu {
    /// C `get_reg(r, sf, use_sp)`: register 31 is SP if `use_sp`, else
    /// the zero register; 32-bit reads zero-extend the low word.
    pub fn get_reg(&self, r: u32, sf: bool, use_sp: bool) -> u64 {
        debug_assert!(r < 32);
        if r == 31 {
            return if use_sp { self.sp } else { 0 };
        }
        let v = self.x[r as usize];
        if sf { v } else { v as u32 as u64 }
    }

    /// C `set_reg(r, sf, use_sp, v)`: register 31 discards the write
    /// unless `use_sp`; 32-bit writes zero-extend the low word.
    pub fn set_reg(&mut self, r: u32, sf: bool, use_sp: bool, v: u64) {
        debug_assert!(r < 32);
        if r == 31 {
            if use_sp {
                self.sp = v;
            }
            return;
        }
        self.x[r as usize] = if sf { v } else { v as u32 as u64 };
    }
}

/// C `get_reg(cpu, r, sf, use_sp)` as a free function, for callers that
/// mirror the C helper signatures.
pub fn get_reg(cpu: &Cpu, r: u32, sf: bool, use_sp: bool) -> u64 {
    cpu.get_reg(r, sf, use_sp)
}

/// C `set_reg(cpu, r, sf, use_sp, v)` as a free function.
pub fn set_reg(cpu: &mut Cpu, r: u32, sf: bool, use_sp: bool, v: u64) {
    cpu.set_reg(r, sf, use_sp, v);
}

/// C `mask_sz(sf)`.
pub fn mask_sz(sf: bool) -> u64 {
    if sf { u64::MAX } else { 0xFFFF_FFFF }
}

/// C `sext(v, bits)` from `tl.h`, sign-extending the low `bits` of `v`.
/// `bits == 0` is unreachable from this slice (widths are >= 1; C shifts
/// by `bits - 1` there) and returns 0 instead of shifting by -1.
pub fn sext(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        return v as i64;
    }
    if bits == 0 {
        return 0;
    }
    let m = 1u64 << (bits - 1);
    (v ^ m).wrapping_sub(m) as i64
}

/// Low `w`-bit mask; `w >= 64` yields all ones, as the C ternaries do
/// (their `(1ULL << w) - 1` arm is never evaluated for `w >= 64`).
fn width_mask(w: u32) -> u64 {
    if w >= 64 {
        u64::MAX
    } else if w == 0 {
        0
    } else {
        (1u64 << w) - 1
    }
}

/// Shift helpers that yield 0 for shifts >= 64 instead of panicking.
/// Within the decoded field ranges used here every shift is < 64,
/// so these match C exactly; they only guard direct core calls.
fn shl(v: u64, s: u32) -> u64 {
    if s >= 64 { 0 } else { v << s }
}

fn shr(v: u64, s: u32) -> u64 {
    if s >= 64 { 0 } else { v >> s }
}

/// The SBFM/BFM/UBFM opcode selected by bits 30:29 (`opc`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitfieldOp {
    /// `opc == 0`: signed bitfield move.
    Sbfm,
    /// `opc == 1`: bitfield move (insert into destination).
    Bfm,
    /// `opc == 2`: unsigned bitfield move.
    Ubfm,
}

/// Map raw `opc` bits 30:29 to an opcode; `opc == 3` is the C
/// `goto undef` case for this block.
pub fn bitfield_op_from_opc(opc: u32) -> Result<BitfieldOp, BitfieldError> {
    match opc {
        0 => Ok(BitfieldOp::Sbfm),
        1 => Ok(BitfieldOp::Bfm),
        2 => Ok(BitfieldOp::Ubfm),
        _ => Err(BitfieldError::Undefined),
    }
}

/// Preferred-alias classification of a decoded bitfield instruction.
/// Purely descriptive: every variant executes through the one generic
/// path in [`eval_bitfield`], as in C.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitfieldAlias {
    /// SBFM with `imms == datasize - 1`: arithmetic shift right.
    Asr { shift: u32 },
    /// SBFM with `immr > imms`: signed bitfield insert, zero low bits.
    Sbfiz { lsb: u32, width: u32 },
    /// SBFM with `immr <= imms`: signed bitfield extract.
    Sbfx { lsb: u32, width: u32 },
    /// SBFM `immr = 0, imms = 7`.
    Sxtb,
    /// SBFM `immr = 0, imms = 15`.
    Sxth,
    /// SBFM (64-bit only) `immr = 0, imms = 31`.
    Sxtw,
    /// BFM with `immr > imms`: insert `Rn` field into `Rd` at `lsb`.
    Bfi { lsb: u32, width: u32 },
    /// BFM with `immr <= imms`: copy `Rn` field into `Rd` at `immr`.
    Bfxil { lsb: u32, width: u32 },
    /// UBFM with `immr == imms + 1`: logical shift left.
    Lsl { shift: u32 },
    /// UBFM with `imms == datasize - 1`: logical shift right.
    Lsr { shift: u32 },
    /// UBFM with `immr > imms` (and not LSL): field insert at `lsb`.
    Ubfiz { lsb: u32, width: u32 },
    /// UBFM with `immr <= imms`: field extract.
    Ubfx { lsb: u32, width: u32 },
    /// UBFM `immr = 0, imms = 7`.
    Uxtb,
    /// UBFM `immr = 0, imms = 15`.
    Uxth,
    /// No preferred alias above (e.g. full-width shift-by-0).
    Generic(BitfieldOp),
}

/// A decoded SBFM/BFM/UBFM instruction. `immr`/`imms` are the effective
/// values after the C `& 31` truncation for 32-bit forms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitfieldDecoded {
    pub sf: bool,
    /// Raw bits 30:29.
    pub opc: u32,
    pub op: BitfieldOp,
    pub immr: u32,
    pub imms: u32,
    pub rn: u32,
    pub rd: u32,
    pub alias: BitfieldAlias,
}

/// True iff `insn` matches the C entry condition exactly:
/// `(insn & 0x7F800000)` is one of `0x13000000, 0x53000000, 0x93000000,
/// 0xD3000000, 0x33000000, 0xB3000000` (fixed `100111` in bits 28:23,
/// `opc != 3`, either `sf`).
pub fn is_bitfield_insn(insn: u32) -> bool {
    matches!(
        insn & 0x7F80_0000,
        0x1300_0000 | 0x5300_0000 | 0x9300_0000 | 0xD300_0000 | 0x3300_0000 | 0xB300_0000
    )
}

/// Classify the preferred alias for effective `immr`/`imms`, following
/// ARM preference order (extensions and shifts before plain extracts).
pub fn classify_alias(op: BitfieldOp, sf: bool, bits: u32, immr: u32, imms: u32) -> BitfieldAlias {
    match op {
        BitfieldOp::Sbfm => {
            if immr == 0 && imms == 7 {
                BitfieldAlias::Sxtb
            } else if immr == 0 && imms == 15 {
                BitfieldAlias::Sxth
            } else if sf && immr == 0 && imms == 31 {
                BitfieldAlias::Sxtw
            } else if imms == bits - 1 {
                // Full-width SBFM with immr == 0 is the MOV alias, not ASR #0.
                if immr == 0 {
                    BitfieldAlias::Generic(op)
                } else {
                    BitfieldAlias::Asr { shift: immr }
                }
            } else if immr <= imms {
                BitfieldAlias::Sbfx {
                    lsb: immr,
                    width: imms - immr + 1,
                }
            } else {
                BitfieldAlias::Sbfiz {
                    lsb: bits - immr,
                    width: imms + 1,
                }
            }
        }
        BitfieldOp::Bfm => {
            if immr <= imms {
                BitfieldAlias::Bfxil {
                    lsb: immr,
                    width: imms - immr + 1,
                }
            } else {
                BitfieldAlias::Bfi {
                    lsb: bits - immr,
                    width: imms + 1,
                }
            }
        }
        BitfieldOp::Ubfm => {
            if immr == 0 && imms == 7 {
                BitfieldAlias::Uxtb
            } else if immr == 0 && imms == 15 {
                BitfieldAlias::Uxth
            } else if imms == bits - 1 {
                // Full-width UBFM with immr == 0 is the MOV alias, not LSR #0.
                if immr == 0 {
                    BitfieldAlias::Generic(op)
                } else {
                    BitfieldAlias::Lsr { shift: immr }
                }
            } else if immr <= imms {
                BitfieldAlias::Ubfx {
                    lsb: immr,
                    width: imms - immr + 1,
                }
            } else if immr == imms + 1 {
                BitfieldAlias::Lsl { shift: bits - immr }
            } else {
                BitfieldAlias::Ubfiz {
                    lsb: bits - immr,
                    width: imms + 1,
                }
            }
        }
    }
}

/// Decode `insn`, or `None` if it is not an SBFM/BFM/UBFM encoding
/// (including the unreachable `opc == 3`).
pub fn decode_bitfield(insn: u32) -> Option<BitfieldDecoded> {
    if !is_bitfield_insn(insn) {
        return None;
    }
    let sf = (insn >> 31) & 1 == 1;
    let opc = (insn >> 29) & 3;
    let op = bitfield_op_from_opc(opc).ok()?;
    let mut immr = (insn >> 16) & 0x3F;
    let mut imms = (insn >> 10) & 0x3F;
    if !sf {
        immr &= 31;
        imms &= 31;
    }
    let bits = if sf { 64 } else { 32 };
    Some(BitfieldDecoded {
        sf,
        opc,
        op,
        immr,
        imms,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
        alias: classify_alias(op, sf, bits, immr, imms),
    })
}

/// The generic C computation, on already-read source/destination values.
/// `src`/`dst` are masked to the operand size and, for `sf == 0`,
/// `immr`/`imms` are truncated with `& 31`, exactly as in C.
pub fn eval_bitfield(op: BitfieldOp, sf: bool, src: u64, dst: u64, immr: u32, imms: u32) -> u64 {
    let bits: u32 = if sf { 64 } else { 32 };
    let dmask = mask_sz(sf);
    let src = src & dmask;
    let dst = dst & dmask;
    // Field values are 6 bits in the encoding (<= 63, or <= 31 after the
    // 32-bit truncation); clamping only guards direct calls.
    let immr = if sf { immr.min(63) } else { immr & 31 };
    let imms = if sf { imms.min(63) } else { imms & 31 };

    let r: u64 = if immr <= imms {
        let w = imms - immr + 1;
        let fmask = width_mask(w);
        match op {
            BitfieldOp::Sbfm => sext(shr(src, immr) & fmask, w) as u64 & dmask,
            BitfieldOp::Ubfm => shr(src, immr) & fmask,
            BitfieldOp::Bfm => {
                let fm = shl(fmask, immr) & dmask;
                ((dst & !fm) | (shl(shr(src, immr), immr) & fm)) & dmask
            }
        }
    } else {
        let lsb = bits - immr;
        let w = imms + 1;
        let fmask = width_mask(w);
        match op {
            BitfieldOp::Sbfm => {
                let f = shl(src & fmask, lsb) & dmask;
                let top = lsb + w - 1;
                if shr(f, top) & 1 == 1 && lsb + w < bits {
                    f | (shl(u64::MAX, lsb + w) & dmask)
                } else {
                    f
                }
            }
            BitfieldOp::Ubfm => shl(src & fmask, lsb) & dmask,
            BitfieldOp::Bfm => {
                let fm = shl(fmask, lsb) & dmask;
                (dst & !fm) | (shl(src, lsb) & fm)
            }
        }
    };
    r & dmask
}

/// What an executed bitfield instruction was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitfieldOutcome {
    /// The instruction was SBFM/BFM/UBFM and has been executed.
    Executed,
    /// Not a bitfield instruction; the caller should keep dispatching.
    NotBitfield,
}

/// Failure corresponding to C's `goto undef` for this block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitfieldError {
    /// `opc == 3`, unreachable via [`is_bitfield_insn`]; kept so direct
    /// core callers see the same outcome as the C `goto undef`.
    Undefined,
}

impl core::fmt::Display for BitfieldError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            BitfieldError::Undefined => write!(f, "undefined bitfield opcode (opc=3)"),
        }
    }
}

impl std::error::Error for BitfieldError {}

/// Execute one SBFM/BFM/UBFM instruction against `cpu`, mirroring the C
/// block: read Rn and Rd (before any write), compute, write Rd via
/// `set_reg(rd, sf, 0, r & dmask)`, then advance `pc` by 4. On
/// `NotBitfield`/`Undefined`, `cpu` is untouched.
pub fn exec_bitfield(cpu: &mut Cpu, insn: u32) -> Result<BitfieldOutcome, BitfieldError> {
    let Some(d) = decode_bitfield(insn) else {
        // Includes opc == 3 under the fixed bit pattern, which the C
        // entry mask also does not claim here; `cpu` stays untouched.
        return Ok(BitfieldOutcome::NotBitfield);
    };
    let dmask = mask_sz(d.sf);
    let src = get_reg(cpu, d.rn, d.sf, false) & dmask;
    let dst = get_reg(cpu, d.rd, d.sf, false) & dmask;
    let r = eval_bitfield(d.op, d.sf, src, dst, d.immr, d.imms);
    set_reg(cpu, d.rd, d.sf, false, r & dmask);
    cpu.pc = cpu.pc.wrapping_add(4);
    Ok(BitfieldOutcome::Executed)
}
