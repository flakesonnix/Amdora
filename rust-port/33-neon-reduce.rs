// Ported from C sources:
//   TranslationLayer/src/interp.c:29-40   (get_v128/set_v128/get_elem/set_elem
//                                           lane helpers; lane 0 is low bits)
//   TranslationLayer/src/tl.h:35          (sext)
//   TranslationLayer/src/tl.h:61          (Cpu layout, mirrored locally below)
//   TranslationLayer/src/interp.c:472-557 (ASIMD one-source / across-lanes
//                                           outer gate, esp. 544-556: the
//                                           integer across-lanes block)
//   TranslationLayer/src/interp.c:384-387 (three-same FP FMAX/FMIN and
//                                           FMAXNM/FMINNM NaN formulas, reused
//                                           for the FP across-lanes rows below)
//   TranslationLayer/src/interp.c:1154    (`undef:` report + exit 126; this
//                                           slice only reports `Undef`)
// TODO: integrate into run_interp dispatch (fetch/trace/pc-next, undef trap,
//       translation of the shared `_Thread_local Cpu cpu`, and deduplication
//       of the locally defined Cpu/helpers with the earlier slices' shared
//       definitions). Insertion point is the block at interp.c:472, after
//       its FP one-source rows (475-531) and its `f1716 == 0` one-source
//       rows (533-543), both of which are disjoint from this slice (see
//       below). FP exception flags/rounding are ignored, as in C.
// TODO (deviations from C, required by this slice's mnemonic scope; revisit
//       on integration if strict C parity is wanted instead):
//   - FP across-lanes rows (FMAXV/FMINV/FMAXNMV/FMINNMV, single precision)
//     are implemented per the ARM encodings. C has no arm for them: in the
//     across-lanes block `goto undef` is taken on the second lane
//     (`opc5` 12/15 are not 27/10/26). The prompt's `FMAXVNM`/`FMINVNM`
//     spellings are the ARM mnemonics `FMAXNMV`/`FMINNMV`.
//   - Pairwise-long rows in the same outer gate (SADDLP/UADDLP and the
//     accumulating SADALP/UADALP -- the `ADDALP` family) are likewise
//     implemented per ARM. C rejects them in its `f1716 == 0` one-source
//     block (`opc4` 2/6 unhandled -> `goto undef`).
//   - There is no Advanced SIMD FADDV encoding (FADDV is SVE-only, a
//     predicated scalable-vector reduction), and interp.c has no SVE
//     decode either. `eval_faddv_*` below are therefore standalone fold
//     helpers only; no decode in this file claims a FADDV encoding.
//   - Half-precision FP across-lanes rows (U=0, `opc5` 12/15, `.4h`/`.8h`,
//     FEAT_FP16) stay `Undef`: C has no FP16 lane helpers. Double-precision
//     FP across-lanes (`.2d`) is not an Advanced SIMD encoding at all.
//   - SADDLV/UADDLV (`opc5` == 3, widening sum to a scalar) share this
//     gate but are not in C and are not claimed here: they take the
//     integer `Unknown` row and report `Undef` (lane count > 1).
//   - Vector pairwise ADDP/SMAXP/UMAXP and FP pairwise FADDP/FMAXP/FMINP/
//     FMAXNMP/FMINNMP live in the three-same gate (interp.c:361; `opc`
//     23/20, and the FP rows slice 28 already owns, including its
//     C-faithful FADDP-as-FADD decoding) and scalar ADDP in the scalar
//     two-reg-misc space (interp.c:1047 ff.). None is implemented in C
//     (all `goto undef` there) and none is claimed here: this file
//     returns `NotMatching` for them so their own slices keep them.
// TODO (C quirks preserved in the integer across-lanes rows):
//   - The C gate at interp.c:472 does not check bit 31, and ADDV ignores
//     U (`opc5` 27 is checked before U is consulted). Both are kept:
//     the integer rows below ignore bit 31 and U-for-ADDV exactly as C.
//   - `size == 3` (8-byte lanes, `.1d`/`.2d`) is executed exactly as the
//     C loop does, although ARM reserves those arrangements for
//     ADDV/UMINV/SMINV/UMAXV/SMAXV.
//   - An unrecognised `opc5` in C only reaches `goto undef` on the
//     second lane, so with `n == 1` (Q=0, `size == 3`) it writes lane 0
//     and executes. The `Unknown` int row below reproduces that loop
//     literally; everywhere else it reports `Undef` untouched, as in C.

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
}

