// Ported from C sources:
//   TranslationLayer/src/interp.c:30-40    (get_v128/set_v128/get_elem/set_elem
//                                           lane helpers; lane 0 is low bits)
//   TranslationLayer/src/interp.c:55-58    (gv_s/gv_d/sv_s/sv_d scalar helpers)
//   TranslationLayer/src/interp.c:361-392  (ASIMD vector three-same FP, `opc>=24`:
//                                           FADD/FSUB, FMUL/FMULX, FDIV, FMAX/FMIN,
//                                           FMAXNM/FMINNM; arrangements .2s/.4s/.2d)
//   TranslationLayer/src/interp.c:807-813  (ASIMD scalar three-same FP: FABD)
//   TranslationLayer/src/interp.c:1100-1116 (scalar FP DP2: FMUL/FDIV/FADD/FSUB/
//                                           FMAX/FMIN/FMAXNM/FMINNM/FNMUL)
//   TranslationLayer/src/tl.h:61-62        (Cpu layout, mirrored locally below)
// TODO: integrate into run_interp dispatch (fetch/trace/pc-next, undef trap,
//       translation of the shared `_Thread_local Cpu cpu`, and deduplication
//       of the locally defined Cpu/helpers with the earlier slices' shared
//       definitions, e.g. slice 16). FP exception flags/rounding (FPCR DN/AH/
//       FZ/RMode), scalar merging of upper bits, and saturating/NaN-payload
//       details beyond the C formulas are ignored, as in C.
// TODO (deviations from C, required by this slice's mnemonic scope; revisit
//       on integration if strict C parity is wanted instead):
//   - Vector FMLA/FMLS (three-same `opc==25`, U=0) are implemented per the
//     ARM encoding and fused semantics (`fmaf`/`fma`). C has no arm for
//     `opc==25` and takes `goto undef`.
//   - Vector FABD (three-same `opc==26`, U=1, bit23=1) is implemented per
//     ARM as `fabs(a-b)`. C ignores U for `opc==26`, so it decodes this
//     encoding as FSUB, and likewise decodes the pairwise FADDP encoding
//     (U=1, bit23=0) as plain FADD; the latter C behaviour is kept here.
//   - FNMLA has no Advanced SIMD encoding (it is SVE-only) and FNMADD is
//     the scalar DP3 encoding already ported in slice 16
//     (interp.c:1029-1046, not duplicated here). `eval_fnmla_*` /
//     `eval_fnmadd_*` below provide only their fused formulas; no AdvSIMD
//     vector decode claims them.
//   - Pairwise FP ops (FADDP/FMAXP/FMINP/FMAXNMP/FMINNMP), the FP compare
//     rows (FCMEQ/FCMGE/FCMGT/FACGE/FACGT), FRECPS/FRSQRTS, FP16 forms
//     (.4h/.8h, H scalar) and by-element forms (the 01111 class) are not
//     in C and are not claimed here: in the vector gate they stay `Undef`
//     (C `goto undef` for `opc>=24`), elsewhere `NotMatching`.
//   - FMULX keeps the C evaluation (plain multiply in f64 for `opc==27`,
//     both U values, bit23 ignored as in C); the ARM 0*Inf -> +/-2.0 rule
//     is a TODO. FDIV likewise ignores bit23, as in C.
//   - For the C binary ops, Q=0 with double lanes is executed exactly as
//     C does (one lane, rest of the result zeroed), although ARM reserves
//     that vector arrangement (.1d is the scalar class). The added
//     FMLA/FMLS/FABD vector rows instead reject sz=1,Q=0 as reserved.

/// Local mirror of the C `Cpu` struct (`tl.h:61`). Layout-compatible via
/// `#[repr(C)]`; replace with the shared definition when integrating.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    /// Overflow flag; spelled `V` in C, where `v` is the vector register file.
    pub v_flag: bool,
    pub v: [[u64; 2]; 32],
}

impl Cpu {
    /// `get_v128`: the whole 128-bit vector register `r` (lane 0 = low bits).
    pub fn get_v128(&self, r: u32) -> u128 {
        let w = self.v[(r & 31) as usize];
        ((w[1] as u128) << 64) | (w[0] as u128)
    }

