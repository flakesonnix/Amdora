// Slice 17 -- scalar FP compare / conditional select / immediate FMOV,
// plus the scalar-FP dispatch glue for the 0x1E / 0x1F classes.
//
// C sources ported (TranslationLayer/src/interp.c unless noted):
//   - tl.h:61-62         Cpu layout (x[31], sp, pc, N/Z/C/V, v[32][2])
//   - interp.c:19-28     cond_true
//   - interp.c:55-58     gv_s / gv_d / sv_s / sv_d
//   - interp.c:1071-1078 FCSEL (scalar)
//   - interp.c:1079-1090 FCMP / FCMPE (scalar, register and #0.0 forms)
//   - interp.c:1091-1099 FMOV (scalar, immediate) and its Etab decode;
//                        Etab also appears in the vector FMOV-immediate
//                        block at interp.c:692-695 (ASIMD slice, not here)
//   - interp.c:1029-1046 FMADD-family class gate (DP3 dispatch entry;
//                        the DP3 bodies are slice 16)
//   - interp.c:1047-1147 scalar-FP (0x1E) block structure: gate order,
//                        the conversions gate at 1050-1070 (slice 14),
//                        DP2 gate at 1100-1117 (slice 15), DP1 gate at
//                        1118-1145 (slice 14), and the final `goto undef`
//                        at 1146. This slice supplies the dispatch glue
//                        wiring those gates to the earlier slices via
//                        ScalarFpHooks, plus the compare/select/immediate
//                        bodies above, which no earlier slice owns.
//   - interp.c:716-725   FMOV (scalar) GPR<->SIMD gate: tried before the
//                        conversions arm, as in C (slice 18 body)
//
// C semantics preserved faithfully, including the C quirks:
//   - FCMP/FCMPE NZCV (interp.c:1085-1088): any NaN operand ->
//     N=0, Z=0, C=0, V=1; equal (incl. +0 == -0) -> 0,1,1,0;
//     greater -> 0,0,1,0; less -> 1,0,0,0. Single-precision operands
//     are widened to f64 for the comparison, exactly as C.
//   - FCMP's bit 3 (#0.0 form) is honoured; bit 4 (FCMPE) and bits 2:0
//     are not validated by C and are not validated here (interp.c:1081).
//   - FCSEL picks Rn when cond_true(cond), else Rm (interp.c:1075-1076),
//     reading the source register before writing Rd (aliasing-safe).
//   - FMOV immediate (interp.c:1092-1097): imm8 = bits 20:13,
//     v = ldexp(1.0 + (imm8 & 15)/16.0, Etab[(imm8 >> 4) & 7]) with
//     Etab = {1,2,3,4,-3,-2,-1,0}, negated when imm8 bit 7 is set;
//     type 0 narrows to f32, type 1 stays f64, type > 1 is undef.
//     The Rn field (bits 9:5) must be zero, as gated in C.
//   - sv_s/sv_d zero the upper 64 bits of the destination (interp.c:57-58).
//   - type (bits 23:22) values 2 and 3 are undef in every arm, as in C.
//
// Deliberate divergence from C (flagged, not silent):
//   - FCCMP/FCCMPE (scalar) have NO block in interp.c: inside the 0x1E
//     class, bits 11:10 == 0b01 matches no C arm (checked exhaustively
//     over cond x type against conversions/FCSEL/FCMP/FMOV-imm/DP2/DP1)
//     and falls to `goto undef` at interp.c:1146; in the full loop the
//     ASIMD scalar three-same gate at interp.c:808 (mask & 0x1F, does
//     not check bit 30) additionally steals every FCCMP shape, decoding
//     cond==13/type 2|3 as FABD and undef-ing the rest. This slice
//     implements FCCMP/FCCMPE per the ARM encodings instead
//     (bits 15:12 = cond, bits 3:0 = NZCV fallback, bit 4 = signalling
//     variant, ignored like FCMPE's bit 4): cond_true -> same compare
//     NZCV as FCMP (NaN -> N=0,Z=0,C=0,V=1), else NZCV := imm4.
//     The glue gate ((insn >> 24) & 0x7F) == 0x1E requires bits 30:29
//     == 0, so genuine ASIMD scalar three-same (bit 30 == 1) encodings
//     never reach this code. Reverting to strict C behaviour = making
//     try_exec_scalar_fp_ccmp return NotHandled (glue then undefs).
//
// TODO (integration / later slices):
//   - Bind ScalarFpHooks to the sibling slices when assembled into one
//     crate: slice 14 `try_exec_scalar_fp_int_conversion` /
//     `try_exec_scalar_fp_dp1` (already FpOutcome, pc untouched),
//     slice 15 `exec_fp_dp2` (FpDp2Outcome::Handled/Undef/NotDp2),
//     slice 16 `execute_fp_dp3` (Fp3Outcome::Executed/Undef/NotMatching),
//     slice 18 `exec_fmov_scalar_gpr_simd` (Step::Handled/Undef/NotMatched).
//     Map those enums onto FpOutcome in the adapters.
//   - PC contract: the individual try_exec_scalar_fp_* functions in this
//     slice never touch pc (slice 14/18 style); only the glue wrapper
//     sets cpu.pc = next_pc, on Handled. Slice 15 sets pc itself from
//     its next_pc argument and slice 16 sets pc = pc + 4; their adapters
//     should pass cpu.pc.wrapping_add(4) so the glue's assignment is
//     idempotent, or the pc writes should be stripped during dedupe.
//   - Dedupe the locally defined Cpu / gv_s / gv_d / sv_s / sv_d /
//     FpType / FpOutcome copies when the slices merge (slices 14-16
//     define the same items); keep this slice's glue order and the
//     cond_true / fp_compare_nzcv / decode_fp_immediate helpers.
//   - FPSR exception flags are not modelled (C sets none for these ops;
//     FCMP/FCCMP unordered invalid and FCMPE/FCCMPE signalling are
//     dropped, as in C). FPCR rounding is not modelled either; FMOV
//     immediate and FCSEL involve no rounding, and the comparison is
//     exact in f64, so this does not affect results here.
//   - Vector FMOV (immediate) at interp.c:683-715 (cmode == 15, incl.
//     the FP16-lane form) belongs to the ASIMD modified-immediate slice;
//     it can reuse decode_fp_immediate for the value computation.
//   - Half/quad scalar FP (type 2/3: FMOV-immediate H/Q forms, FCMP on
//     H/Q, FCSEL H/Q) stays undef, as in C.
//   - Link: ldexp comes from libSystem/libm, as in C.

