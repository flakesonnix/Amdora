// Slice 15: scalar floating-point data-processing (two-source) — DP2.
//
// C sources ported:
//   - TranslationLayer/src/interp.c:55-58   gv_s/gv_d/sv_s/sv_d (SIMD&FP reg access)
//   - TranslationLayer/src/tl.h:61        Cpu layout (x/sp/pc/NZCV/V regs)
//   - TranslationLayer/src/interp.c:1100-1117 scalar FP DP2 in run_interp():
//       FMUL/FDIV/FADD/FSUB/FMAX/FMIN/FMAXNM/FMINNM/FNMUL
//     including opc mapping (bits 15:12) and NaN handling:
//       FMAX/FMIN   (opc 4/5): any NaN operand -> NAN, else libm fmax/fmin
//       FMAXNM/FMINNM (opc 6/7): NaN operand -> other operand, else fmax/fmin
//     The vector three-same FP block (interp.c:367-392) uses identical NaN
//     rules; it is a separate slice and can reuse fp_dp2_compute() below.
//
// TODO (integration / known C caveats, preserved here):
//   - Call from run_interp()'s scalar-FP block ((insn>>24)&0x7F)==0x1E after
//     the conversions/FCSEL/FCMP/FMOV-imm tests; the bit patterns are disjoint
//     (DP2 requires bits 11:10 == 0b10 and bit 21 set), so order is safe.
//     Map FpDp2Outcome::Undef to the C `goto undef` path (diagnostic + 126).
//   - No FPCR rounding-mode selection, FPSR exception flags, or FTZ handling:
//     the C code uses the host floating-point environment, and so does this.
//   - Single-precision ops are computed in f64 and rounded to f32 on store,
//     exactly as C ((float)r). NaN payloads from FMUL/FDIV/FADD/FSUB/FNMUL
//     are host/compiler-defined, as in C; FMAX/FMIN force the canonical
//     quiet NaN (C's NAN macro) on any NaN input, as in C.
//   - type > 1 (bits 23:22; half/quad encodings) and opc > 8 remain undef.
//   - Cpu and gv_*/sv_* helpers are duplicated locally per-slice; dedupe
//     when the slices are assembled into one crate.

//! Scalar FP two-source (DP2) interpreter slice.
//!
//! Encoding (A64, matched against interp.c:1101):
//!   bits 30:24 = 0x1E (with the bit-31 don't-care of the C mask 0x7F),
//!   bit  21    = 1, bits 11:10 = 0b10,
//!   type  = bits 23:22 (0 = single, 1 = double, >1 = undef),
//!   Rm    = bits 20:16, opc = bits 15:12, Rn = bits 9:5, Rd = bits 4:0.

/// Guest CPU state, layout-compatible with `Cpu` in tl.h:61.
///
/// Field order/padding mirror the C struct (`x[31]`, `sp`, `pc`, NZCV
/// booleans, then 32x128-bit vector registers as two u64 lanes). Only the
/// fields this slice touches are modelled in full; the rest keep the C
/// layout so the struct can be shared with the other slices.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    /// Condition flags, C `N, Z, C, V` in that order.
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v_flag: bool,
    /// 128-bit SIMD/FP registers; lane 0 is the low 64 bits (`cpu.v[r][0]`).
    pub v: [[u64; 2]; 32],
}

impl Cpu {
    /// interp.c:55 — low 32 bits of `v[r]` reinterpreted as f32.
    pub fn gv_s(&self, r: u32) -> f32 {
        f32::from_bits(self.v[r as usize][0] as u32)
    }

    /// interp.c:56 — `v[r][0]` reinterpreted as f64.
    pub fn gv_d(&self, r: u32) -> f64 {
        f64::from_bits(self.v[r as usize][0])
    }

    /// interp.c:57 — store f32 in lane 0 (zero-extended), clear lane 1.
    pub fn sv_s(&mut self, r: u32, f: f32) {
        self.v[r as usize][0] = u64::from(f.to_bits());
        self.v[r as usize][1] = 0;
    }