    /// `set_v128`: replace the whole 128-bit vector register `r`.
    pub fn set_v128(&mut self, r: u32, val: u128) {
        self.v[(r & 31) as usize] = [val as u64, (val >> 64) as u64];
    }

    /// `gv_s`: low 32 bits of the low word of vector register `r`, as `f32`.
    pub fn gv_s(&self, r: u32) -> f32 {
        f32::from_bits(self.v[(r & 31) as usize][0] as u32)
    }

    /// `gv_d`: low word of vector register `r`, as `f64`.
    pub fn gv_d(&self, r: u32) -> f64 {
        f64::from_bits(self.v[(r & 31) as usize][0])
    }

    /// `sv_s`: store `f` in the low word of vector register `r`; zero the rest.
    pub fn sv_s(&mut self, r: u32, f: f32) {
        let r = (r & 31) as usize;
        self.v[r][0] = f.to_bits() as u64;
        self.v[r][1] = 0;
    }

    /// `sv_d`: store `d` in the low word of vector register `r`; zero the high word.
    pub fn sv_d(&mut self, r: u32, d: f64) {
        let r = (r & 31) as usize;
        self.v[r][0] = d.to_bits();
        self.v[r][1] = 0;
    }
}

/// `get_elem` (interp.c:32-35): element `idx` of `esz` bytes from `v`.
pub fn get_elem(v: u128, idx: u32, esz: u32) -> u64 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return 0;
    }
    let mask: u64 = if esz >= 8 { u64::MAX } else { (1u64 << (esz * 8)) - 1 };
    ((v >> sh) & (mask as u128)) as u64
}

/// `set_elem` (interp.c:36-40): `v` with element `idx` of `esz` bytes replaced.
pub fn set_elem(mut v: u128, idx: u32, esz: u32, val: u64) -> u128 {
    let sh = idx * esz * 8;
    let mask: u128 = if esz >= 8 { u128::MAX } else { (1u128 << (esz * 8)) - 1 };
    v = (v & !(mask << sh)) | (((val as u128) & mask) << sh);
    v
}

fn lane_f32(v: u128, i: u32) -> f32 {
    f32::from_bits(get_elem(v, i, 4) as u32)
}

fn lane_f64(v: u128, i: u32) -> f64 {
    f64::from_bits(get_elem(v, i, 8))
}

fn put_lane_f32(v: &mut u128, i: u32, f: f32) {
    *v = set_elem(*v, i, 4, f.to_bits() as u64);
}

fn put_lane_f64(v: &mut u128, i: u32, f: f64) {
    *v = set_elem(*v, i, 8, f.to_bits());
}

// libm routines exactly as called by the C code (`fmax`/`fmin`/`fmaf`/`fma`
// in the vector and scalar blocks, `fabsf`/`fabs` for scalar FABD).
extern "C" {
    fn fmax(a: f64, b: f64) -> f64;
    fn fmin(a: f64, b: f64) -> f64;
    fn fmaf(a: f32, b: f32, c: f32) -> f32;
    fn fma(a: f64, b: f64, c: f64) -> f64;
    fn fabsf(a: f32) -> f32;
    fn fabs(a: f64) -> f64;
}

/// Binary vector/scalar FP operations with no accumulator operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecFpBinOp {
    Fadd,
    Fsub,
    /// Plain product, as C evaluates both `opc==27` rows (FMUL and FMULX).
    Fmul,
    /// `opc==27`, U=0; evaluated as plain multiply, exactly as in C.
    Fmulx,
    Fdiv,
    Fmax,
    Fmin,
    Fmaxnm,
    Fminnm,
    Fabd,
}

/// Fused vector FP operations accumulating into the old destination lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecFpFusedOp {
    /// `fma(a, b, acc)`
    Fmla,
    /// `fma(-a, b, acc)` (ARM negates the first operand, then adds `acc`).
    Fmls,
}

/// A decoded ASIMD FP three-same (vector) operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecFpOp {
    Bin(VecFpBinOp),
    Fused(VecFpFusedOp),
}