// std + own extern "C" declarations only; no external crates.
use std::os::raw::c_int;

extern "C" {
    fn ldexp(x: f64, exp: c_int) -> f64;
}

/// Local mirror of Cpu from tl.h line 61:
///
/// ```c
/// typedef struct { uint64_t x[31]; uint64_t sp,pc;
///                  bool N,Z,C,V; uint64_t v[32][2]; } Cpu;
/// ```
///
/// The flag is named `v_flag` because `v` is the vector register file.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v_flag: bool,
    pub v: [[u64; 2]; 32],
}

impl Cpu {
    /// C gv_s (interp.c line 55): low 32 bits of vector register `r` as f32.
    pub fn gv_s(&self, r: u32) -> f32 {
        f32::from_bits(self.v[r as usize][0] as u32)
    }

    /// C gv_d (interp.c line 56): low 64 bits of vector register `r` as f64.
    pub fn gv_d(&self, r: u32) -> f64 {
        f64::from_bits(self.v[r as usize][0])
    }

    /// C sv_s (interp.c line 57): store f32 into vector register `r`,
    /// zeroing the upper 64 bits.
    pub fn sv_s(&mut self, r: u32, f: f32) {
        self.v[r as usize][0] = f.to_bits() as u64;
        self.v[r as usize][1] = 0;
    }

    /// C sv_d (interp.c line 58): store f64 into vector register `r`,
    /// zeroing the upper 64 bits.
    pub fn sv_d(&mut self, r: u32, d: f64) {
        self.v[r as usize][0] = d.to_bits();
        self.v[r as usize][1] = 0;
    }
}

/// Snapshot of the four condition flags, in C's N/Z/C/V order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Nzcv {
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v: bool,
}

impl Nzcv {
    /// Read the flags out of `cpu`.
    pub fn from_cpu(cpu: &Cpu) -> Self {
        Nzcv {
            n: cpu.n,
            z: cpu.z,
            c: cpu.c,
            v: cpu.v_flag,
        }
    }

    /// Write this snapshot back into `cpu` (interp.c:1085-1088 style).
    pub fn apply(self, cpu: &mut Cpu) {
        cpu.n = self.n;
        cpu.z = self.z;
        cpu.c = self.c;
        cpu.v_flag = self.v;
    }
}