/// `sext` (tl.h:35): sign-extend the low `bits` bits of `v`.
/// `bits == 0` is undefined in C and unreachable here (callers pass
/// `bits >= 8`); it returns 0 instead of shifting by -1.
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

/// `get_elem` (interp.c:32-35): element `idx` of `esz` bytes from `v`.
pub fn get_elem(v: u128, idx: u32, esz: u32) -> u64 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return 0;
    }
    let mask: u64 = if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    };
    ((v >> sh) & (mask as u128)) as u64
}

/// `set_elem` (interp.c:36-40): `v` with element `idx` of `esz` bytes
/// replaced by the low `esz` bytes of `val`. The C shift is undefined for
/// `sh >= 128`; such lanes never occur here, and the value is kept as-is.
pub fn set_elem(v: u128, idx: u32, esz: u32, val: u64) -> u128 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return v;
    }
    let mask: u128 = if esz >= 8 {
        u128::MAX
    } else {
        (1u128 << (esz * 8)) - 1
    };
    (v & !(mask << sh)) | (((val as u128) & mask) << sh)
}

fn lane_f32(v: u128, i: u32) -> f32 {
    f32::from_bits(get_elem(v, i, 4) as u32)
}

#[allow(dead_code)]
fn lane_f64(v: u128, i: u32) -> f64 {
    f64::from_bits(get_elem(v, i, 8))
}

fn put_lane_f32(v: &mut u128, i: u32, f: f32) {
    *v = set_elem(*v, i, 4, f.to_bits() as u64);
}

#[allow(dead_code)]
fn put_lane_f64(v: &mut u128, i: u32, f: f64) {
    *v = set_elem(*v, i, 8, f.to_bits());
}

// libm routines exactly as called by the C code (`fmax`/`fmin` in the
// FP rows at interp.c:384-387).
extern "C" {
    fn fmax(a: f64, b: f64) -> f64;
    fn fmin(a: f64, b: f64) -> f64;
}

/// Decoding matched this slice's encoding class but an unsupported row
/// (the C `goto undef` case).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonReduceError {
    Undef,
}

/// Outcome of attempting one instruction of this slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonReduceOutcome {
    /// Not this slice's encoding; another slice may claim it.
    NotMatching,
    /// Executed; `cpu.pc` has advanced by 4.
    Executed,
    /// Matched the encoding class but an unsupported row; C takes
    /// `goto undef` and leaves `cpu` completely untouched.
    Undef,
}

// ---------------------------------------------------------------------------
// ASIMD across lanes (interp.c:472 gate, 544-556): integer rows are the
// C port; FP rows are the ARM-defined extension documented at the top.
// ---------------------------------------------------------------------------

/// Integer across-lanes rows selected by `opc5` (bits 16-12), as in C.
/// Signedness of `Max`/`Min` comes from the separate `u` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntReduceOp {
    /// `opc5 == 27`: ADDV (wrapping sum, as C's `uint64_t` accumulator).
    Addv,
    /// `opc5 == 10`: UMAXV (`u`) / SMAXV (`!u`).
    Max,
    /// `opc5 == 26`: UMINV (`u`) / SMINV (`!u`).
    Min,
    /// Any other `opc5`. In C the loop installs lane 0 first and only
    /// reaches `goto undef` on lane 1, so this row executes (writing
    /// lane 0) exactly when `lane_count == 1`; see the top TODO.
    Unknown,
}