/// Element type: single (`.2s`/`.4s`) or double (`.2d`), from the `sz` bit
/// (bit 22; the C `typebit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecFpType {
    Single,
    Double,
}

impl VecFpType {
    pub const fn elem_bytes(self) -> u32 {
        match self {
            VecFpType::Single => 4,
            VecFpType::Double => 8,
        }
    }
}

/// Decoding matched this slice's encoding class but an unsupported row
/// (the C `goto undef` case).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecFpError {
    Undef,
}

/// Outcome of attempting one instruction of this slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonVecFpOutcome {
    /// Not this slice's encoding; another slice may claim it.
    NotMatching,
    /// Executed; `cpu.pc` has advanced by 4.
    Executed,
    /// Matched the encoding class but an unsupported row; C takes
    /// `goto undef` and leaves `cpu` completely untouched.
    Undef,
}

/// Binary lane evaluation in `f64`, mirroring the C `switch (fop)` exactly:
/// single-precision lanes are widened to `double`, the operation is done,
/// and the caller narrows back to `f32`. FMAX/FMIN produce `NAN` when
/// either operand is a NaN; FMAXNM/FMINNM instead return the numeric
/// operand (the other lane when one side is a NaN).
pub fn eval_vec_fp_bin_f64(op: VecFpBinOp, a: f64, b: f64) -> f64 {
    match op {
        VecFpBinOp::Fadd => a + b,
        VecFpBinOp::Fsub => a - b,
        VecFpBinOp::Fmul | VecFpBinOp::Fmulx => a * b,
        VecFpBinOp::Fdiv => a / b,
        VecFpBinOp::Fmax => {
            if a.is_nan() || b.is_nan() {
                f64::NAN
            } else {
                unsafe { fmax(a, b) }
            }
        }
        VecFpBinOp::Fmin => {
            if a.is_nan() || b.is_nan() {
                f64::NAN
            } else {
                unsafe { fmin(a, b) }
            }
        }
        VecFpBinOp::Fmaxnm => {
            if a.is_nan() {
                b
            } else if b.is_nan() {
                a
            } else {
                unsafe { fmax(a, b) }
            }
        }
        VecFpBinOp::Fminnm => {
            if a.is_nan() {
                b
            } else if b.is_nan() {
                a
            } else {
                unsafe { fmin(a, b) }
            }
        }
        VecFpBinOp::Fabd => unsafe { fabs(a - b) },
    }
}

/// Fused lane evaluation, single precision (one rounding, via `fmaf`).
pub fn eval_vec_fp_fused_f32(op: VecFpFusedOp, a: f32, b: f32, acc: f32) -> f32 {
    match op {
        VecFpFusedOp::Fmla => unsafe { fmaf(a, b, acc) },
        VecFpFusedOp::Fmls => unsafe { fmaf(-a, b, acc) },
    }
}

/// Fused lane evaluation, double precision (one rounding, via `fma`).
pub fn eval_vec_fp_fused_f64(op: VecFpFusedOp, a: f64, b: f64, acc: f64) -> f64 {
    match op {
        VecFpFusedOp::Fmla => unsafe { fma(a, b, acc) },
        VecFpFusedOp::Fmls => unsafe { fma(-a, b, acc) },
    }
}

/// SVE FNMLA formula `-(a*b) - acc`, as `fma(-a, b, -acc)`. There is no
/// Advanced SIMD encoding for FNMLA; this is an evaluation helper only
/// (see the top TODO). No decode in this file produces it.
pub fn eval_fnmla_f32(a: f32, b: f32, acc: f32) -> f32 {
    unsafe { fmaf(-a, b, -acc) }
}

/// SVE FNMLA formula `-(a*b) - acc`, as `fma(-a, b, -acc)`. See
/// `eval_fnmla_f32`.
pub fn eval_fnmla_f64(a: f64, b: f64, acc: f64) -> f64 {
    unsafe { fma(-a, b, -acc) }
}