/// C cond_true (interp.c lines 19-28). Conditions 14 and 15 (NV/AL) fall
/// into the C `default` arm and are always true.
pub fn cond_true(cpu: &Cpu, cond: u32) -> bool {
    match cond & 0xF {
        0 => cpu.z,
        1 => !cpu.z,
        2 => cpu.c,
        3 => !cpu.c,
        4 => cpu.n,
        5 => !cpu.n,
        6 => cpu.v_flag,
        7 => !cpu.v_flag,
        8 => cpu.c && !cpu.z,
        9 => !cpu.c || cpu.z,
        10 => cpu.n == cpu.v_flag,
        11 => cpu.n != cpu.v_flag,
        12 => !cpu.z && (cpu.n == cpu.v_flag),
        13 => cpu.z || (cpu.n != cpu.v_flag),
        _ => true,
    }
}

/// Outcome of a try_exec_* function, mirroring C control flow (same
/// convention as slice 14): `Handled` = instruction executed (the glue
/// wrapper does `cpu.pc = next_pc`), `Undef` = C's `goto undef`,
/// `NotHandled` = this arm's decode gate does not match. The individual
/// try_exec_scalar_fp_* functions never touch `pc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FpOutcome {
    Handled,
    Undef,
    NotHandled,
}

/// Scalar FP operand width from the `type` field (bits 23:22).
/// Values 2 and 3 (half/quad) are `None` here and undef at every call
/// site below, exactly as the `type > 1` checks in C.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FpType {
    Single,
    Double,
}

/// Decode bits 23:22: 0 = single, 1 = double, otherwise `None`.
pub fn fp_type(insn: u32) -> Option<FpType> {
    match (insn >> 22) & 0x3 {
        0 => Some(FpType::Single),
        1 => Some(FpType::Double),
        _ => None,
    }
}

/// Load a scalar FP operand widened to f64, as C does at
/// interp.c:1083-1084 / 1104-1105 (single precision promotes exactly).
fn load_scalar_f64(cpu: &Cpu, ftype: FpType, r: u32) -> f64 {
    match ftype {
        FpType::Single => f64::from(cpu.gv_s(r)),
        FpType::Double => cpu.gv_d(r),
    }
}

/// Scalar-FP class gate (interp.c:1047): bits 30:24 == 0x1E. Bit 31 is
/// deliberately not checked (it is `sf` for the FP<->int conversions).
pub const fn is_scalar_fp_class(insn: u32) -> bool {
    ((insn >> 24) & 0x7F) == 0x1E
}

/// FMADD-family (DP3) class gate (interp.c:1029): top byte == 0x1F.
pub const fn is_fp_dp3_class(insn: u32) -> bool {
    ((insn >> 24) & 0xFF) == 0x1F
}

/// FCMP/FCMPE core comparison (interp.c:1085-1088), returned as a flag
/// snapshot instead of being written straight into `cpu` so FCCMP can
/// reuse it. The NaN row is the one to preserve exactly:
/// N=0, Z=0, C=0, V=1.
pub fn fp_compare_nzcv(a: f64, b: f64) -> Nzcv {
    if a.is_nan() || b.is_nan() {
        Nzcv {
            n: false,
            z: false,
            c: false,
            v: true,
        }
    } else if a == b {
        // Includes +0.0 == -0.0, as in C.
        Nzcv {
            n: false,
            z: true,
            c: true,
            v: false,
        }
    } else if a > b {
        Nzcv {
            n: false,
            z: false,
            c: true,
            v: false,
        }
    } else {
        Nzcv {
            n: true,
            z: false,
            c: false,
            v: false,
        }
    }
}

/// FCMP / FCMPE (scalar) (interp.c:1079-1090). Gate: scalar-FP class and
/// bits 15:10 == 8. Bit 3 selects the #0.0 form (Rm ignored); bit 4
/// (FCMPE signalling) and bits 2:0 are ignored, as in C. Does not
/// advance pc (see FpOutcome).
pub fn try_exec_scalar_fp_cmp(cpu: &mut Cpu, insn: u32) -> FpOutcome {
    if !is_scalar_fp_class(insn) {
        return FpOutcome::NotHandled;
    }
    if ((insn >> 10) & 63) != 8 {
        return FpOutcome::NotHandled;
    }
    let ftype = match fp_type(insn) {
        Some(t) => t,
        None => return FpOutcome::Undef,
    };
    let rm = (insn >> 16) & 31;
    let iszero = ((insn >> 3) & 1) != 0;
    let rn = (insn >> 5) & 31;
    let a = load_scalar_f64(cpu, ftype, rn);
    let b = if iszero {
        0.0
    } else {
        load_scalar_f64(cpu, ftype, rm)
    };
    fp_compare_nzcv(a, b).apply(cpu);
    FpOutcome::Handled
}