/// FP across-lanes rows (single precision, `.4s`). No decode in this
/// file produces a half- or double-precision row: see the top TODO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FpAcrossOp {
    /// `opc5 == 15`, size bit 23 = 0: FMAXV.
    Fmaxv,
    /// `opc5 == 15`, size bit 23 = 1: FMINV.
    Fminv,
    /// `opc5 == 12`, size bit 23 = 0: FMAXNMV.
    Fmaxnmv,
    /// `opc5 == 12`, size bit 23 = 1: FMINNMV.
    Fminnmv,
}

/// A decoded across-lanes operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonAcrossOp {
    Int(IntReduceOp),
    Fp(FpAcrossOp),
}

/// A decoded ASIMD across-lanes instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NeonAcrossDecoded {
    pub op: NeonAcrossOp,
    /// Bit 30 (Q): 128-bit vs 64-bit arrangement.
    pub q: bool,
    /// Bit 29 (U): signedness (integer), type selector (FP), as in C.
    pub u: bool,
    /// Bits 23-22 (`size` in C): element size is `1 << size` bytes for
    /// the integer rows; bit 23 is the min selector and bit 22 the
    /// (must-be-zero) type bit for the FP rows.
    pub size: u32,
    /// Bits 16-12.
    pub opc5: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

impl NeonAcrossDecoded {
    /// Total operand bytes, as in C: `Q ? 16 : 8`.
    pub const fn total_bytes(&self) -> u32 {
        if self.q {
            16
        } else {
            8
        }
    }

    /// Integer element size in bytes, as in C: `1 << size`.
    pub const fn elem_bytes(&self) -> u32 {
        1 << self.size
    }

    /// Integer lane count, as in C: `total / esz`.
    pub fn lane_count(&self) -> u32 {
        self.total_bytes() / self.elem_bytes()
    }
}

/// The across-lanes sub-gate inside the C outer gate at interp.c:472:
/// `((insn>>24)&0x1F)==0x0E && ((insn>>21)&1)==1 && ((insn>>10)&3)==2
/// && ((insn>>17)&0xF)==8`. Bit 31 is not checked, exactly as in C.
pub const fn is_neon_across_gate(insn: u32) -> bool {
    ((insn >> 24) & 0x1F) == 0x0E
        && ((insn >> 21) & 1) == 1
        && ((insn >> 10) & 3) == 2
        && ((insn >> 17) & 0xF) == 8
}

/// Binary FP across-lanes evaluation in `f64`, mirroring the C
/// three-same FP `switch` (interp.c:384-387): FMAXV/FMINV produce `NAN`
/// when either operand is a NaN; FMAXNMV/FMINNMV instead return the
/// numeric operand (the other side when one side is a NaN).
pub fn eval_fp_across_bin_f64(op: FpAcrossOp, a: f64, b: f64) -> f64 {
    match op {
        FpAcrossOp::Fmaxv => {
            if a.is_nan() || b.is_nan() {
                f64::NAN
            } else {
                unsafe { fmax(a, b) }
            }
        }
        FpAcrossOp::Fminv => {
            if a.is_nan() || b.is_nan() {
                f64::NAN
            } else {
                unsafe { fmin(a, b) }
            }
        }
        FpAcrossOp::Fmaxnmv => {
            if a.is_nan() {
                b
            } else if b.is_nan() {
                a
            } else {
                unsafe { fmax(a, b) }
            }
        }
        FpAcrossOp::Fminnmv => {
            if a.is_nan() {
                b
            } else if b.is_nan() {
                a
            } else {
                unsafe { fmin(a, b) }
            }
        }
    }
}

/// Standalone SVE FADDV formula: sequential left-to-right sum in native
/// `f32` precision. There is no Advanced SIMD FADDV encoding and no
/// decode in this file produces this operation (see the top TODO); it
/// is an evaluation helper only, like slice 28's FNMLA helpers.
pub fn eval_faddv_f32(lanes: &[f32]) -> f32 {
    let mut acc = 0.0f32;
    for &x in lanes {
        acc += x;
    }
    acc
}

/// Standalone SVE FADDV formula, double precision. See `eval_faddv_f32`.
pub fn eval_faddv_f64(lanes: &[f64]) -> f64 {
    let mut acc = 0.0f64;
    for &x in lanes {
        acc += x;
    }
    acc
}