/// Scalar DP3 FNMADD shape (`o1=1, o2=0` in interp.c:1037):
/// `-fma(a, b, -acc)`. FNMADD is the scalar DP3 encoding ported in
/// slice 16; it has no Advanced SIMD vector encoding. Evaluation
/// helper only; no decode in this file produces it.
pub fn eval_fnmadd_f32(a: f32, b: f32, acc: f32) -> f32 {
    -unsafe { fmaf(a, b, -acc) }
}

/// Scalar DP3 FNMADD shape (`o1=1, o2=0` in interp.c:1037):
/// `-fma(a, b, -acc)`. See `eval_fnmadd_f32`.
pub fn eval_fnmadd_f64(a: f64, b: f64, acc: f64) -> f64 {
    -unsafe { fma(a, b, -acc) }
}

// ---------------------------------------------------------------------------
// ASIMD vector three-same FP (interp.c:361-392, gate at line 361)
// ---------------------------------------------------------------------------

/// A decoded vector three-same FP instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NeonVecFpDecoded {
    pub op: VecFpOp,
    pub ty: VecFpType,
    /// Bit 30 (Q): 128-bit vs 64-bit arrangement.
    pub q: bool,
    /// Bit 29 (U), as in C.
    pub u: bool,
    /// Bit 23 (the C `b23` sub/min/op flag).
    pub b23: bool,
    /// Bits 20-16.
    pub rm: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

impl NeonVecFpDecoded {
    /// Total operand bytes, as in C: `Q ? 16 : 8`.
    pub const fn total_bytes(&self) -> u32 {
        if self.q { 16 } else { 8 }
    }

    /// Lane count, as in C: `total / fesz` (`.2s`, `.4s`, `.2d`; a Q=0
    /// double arrangement yields 1 lane under the C formula).
    pub fn lane_count(&self) -> u32 {
        self.total_bytes() / self.ty.elem_bytes()
    }
}

/// The C gate at interp.c:361:
/// `((insn>>24)&0x1F)==0x0E && ((insn>>21)&1)==1 && ((insn>>10)&1)`.
pub const fn is_neon_vec_fp_gate(insn: u32) -> bool {
    ((insn >> 24) & 0x1F) == 0x0E && ((insn >> 21) & 1) == 1 && ((insn >> 10) & 1) == 1
}

/// Decode a vector three-same FP instruction.
///
/// `Ok(None)` if `insn` is outside the gate, or inside it with
/// `opc < 24` (the integer three-same rows, another slice). `Err(Undef)`
/// for `opc >= 24` rows the C code rejects with `goto undef`.
pub fn decode_neon_vec_fp(insn: u32) -> Result<Option<NeonVecFpDecoded>, VecFpError> {
    if !is_neon_vec_fp_gate(insn) {
        return Ok(None);
    }
    let q = ((insn >> 30) & 1) != 0;
    let u = ((insn >> 29) & 1) != 0;
    let size = (insn >> 22) & 3;
    let opc = (insn >> 11) & 31;
    if opc < 24 {
        return Ok(None);
    }
    let b23 = ((size >> 1) & 1) != 0;
    let sz = (size & 1) != 0;
    // Row selection in C order (interp.c:368-374), plus the ARM rows for
    // opc==25 (FMLA/FMLS) and opc==26/U=1/bit23=1 (FABD); see top TODO.
    let op = match (opc, u, b23) {
        (26, true, true) => VecFpOp::Bin(VecFpBinOp::Fabd),
        (26, _, false) => VecFpOp::Bin(VecFpBinOp::Fadd),
        (26, false, true) => VecFpOp::Bin(VecFpBinOp::Fsub),
        (27, true, _) => VecFpOp::Bin(VecFpBinOp::Fmul),
        (27, false, _) => VecFpOp::Bin(VecFpBinOp::Fmulx),
        (31, true, _) => VecFpOp::Bin(VecFpBinOp::Fdiv),
        (30, false, false) => VecFpOp::Bin(VecFpBinOp::Fmax),
        (30, false, true) => VecFpOp::Bin(VecFpBinOp::Fmin),
        (24, false, false) => VecFpOp::Bin(VecFpBinOp::Fmaxnm),
        (24, false, true) => VecFpOp::Bin(VecFpBinOp::Fminnm),
        (25, false, false) => VecFpOp::Fused(VecFpFusedOp::Fmla),
        (25, false, true) => VecFpOp::Fused(VecFpFusedOp::Fmls),
        _ => return Err(VecFpError::Undef),
    };
    // The added ARM rows reserve the sz=1,Q=0 vector arrangement.
    let added_arm_row = matches!(
        op,
        VecFpOp::Bin(VecFpBinOp::Fabd) | VecFpOp::Fused(_)
    );
    if added_arm_row && sz && !q {
        return Err(VecFpError::Undef);
    }
    Ok(Some(NeonVecFpDecoded {
        op,
        ty: if sz { VecFpType::Double } else { VecFpType::Single },
        q,
        u,
        b23,
        rm: (insn >> 16) & 31,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    }))
}