/// FCCMP / FCCMPE (scalar). No C block exists (see header divergence
/// note); encoding per ARM: scalar-FP class, bit 21 set, bits 11:10 ==
/// 0b01, Rm = bits 20:16, cond = bits 15:12, Rn = bits 9:5, bit 4 is
/// the signalling (E) variant (ignored, like FCMPE's bit 4), and
/// bits 3:0 are the NZCV fallback loaded when the condition is false.
/// When cond_true(cond) holds, the flags are exactly FCMP's, including
/// the NaN row N=0, Z=0, C=0, V=1. Does not advance pc.
pub fn try_exec_scalar_fp_ccmp(cpu: &mut Cpu, insn: u32) -> FpOutcome {
    if !is_scalar_fp_class(insn) {
        return FpOutcome::NotHandled;
    }
    if ((insn >> 10) & 0x3) != 1 || ((insn >> 21) & 1) == 0 {
        return FpOutcome::NotHandled;
    }
    let ftype = match fp_type(insn) {
        Some(t) => t,
        None => return FpOutcome::Undef,
    };
    let cond = (insn >> 12) & 15;
    // Evaluate the condition against the pre-instruction flags before
    // anything writes them.
    if cond_true(cpu, cond) {
        let rm = (insn >> 16) & 31;
        let rn = (insn >> 5) & 31;
        let a = load_scalar_f64(cpu, ftype, rn);
        let b = load_scalar_f64(cpu, ftype, rm);
        fp_compare_nzcv(a, b).apply(cpu);
    } else {
        let nz = insn & 15;
        cpu.n = ((nz >> 3) & 1) != 0;
        cpu.z = ((nz >> 2) & 1) != 0;
        cpu.c = ((nz >> 1) & 1) != 0;
        cpu.v_flag = (nz & 1) != 0;
    }
    FpOutcome::Handled
}

/// FCSEL (scalar) (interp.c:1071-1078). Gate: scalar-FP class and
/// bits 11:10 == 0b11. Rd := Rn if cond_true(cond) else Rm, at the
/// width selected by `type`. The selected source is read into a local
/// before the write, so Rd may alias Rn/Rm. Does not advance pc.
pub fn try_exec_scalar_fp_csel(cpu: &mut Cpu, insn: u32) -> FpOutcome {
    if !is_scalar_fp_class(insn) {
        return FpOutcome::NotHandled;
    }
    if ((insn >> 10) & 0x3) != 3 {
        return FpOutcome::NotHandled;
    }
    let ftype = match fp_type(insn) {
        Some(t) => t,
        None => return FpOutcome::Undef,
    };
    let rm = (insn >> 16) & 31;
    let cond = (insn >> 12) & 15;
    let rn = (insn >> 5) & 31;
    let rd = insn & 31;
    let src = if cond_true(cpu, cond) { rn } else { rm };
    match ftype {
        FpType::Single => {
            let v = cpu.gv_s(src);
            cpu.sv_s(rd, v);
        }
        FpType::Double => {
            let v = cpu.gv_d(src);
            cpu.sv_d(rd, v);
        }
    }
    FpOutcome::Handled
}

/// Etab from interp.c:1093 (also :693): exponent selected by imm8
/// bits 6:4.
pub const FP_IMM_ETAB: [i32; 8] = [1, 2, 3, 4, -3, -2, -1, 0];

/// Decode an FP immediate byte (interp.c:1094-1096):
/// v = ldexp(1.0 + (imm8 & 15)/16.0, Etab[(imm8 >> 4) & 7]), negated
/// when imm8 bit 7 is set. Only the low 8 bits of `imm8` are used.
/// ldexp is called through extern "C" exactly as in C, so the result
/// is bit-identical (the mantissa and powers of two here are exact in
/// f64, so this is also the correctly rounded value).
pub fn decode_fp_immediate(imm8: u32) -> f64 {
    let mantissa = 1.0 + ((imm8 & 15) as f64) / 16.0;
    let exp = FP_IMM_ETAB[(((imm8 >> 4) & 7) as usize)];
    // SAFETY: ldexp is a pure libc math function (same link
    // requirement as the C original).
    let mut v = unsafe { ldexp(mantissa, exp as c_int) };
    if ((imm8 >> 7) & 1) != 0 {
        v = -v;
    }
    v
}