/// Decode an across-lanes instruction.
///
/// Row selection follows the C loop order at interp.c:548-553
/// (ADDV, then the first-lane arm, then MAX, then MIN), with the
/// ARM-defined FP rows (documented at the top) slotted into the
/// otherwise-`Unknown` space. `Err(Undef)` for the half-precision FP
/// rows (U=0, `opc5` 12/15, size bit 22 = 0), which C rejects and this
/// port does not support.
pub fn decode_neon_across(insn: u32) -> Result<Option<NeonAcrossDecoded>, NeonReduceError> {
    if !is_neon_across_gate(insn) {
        return Ok(None);
    }
    let q = ((insn >> 30) & 1) != 0;
    let u = ((insn >> 29) & 1) != 0;
    let size = (insn >> 22) & 3;
    let opc5 = (insn >> 12) & 31;
    let b23 = ((size >> 1) & 1) != 0;
    let op = match opc5 {
        27 => NeonAcrossOp::Int(IntReduceOp::Addv),
        10 => NeonAcrossOp::Int(IntReduceOp::Max),
        26 => NeonAcrossOp::Int(IntReduceOp::Min),
        12 | 15 if u && q && size & 1 == 0 && ((insn >> 31) & 1) == 0 => {
            // Single-precision FP rows: .4s only (Q=1, U=1, bit 22 = 0).
            NeonAcrossOp::Fp(match (opc5, b23) {
                (15, false) => FpAcrossOp::Fmaxv,
                (15, true) => FpAcrossOp::Fminv,
                (12, false) => FpAcrossOp::Fmaxnmv,
                _ => FpAcrossOp::Fminnmv,
            })
        }
        12 | 15 if !u && size & 1 == 0 => return Err(NeonReduceError::Undef),
        _ => NeonAcrossOp::Int(IntReduceOp::Unknown),
    };
    Ok(Some(NeonAcrossDecoded {
        op,
        q,
        u,
        size,
        opc5,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    }))
}

/// Execute an already-decoded across-lanes instruction: snapshot `rn`
/// before writing anything (so `rd` may alias `rn`, as in C), then
/// `pc += 4`. The integer loop mirrors interp.c:547-555 literally,
/// including the `Unknown` first-lane quirk (no write, no `pc` advance
/// when it reports `Undef`). The FP rows fold the four `.4s` lanes
/// left-to-right in `f64`, widening/narrowing like the C FP rows.
pub fn execute_decoded_neon_across(
    cpu: &mut Cpu,
    decoded: &NeonAcrossDecoded,
) -> NeonReduceOutcome {
    let next = cpu.pc.wrapping_add(4);
    let a = cpu.get_v128(decoded.rn);
    match decoded.op {
        NeonAcrossOp::Fp(fop) => {
            // Decode guarantees the .4s arrangement (Q=1, U=1).
            let mut acc = lane_f32(a, 0) as f64;
            for i in 1..4 {
                acc = eval_fp_across_bin_f64(fop, acc, lane_f32(a, i) as f64);
            }
            let mut r: u128 = 0;
            put_lane_f32(&mut r, 0, acc as f32);
            cpu.set_v128(decoded.rd, r);
            cpu.pc = next;
            NeonReduceOutcome::Executed
        }
        NeonAcrossOp::Int(iop) => {
            let esz = decoded.elem_bytes();
            let bits = esz * 8;
            let mut acc: u64 = 0;
            let mut first = true;
            for i in 0..decoded.lane_count() {
                let av = get_elem(a, i, esz);
                match iop {
                    IntReduceOp::Addv => {
                        acc = acc.wrapping_add(av);
                    }
                    IntReduceOp::Max => {
                        if first {
                            acc = av;
                            first = false;
                        } else if decoded.u {
                            if av > acc {
                                acc = av;
                            }
                        } else if sext(av, bits) > sext(acc, bits) {
                            acc = av;
                        }
                    }
                    IntReduceOp::Min => {
                        if first {
                            acc = av;
                            first = false;
                        } else if decoded.u {
                            if av < acc {
                                acc = av;
                            }
                        } else if sext(av, bits) < sext(acc, bits) {
                            acc = av;
                        }
                    }
                    IntReduceOp::Unknown => {
                        if first {
                            acc = av;
                            first = false;
                        } else {
                            return NeonReduceOutcome::Undef;
                        }
                    }
                }
            }
            let r = set_elem(0, 0, esz, acc);
            cpu.set_v128(decoded.rd, r);
            cpu.pc = next;
            NeonReduceOutcome::Executed
        }
    }
}