    /// interp.c:58 — store f64 in lane 0, clear lane 1.
    pub fn sv_d(&mut self, r: u32, d: f64) {
        self.v[r as usize][0] = d.to_bits();
        self.v[r as usize][1] = 0;
    }
}

/// libm max/min, declared directly (no crates). C `fmax`/`fmin` return the
/// non-NaN operand and treat +0/-0 as equal (returns either, +0 for max);
/// on the non-NaN paths below that is exactly the host behaviour C relies on.
extern "C" {
    fn fmax(x: f64, y: f64) -> f64;
    fn fmin(x: f64, y: f64) -> f64;
}

/// Floating-point operand width from the `type` field (bits 23:22).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FpType {
    Single,
    Double,
}

/// DP2 operation, decoded from opc (bits 15:12), interp.c:1107-1114.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FpDp2Op {
    /// opc 0: FMUL
    FMul,
    /// opc 1: FDIV
    FDiv,
    /// opc 2: FADD
    FAdd,
    /// opc 3: FSUB
    FSub,
    /// opc 4: FMAX — NaN-propagating (canonical NAN)
    FMax,
    /// opc 5: FMIN — NaN-propagating (canonical NAN)
    FMin,
    /// opc 6: FMAXNM — NaN operand yields the other operand
    FMaxNm,
    /// opc 7: FMINNM — NaN operand yields the other operand
    FMinNm,
    /// opc 8: FNMUL — negated product, `-(a * b)`
    FNegMul,
}

impl FpDp2Op {
    /// Map bits 15:12 to an operation; `None` for opc > 8 (undef in C).
    pub fn from_opc(opc: u32) -> Option<Self> {
        match opc {
            0 => Some(Self::FMul),
            1 => Some(Self::FDiv),
            2 => Some(Self::FAdd),
            3 => Some(Self::FSub),
            4 => Some(Self::FMax),
            5 => Some(Self::FMin),
            6 => Some(Self::FMaxNm),
            7 => Some(Self::FMinNm),
            8 => Some(Self::FNegMul),
            _ => None,
        }
    }

    /// The `opc` encoding (bits 15:12) of this operation.
    pub fn opc(self) -> u32 {
        match self {
            Self::FMul => 0,
            Self::FDiv => 1,
            Self::FAdd => 2,
            Self::FSub => 3,
            Self::FMax => 4,
            Self::FMin => 5,
            Self::FMaxNm => 6,
            Self::FMinNm => 7,
            Self::FNegMul => 8,
        }
    }
}

/// A decoded scalar FP DP2 instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FpDp2Decoded {
    pub op: FpDp2Op,
    pub ftype: FpType,
    pub rm: u32,
    pub rn: u32,
    pub rd: u32,
}

/// Result of recognizing/decoding one instruction as scalar FP DP2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FpDp2Decode {
    /// Recognized and valid; ready to execute.
    Dp2(FpDp2Decoded),
    /// Recognized as DP2-shaped but `type > 1` or `opc > 8`: C `goto undef`.
    Undef,
    /// Not a scalar FP DP2 instruction (keep falling through the dispatch).
    NotDp2,
}

/// Decode `insn` as scalar FP DP2, mirroring interp.c:1047 and 1101-1103.
pub fn decode_fp_dp2(insn: u32) -> FpDp2Decode {
    // Outer scalar-FP gate: ((insn>>24)&0x7F)==0x1E (interp.c:1047).
    if ((insn >> 24) & 0x7F) != 0x1E {
        return FpDp2Decode::NotDp2;
    }
    // DP2 gate: bits 11:10 == 0b10 and bit 21 set (interp.c:1101).
    if ((insn >> 10) & 0x3) != 2 || ((insn >> 21) & 0x1) == 0 {
        return FpDp2Decode::NotDp2;
    }
    let type_bits = (insn >> 22) & 0x3;
    let opc = (insn >> 12) & 0xF;
    let ftype = match type_bits {
        0 => FpType::Single,
        1 => FpType::Double,
        _ => return FpDp2Decode::Undef,
    };
    let Some(op) = FpDp2Op::from_opc(opc) else {
        return FpDp2Decode::Undef;
    };
    FpDp2Decode::Dp2(FpDp2Decoded {
        op,
        ftype,
        rm: (insn >> 16) & 0x1F,
        rn: (insn >> 5) & 0x1F,
        rd: insn & 0x1F,
    })
}