/// Execute an already-decoded vector three-same FP instruction: snapshot
/// `rn`/`rm` (and the old `rd`, the accumulator for FMLA/FMLS) before
/// writing anything, so `rd` may alias a source, as in C; lanes above
/// the arrangement are zero (the C result starts at 0); then `pc += 4`.
pub fn execute_decoded_neon_vec_fp(cpu: &mut Cpu, decoded: &NeonVecFpDecoded) -> NeonVecFpOutcome {
    let next = cpu.pc.wrapping_add(4);
    let a = cpu.get_v128(decoded.rn);
    let b = cpu.get_v128(decoded.rm);
    let acc = cpu.get_v128(decoded.rd);
    let mut r: u128 = 0;
    for i in 0..decoded.lane_count() {
        match decoded.ty {
            VecFpType::Single => {
                let av = lane_f32(a, i);
                let bv = lane_f32(b, i);
                let res = match decoded.op {
                    VecFpOp::Bin(bop) => eval_vec_fp_bin_f64(bop, av as f64, bv as f64) as f32,
                    VecFpOp::Fused(fop) => {
                        eval_vec_fp_fused_f32(fop, av, bv, lane_f32(acc, i))
                    }
                };
                put_lane_f32(&mut r, i, res);
            }
            VecFpType::Double => {
                let av = lane_f64(a, i);
                let bv = lane_f64(b, i);
                let res = match decoded.op {
                    VecFpOp::Bin(bop) => eval_vec_fp_bin_f64(bop, av, bv),
                    VecFpOp::Fused(fop) => {
                        eval_vec_fp_fused_f64(fop, av, bv, lane_f64(acc, i))
                    }
                };
                put_lane_f64(&mut r, i, res);
            }
        }
    }
    cpu.set_v128(decoded.rd, r);
    cpu.pc = next;
    NeonVecFpOutcome::Executed
}

/// Decode and, if this is a vector three-same FP instruction, execute it.
/// The `Undef` case leaves `cpu` completely untouched, as in C.
pub fn execute_neon_vec_fp(cpu: &mut Cpu, insn: u32) -> NeonVecFpOutcome {
    match decode_neon_vec_fp(insn) {
        Ok(None) => NeonVecFpOutcome::NotMatching,
        Err(VecFpError::Undef) => NeonVecFpOutcome::Undef,
        Ok(Some(decoded)) => execute_decoded_neon_vec_fp(cpu, &decoded),
    }
}

// ---------------------------------------------------------------------------
// ASIMD scalar three-same FP: FABD (interp.c:807-813)
// ---------------------------------------------------------------------------

/// A decoded scalar three-same FABD instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalarFabdDecoded {
    pub ty: VecFpType,
    /// Bits 20-16.
    pub rm: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

/// The C gate at interp.c:808:
/// `((insn>>24)&0x1F)==0x1E && ((insn>>21)&1) && ((insn>>10)&3)==1`.
pub const fn is_scalar_three_same_fp_gate(insn: u32) -> bool {
    ((insn >> 24) & 0x1F) == 0x1E && ((insn >> 21) & 1) == 1 && ((insn >> 10) & 3) == 1
}