/// Decode and, if this is an across-lanes instruction, execute it.
/// The `Undef` case leaves `cpu` completely untouched, as in C.
pub fn execute_neon_across(cpu: &mut Cpu, insn: u32) -> NeonReduceOutcome {
    match decode_neon_across(insn) {
        Ok(None) => NeonReduceOutcome::NotMatching,
        Err(NeonReduceError::Undef) => NeonReduceOutcome::Undef,
        Ok(Some(decoded)) => execute_decoded_neon_across(cpu, &decoded),
    }
}

// ---------------------------------------------------------------------------
// ASIMD pairwise long (same interp.c:472 outer gate, bits 20-16 == 0):
// SADDLP/UADDLP and SADALP/UADALP. Not in C (`goto undef`); see top TODO.
// ---------------------------------------------------------------------------

/// Pairwise-long operation selected by `opc5` (bits 16-12); signedness
/// comes from the separate `u` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairwiseLongOp {
    /// `opc5 == 2`: SADDLP (`u == false`) / UADDLP (`u == true`).
    AddPairLong,
    /// `opc5 == 6`: SADALP / UADALP (adds the old destination lane).
    AddAccumPairLong,
}

/// A decoded pairwise-long instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairwiseLongDecoded {
    pub op: PairwiseLongOp,
    /// Bit 30 (Q): 128-bit vs 64-bit arrangement.
    pub q: bool,
    /// Bit 29 (U): unsigned (`true`) vs signed (`false`) sources.
    pub u: bool,
    /// Bits 23-22 (`size`): source element size is `1 << size` bytes;
    /// `size == 3` is reserved and decodes to `Undef`.
    pub size: u32,
    /// Bits 16-12.
    pub opc5: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

impl PairwiseLongDecoded {
    /// Total operand bytes: `Q ? 16 : 8`.
    pub const fn total_bytes(&self) -> u32 {
        if self.q {
            16
        } else {
            8
        }
    }

    /// Source element size in bytes: `1 << size`.
    pub const fn src_elem_bytes(&self) -> u32 {
        1 << self.size
    }

    /// Destination element size in bytes: twice the source size.
    pub const fn dst_elem_bytes(&self) -> u32 {
        self.src_elem_bytes() * 2
    }

    /// Destination lane count: `total / (2 * esz)`.
    pub fn lane_count(&self) -> u32 {
        self.total_bytes() / self.dst_elem_bytes()
    }
}

/// The pairwise-long sub-gate inside the C outer gate at interp.c:472:
/// `((insn>>24)&0x1F)==0x0E && ((insn>>21)&1)==1 && ((insn>>10)&3)==2
/// && ((insn>>17)&0xF)==0 && ((insn>>16)&1)==0` (bits 20-16 == 0).
pub const fn is_pairwise_long_gate(insn: u32) -> bool {
    ((insn >> 24) & 0x1F) == 0x0E
        && ((insn >> 21) & 1) == 1
        && ((insn >> 10) & 3) == 2
        && ((insn >> 17) & 0xF) == 0
        && ((insn >> 16) & 1) == 0
}