/// Evaluate a DP2 operation in f64, exactly as interp.c:1104-1114.
///
/// Callers pass single-precision operands already promoted to f64; for
/// `FpType::Single` the f64 result is rounded to f32 on store, as in C.
pub fn fp_dp2_compute(op: FpDp2Op, a: f64, b: f64) -> f64 {
    // SAFETY: fmax/fmin are pure libm functions of two f64 arguments.
    unsafe {
        match op {
            FpDp2Op::FMul => a * b,
            FpDp2Op::FDiv => a / b,
            FpDp2Op::FAdd => a + b,
            FpDp2Op::FSub => a - b,
            // FMAX/FMIN: any NaN operand forces the canonical quiet NaN
            // (C: (isnan(a)||isnan(b)) ? NAN : fmax(a,b)); note this does
            // not propagate an operand NaN payload.
            FpDp2Op::FMax => {
                if a.is_nan() || b.is_nan() {
                    f64::NAN
                } else {
                    fmax(a, b)
                }
            }
            FpDp2Op::FMin => {
                if a.is_nan() || b.is_nan() {
                    f64::NAN
                } else {
                    fmin(a, b)
                }
            }
            // FMAXNM/FMINNM: a NaN operand yields the other operand
            // (including when both are NaN, the C ternary returns b);
            // otherwise fmax/fmin (which already ignore NaNs, redundantly).
            FpDp2Op::FMaxNm => {
                if a.is_nan() {
                    b
                } else if b.is_nan() {
                    a
                } else {
                    fmax(a, b)
                }
            }
            FpDp2Op::FMinNm => {
                if a.is_nan() {
                    b
                } else if b.is_nan() {
                    a
                } else {
                    fmin(a, b)
                }
            }
            FpDp2Op::FNegMul => -(a * b),
        }
    }
}

/// Outcome of attempting scalar FP DP2 execution for one instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FpDp2Outcome {
    /// Executed; `cpu.pc` has been set to `next_pc` (C: `cpu.pc=next; continue`).
    Handled,
    /// DP2-shaped but undef encoding; no register or pc change was made.
    /// The caller takes the C `goto undef` path.
    Undef,
    /// Not a scalar FP DP2 instruction; no state was changed.
    NotDp2,
}

/// Execute one scalar FP DP2 instruction against `cpu`.
///
/// On [`FpDp2Outcome::Handled`] the result is written with sv_s/sv_d
/// (clearing the high lane) and `cpu.pc` set to `next_pc` (the caller's
/// `pc + 4`), matching interp.c:1115-1116. Operands are loaded (and, for
/// single precision, promoted to f64) before the destination write, so
/// `rd` may alias `rn`/`rm`.
pub fn exec_fp_dp2(cpu: &mut Cpu, insn: u32, next_pc: u64) -> FpDp2Outcome {
    let d = match decode_fp_dp2(insn) {
        FpDp2Decode::Dp2(d) => d,
        FpDp2Decode::Undef => return FpDp2Outcome::Undef,
        FpDp2Decode::NotDp2 => return FpDp2Outcome::NotDp2,
    };
    let (a, b) = match d.ftype {
        FpType::Single => (f64::from(cpu.gv_s(d.rn)), f64::from(cpu.gv_s(d.rm))),
        FpType::Double => (cpu.gv_d(d.rn), cpu.gv_d(d.rm)),
    };
    let r = fp_dp2_compute(d.op, a, b);
    match d.ftype {
        FpType::Single => cpu.sv_s(d.rd, r as f32),
        FpType::Double => cpu.sv_d(d.rd, r),
    }
    cpu.pc = next_pc;
    FpDp2Outcome::Handled
}