/// FMOV (scalar, immediate) (interp.c:1091-1099). Gate: scalar-FP
/// class, bit 21 set, bits 12:10 == 0b100, and the Rn field
/// (bits 9:5) zero. imm8 is bits 20:13. Type 0 stores sv_s of the
/// f64 value narrowed to f32 (C's `(float)v` cast), type 1 stores
/// sv_d, type > 1 is undef. Does not advance pc.
pub fn try_exec_scalar_fp_fmov_imm(cpu: &mut Cpu, insn: u32) -> FpOutcome {
    if !is_scalar_fp_class(insn) {
        return FpOutcome::NotHandled;
    }
    if ((insn >> 21) & 1) == 0 || ((insn >> 10) & 7) != 4 || ((insn >> 5) & 31) != 0 {
        return FpOutcome::NotHandled;
    }
    let imm8 = (insn >> 13) & 0xFF;
    let v = decode_fp_immediate(imm8);
    let rd = insn & 31;
    match (insn >> 22) & 3 {
        0 => cpu.sv_s(rd, v as f32),
        1 => cpu.sv_d(rd, v),
        _ => return FpOutcome::Undef,
    }
    FpOutcome::Handled
}

/// Bodies owned by the sibling FP slices, called from the dispatch
/// glue in C order. Adapters wrap slice 14
/// (`try_exec_scalar_fp_int_conversion`, `try_exec_scalar_fp_dp1`),
/// slice 15 (`exec_fp_dp2`),
/// slice 16 (`execute_fp_dp3`) and slice 18
/// (`exec_fmov_scalar_gpr_simd`), mapping their outcome enums onto
/// FpOutcome. Hooks must not advance `pc` on Handled except
/// idempotently to `pc + 4` (slices 15/16 currently assign pc
/// themselves; see the header TODO).
pub trait ScalarFpHooks {
    /// FMOV (scalar) GPR<->SIMD (interp.c:716-725, slice 18). Tried
    /// first: its codes (38/39) sit inside the conversions gate's
    /// bits 15:10 == 0 space and would undef there.
    fn try_fmov_gpr_simd(&self, cpu: &mut Cpu, insn: u32) -> FpOutcome;

    /// FP <-> int conversions (interp.c:1050-1070, slice 14).
    fn try_int_conversion(&self, cpu: &mut Cpu, insn: u32) -> FpOutcome;

    /// FP data-processing 2-source (interp.c:1100-1117, slice 15).
    fn try_dp2(&self, cpu: &mut Cpu, insn: u32) -> FpOutcome;

    /// FP data-processing 1-source (interp.c:1118-1145, slice 14).
    fn try_dp1(&self, cpu: &mut Cpu, insn: u32) -> FpOutcome;

    /// FP data-processing 3-source / FMADD family (interp.c:1029-1046,
    /// slice 16); only called for the 0x1F top-byte class.
    fn try_dp3(&self, cpu: &mut Cpu, insn: u32) -> FpOutcome;
}

/// No-op hooks: every sibling-owned arm declines. Useful for testing
/// this slice's own compare/select/immediate arms standalone; the
/// glue then undefs any DP/conversion-shaped encoding in the class
/// gates, matching C's `goto undef` when no handler is wired.
pub struct NoScalarFpHooks;

impl ScalarFpHooks for NoScalarFpHooks {
    fn try_fmov_gpr_simd(&self, _cpu: &mut Cpu, _insn: u32) -> FpOutcome {
        FpOutcome::NotHandled
    }
    fn try_int_conversion(&self, _cpu: &mut Cpu, _insn: u32) -> FpOutcome {
        FpOutcome::NotHandled
    }
    fn try_dp2(&self, _cpu: &mut Cpu, _insn: u32) -> FpOutcome {
        FpOutcome::NotHandled
    }
    fn try_dp1(&self, _cpu: &mut Cpu, _insn: u32) -> FpOutcome {
        FpOutcome::NotHandled
    }
    fn try_dp3(&self, _cpu: &mut Cpu, _insn: u32) -> FpOutcome {
        FpOutcome::NotHandled
    }
}

/// Set `cpu.pc = next_pc` iff `outcome` is Handled, and return it
/// unchanged otherwise (C: `cpu.pc=next; continue`, vs. fall-through
/// and `goto undef` leaving pc alone).
fn advance_on_handled(cpu: &mut Cpu, next_pc: u64, outcome: FpOutcome) -> FpOutcome {
    if outcome == FpOutcome::Handled {
        cpu.pc = next_pc;
    }
    outcome
}