/// Decode a pairwise-long instruction. `Ok(None)` outside the gate or
/// for `opc5` values owned by the `f1716 == 0` one-source rows
/// (REV/CNT/CLS/... at interp.c:533-543). `Err(Undef)` for the two
/// `size == 3` rows and for bit-31-set words, which ARM does not
/// allocate here and C rejects with `goto undef`.
pub fn decode_pairwise_long(insn: u32) -> Result<Option<PairwiseLongDecoded>, NeonReduceError> {
    if !is_pairwise_long_gate(insn) {
        return Ok(None);
    }
    let opc5 = (insn >> 12) & 31;
    let op = match opc5 {
        2 => PairwiseLongOp::AddPairLong,
        6 => PairwiseLongOp::AddAccumPairLong,
        _ => return Ok(None),
    };
    let size = (insn >> 22) & 3;
    if size == 3 || ((insn >> 31) & 1) != 0 {
        return Err(NeonReduceError::Undef);
    }
    Ok(Some(PairwiseLongDecoded {
        op,
        q: ((insn >> 30) & 1) != 0,
        u: ((insn >> 29) & 1) != 0,
        size,
        opc5,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    }))
}

/// Execute an already-decoded pairwise-long instruction: snapshot
/// `rn` and the old `rd` before writing anything (so `rd` may alias
/// `rn`), then `pc += 4`. Destination lanes are twice the source
/// width, zero above the arrangement; the accumulating form adds the
/// old destination lane (read as signed/unsigned to match `u`).
pub fn execute_decoded_pairwise_long(
    cpu: &mut Cpu,
    decoded: &PairwiseLongDecoded,
) -> NeonReduceOutcome {
    let next = cpu.pc.wrapping_add(4);
    let sesz = decoded.src_elem_bytes();
    let desz = decoded.dst_elem_bytes();
    let sbits = sesz * 8;
    let dbits = desz * 8;
    let a = cpu.get_v128(decoded.rn);
    let old = cpu.get_v128(decoded.rd);
    let total_mask: u128 = if decoded.total_bytes() >= 16 {
        u128::MAX
    } else {
        (1u128 << 64) - 1
    };
    let mut r: u128 = if decoded.op == PairwiseLongOp::AddAccumPairLong {
        old & total_mask
    } else {
        0
    };
    for i in 0..decoded.lane_count() {
        let x = get_elem(a, 2 * i, sesz);
        let y = get_elem(a, 2 * i + 1, sesz);
        let pair: i128 = if decoded.u {
            x as i128 + y as i128
        } else {
            sext(x, sbits) as i128 + sext(y, sbits) as i128
        };
        let acc: i128 = match decoded.op {
            PairwiseLongOp::AddPairLong => pair,
            PairwiseLongOp::AddAccumPairLong => {
                let ov = get_elem(old, i, desz);
                let ov_wide: i128 = if decoded.u {
                    ov as i128
                } else {
                    sext(ov, dbits) as i128
                };
                ov_wide + pair
            }
        };
        r = set_elem(r, i, desz, acc as u64);
    }
    cpu.set_v128(decoded.rd, r);
    cpu.pc = next;
    NeonReduceOutcome::Executed
}

/// Decode and, if this is a pairwise-long instruction, execute it.
/// The `Undef` case leaves `cpu` completely untouched, as in C.
pub fn execute_pairwise_long(cpu: &mut Cpu, insn: u32) -> NeonReduceOutcome {
    match decode_pairwise_long(insn) {
        Ok(None) => NeonReduceOutcome::NotMatching,
        Err(NeonReduceError::Undef) => NeonReduceOutcome::Undef,
        Ok(Some(decoded)) => execute_decoded_pairwise_long(cpu, &decoded),
    }
}

/// Try every form in this slice, in C dispatch order (the interp.c:472
/// outer block, across-lanes sub-gate `bits 20-17 == 8` first, then the
/// pairwise-long sub-gate `bits 20-16 == 0`; the gates are disjoint).
/// `Undef` leaves `cpu` completely untouched, as in C.
pub fn execute_neon_reduce(cpu: &mut Cpu, insn: u32) -> NeonReduceOutcome {
    let outcome = execute_neon_across(cpu, insn);
    if outcome != NeonReduceOutcome::NotMatching {
        return outcome;
    }
    execute_pairwise_long(cpu, insn)
}