/// Decode scalar three-same FABD exactly as in C: `opc` is bits 15-12,
/// `size` is bits 23-22; only `(13, 2)` (single) and `(13, 3)` (double)
/// execute, everything else in the gate is `Undef` (C `goto undef`).
/// C does not check U/bit 30 here, and neither does this decode.
pub fn decode_scalar_three_same_fabd(
    insn: u32,
) -> Result<Option<ScalarFabdDecoded>, VecFpError> {
    if !is_scalar_three_same_fp_gate(insn) {
        return Ok(None);
    }
    let size = (insn >> 22) & 3;
    let opc = (insn >> 12) & 15;
    let ty = match (opc, size) {
        (13, 2) => VecFpType::Single,
        (13, 3) => VecFpType::Double,
        _ => return Err(VecFpError::Undef),
    };
    Ok(Some(ScalarFabdDecoded {
        ty,
        rm: (insn >> 16) & 31,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    }))
}

/// Execute scalar FABD: `sv_s(rd, fabsf(gv_s(rn)-gv_s(rm)))` or the
/// double form, at native precision as in C; `sv_*` zeroes the rest.
pub fn execute_decoded_scalar_three_same_fabd(
    cpu: &mut Cpu,
    decoded: &ScalarFabdDecoded,
) -> NeonVecFpOutcome {
    let next = cpu.pc.wrapping_add(4);
    match decoded.ty {
        VecFpType::Single => {
            let r = unsafe { fabsf(cpu.gv_s(decoded.rn) - cpu.gv_s(decoded.rm)) };
            cpu.sv_s(decoded.rd, r);
        }
        VecFpType::Double => {
            let r = unsafe { fabs(cpu.gv_d(decoded.rn) - cpu.gv_d(decoded.rm)) };
            cpu.sv_d(decoded.rd, r);
        }
    }
    cpu.pc = next;
    NeonVecFpOutcome::Executed
}

/// Decode and, if this is scalar three-same FABD, execute it.
pub fn execute_scalar_three_same_fabd(cpu: &mut Cpu, insn: u32) -> NeonVecFpOutcome {
    match decode_scalar_three_same_fabd(insn) {
        Ok(None) => NeonVecFpOutcome::NotMatching,
        Err(VecFpError::Undef) => NeonVecFpOutcome::Undef,
        Ok(Some(decoded)) => execute_decoded_scalar_three_same_fabd(cpu, &decoded),
    }
}

// ---------------------------------------------------------------------------
// Scalar FP data-processing (2 source) (interp.c:1100-1116)
// Scalar forms of FADD/FSUB/FMUL/FDIV/FMAX/FMIN/FMAXNM/FMINNM, plus FNMUL.
// ---------------------------------------------------------------------------

/// Scalar FP DP2 operation (`opc` = bits 15-12).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalarDp2Op {
    Fmul,
    Fdiv,
    Fadd,
    Fsub,
    Fmax,
    Fmin,
    Fmaxnm,
    Fminnm,
    Fnmul,
}

impl ScalarDp2Op {
    /// The shared `f64` evaluation row, for every op except FNMUL
    /// (which C computes as `-(a*b)`).
    fn bin_op(self) -> Option<VecFpBinOp> {
        match self {
            ScalarDp2Op::Fmul => Some(VecFpBinOp::Fmul),
            ScalarDp2Op::Fdiv => Some(VecFpBinOp::Fdiv),
            ScalarDp2Op::Fadd => Some(VecFpBinOp::Fadd),
            ScalarDp2Op::Fsub => Some(VecFpBinOp::Fsub),
            ScalarDp2Op::Fmax => Some(VecFpBinOp::Fmax),
            ScalarDp2Op::Fmin => Some(VecFpBinOp::Fmin),
            ScalarDp2Op::Fmaxnm => Some(VecFpBinOp::Fmaxnm),
            ScalarDp2Op::Fminnm => Some(VecFpBinOp::Fminnm),
            ScalarDp2Op::Fnmul => None,
        }
    }
}

/// A decoded scalar FP DP2 instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalarDp2Decoded {
    pub op: ScalarDp2Op,
    pub ty: VecFpType,
    /// Bits 20-16.
    pub rm: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