/// Scalar-FP dispatch glue (interp.c:1029-1046 then 1047-1147) -- the
/// piece slices 14-16 do not cover. Mirrors C block order:
///
/// 1. FMADD family (top byte 0x1F, interp.c:1029) via the DP3 hook.
/// 2. Inside the 0x1E class, in C's textual order: FMOV GPR<->SIMD
///    hook first (C tries it at interp.c:716, before this block, so
///    its codes 38/39 are not stolen by the conversions arm), then
///    int<->FP conversions (1050), FCSEL (1071), FCMP/FCMPE (1079),
///    FCCMP/FCCMPE (added here; no C block -- see header), FMOV
///    immediate (1091), DP2 hook (1100), DP1 hook (1118).
/// 3. Anything else inside the class gates is `goto undef`
///    (interp.c:1146); outside both classes is NotHandled and the
///    caller keeps decoding.
///
/// The sub-arm gates in C are mutually disjoint (verified for the
/// FCCMP pattern over all cond/type combinations), so the order only
/// matters for the FMOV-GPR vs. conversions overlap noted above and
/// for keeping Handled/Undef from a hook authoritative. On Handled,
/// `cpu.pc` is set to `next_pc` (pass the caller's `pc + 4`); on
/// Undef/NotHandled, pc and registers are left as the arm left them
/// (Undef arms in C write nothing before `goto undef`).
pub fn try_exec_scalar_fp(
    cpu: &mut Cpu,
    insn: u32,
    next_pc: u64,
    hooks: &dyn ScalarFpHooks,
) -> FpOutcome {
    // DP3 class first (interp.c:1029-1046 precedes the 0x1E block).
    if is_fp_dp3_class(insn) {
        let outcome = hooks.try_dp3(cpu, insn);
        let outcome = advance_on_handled(cpu, next_pc, outcome);
        return match outcome {
            // Gate matched but the hook declined (no handler wired):
            // C has no fall-through out of this block, so undef.
            FpOutcome::NotHandled => FpOutcome::Undef,
            outcome => outcome,
        };
    }
    if !is_scalar_fp_class(insn) {
        return FpOutcome::NotHandled;
    }

    // FMOV (scalar) GPR<->SIMD hook (interp.c:716-725, slice 18),
    // before conversions (interp.c:1050-1070, slice 14).
    let outcome = hooks.try_fmov_gpr_simd(cpu, insn);
    let outcome = advance_on_handled(cpu, next_pc, outcome);
    if outcome != FpOutcome::NotHandled {
        return outcome;
    }
    let outcome = hooks.try_int_conversion(cpu, insn);
    let outcome = advance_on_handled(cpu, next_pc, outcome);
    if outcome != FpOutcome::NotHandled {
        return outcome;
    }

    // This slice's own arms, in C order (interp.c:1071-1099), with
    // FCCMP inserted after FCMP (disjoint from its neighbours).
    let outcome = try_exec_scalar_fp_csel(cpu, insn);
    let outcome = advance_on_handled(cpu, next_pc, outcome);
    if outcome != FpOutcome::NotHandled {
        return outcome;
    }
    let outcome = try_exec_scalar_fp_cmp(cpu, insn);
    let outcome = advance_on_handled(cpu, next_pc, outcome);
    if outcome != FpOutcome::NotHandled {
        return outcome;
    }
    let outcome = try_exec_scalar_fp_ccmp(cpu, insn);
    let outcome = advance_on_handled(cpu, next_pc, outcome);
    if outcome != FpOutcome::NotHandled {
        return outcome;
    }
    let outcome = try_exec_scalar_fp_fmov_imm(cpu, insn);
    let outcome = advance_on_handled(cpu, next_pc, outcome);
    if outcome != FpOutcome::NotHandled {
        return outcome;
    }

    // DP2 hook (interp.c:1100-1117, slice 15), then DP1 hook
    // (interp.c:1118-1145, slice 14).
    let outcome = hooks.try_dp2(cpu, insn);
    let outcome = advance_on_handled(cpu, next_pc, outcome);
    if outcome != FpOutcome::NotHandled {
        return outcome;
    }
    let outcome = hooks.try_dp1(cpu, insn);
    let outcome = advance_on_handled(cpu, next_pc, outcome);
    if outcome != FpOutcome::NotHandled {
        return outcome;
    }

    // End of the 0x1E block: C's `goto undef` (interp.c:1146).
    FpOutcome::Undef
}