/// The C DP2 gate (interp.c:1101, inside the class gate at line 1047):
/// `((insn>>24)&0x7F)==0x1E && ((insn>>10)&3)==2 && ((insn>>21)&1)`.
/// The class gate masks out bit 31; this decode does the same, as in C.
pub const fn is_scalar_fp_dp2_gate(insn: u32) -> bool {
    ((insn >> 24) & 0x7F) == 0x1E && ((insn >> 21) & 1) == 1 && ((insn >> 10) & 3) == 2
}

/// Decode scalar FP DP2. `Err(Undef)` when `type > 1` or `opc > 8`,
/// exactly the C `goto undef` conditions.
pub fn decode_scalar_fp_dp2(insn: u32) -> Result<Option<ScalarDp2Decoded>, VecFpError> {
    if !is_scalar_fp_dp2_gate(insn) {
        return Ok(None);
    }
    let ty = match (insn >> 22) & 3 {
        0 => VecFpType::Single,
        1 => VecFpType::Double,
        _ => return Err(VecFpError::Undef),
    };
    let op = match (insn >> 12) & 15 {
        0 => ScalarDp2Op::Fmul,
        1 => ScalarDp2Op::Fdiv,
        2 => ScalarDp2Op::Fadd,
        3 => ScalarDp2Op::Fsub,
        4 => ScalarDp2Op::Fmax,
        5 => ScalarDp2Op::Fmin,
        6 => ScalarDp2Op::Fmaxnm,
        7 => ScalarDp2Op::Fminnm,
        8 => ScalarDp2Op::Fnmul,
        _ => return Err(VecFpError::Undef),
    };
    Ok(Some(ScalarDp2Decoded {
        op,
        ty,
        rm: (insn >> 16) & 31,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    }))
}

/// Execute scalar FP DP2 in `f64` (widening single operands), narrowing
/// back to `f32` for single precision, exactly as in C.
pub fn execute_decoded_scalar_fp_dp2(cpu: &mut Cpu, decoded: &ScalarDp2Decoded) -> NeonVecFpOutcome {
    let next = cpu.pc.wrapping_add(4);
    let (a, b) = match decoded.ty {
        VecFpType::Single => (cpu.gv_s(decoded.rn) as f64, cpu.gv_s(decoded.rm) as f64),
        VecFpType::Double => (cpu.gv_d(decoded.rn), cpu.gv_d(decoded.rm)),
    };
    let r = match decoded.op.bin_op() {
        Some(bop) => eval_vec_fp_bin_f64(bop, a, b),
        None => -(a * b),
    };
    match decoded.ty {
        VecFpType::Single => cpu.sv_s(decoded.rd, r as f32),
        VecFpType::Double => cpu.sv_d(decoded.rd, r),
    }
    cpu.pc = next;
    NeonVecFpOutcome::Executed
}

/// Decode and, if this is scalar FP DP2, execute it.
pub fn execute_scalar_fp_dp2(cpu: &mut Cpu, insn: u32) -> NeonVecFpOutcome {
    match decode_scalar_fp_dp2(insn) {
        Ok(None) => NeonVecFpOutcome::NotMatching,
        Err(VecFpError::Undef) => NeonVecFpOutcome::Undef,
        Ok(Some(decoded)) => execute_decoded_scalar_fp_dp2(cpu, &decoded),
    }
}

/// Try every form in this slice, in C dispatch order (vector three-same,
/// then scalar three-same FABD, then scalar FP DP2; the gates are
/// disjoint, so at most one can claim an instruction). `Undef` leaves
/// `cpu` completely untouched, as in C.
pub fn execute_neon_vec_fp_arith(cpu: &mut Cpu, insn: u32) -> NeonVecFpOutcome {
    let outcome = execute_neon_vec_fp(cpu, insn);
    if outcome != NeonVecFpOutcome::NotMatching {
        return outcome;
    }
    let outcome = execute_scalar_three_same_fabd(cpu, insn);
    if outcome != NeonVecFpOutcome::NotMatching {
        return outcome;
    }
    execute_scalar_fp_dp2(cpu, insn)
}
