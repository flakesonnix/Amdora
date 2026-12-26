// Ported from C sources:
//   TranslationLayer/src/tl.h:35        (sext)
//   TranslationLayer/src/tl.h:61-62     (Cpu layout, mirrored locally below)
//   TranslationLayer/src/interp.c:29-40 (get_v128/set_v128 concept, get_elem/set_elem; lane 0 is low bits)
//   TranslationLayer/src/interp.c:59-68 (fp_to_int: rounding-mode dispatch + manual saturation)
//   TranslationLayer/src/interp.c:472-517 (ASIMD FP one-source: SCVTF/UCVTF vector, opc11==27;
//                                          FCVT to int vector, opc11==21/23/25)
//   TranslationLayer/src/interp.c:615-682, esp. 660-679 (ASIMD shift-by-immediate fixed-point:
//                                          SCVTF/UCVTF opc==28, FCVTZS/FCVTZU opc==31)
//   TranslationLayer/src/interp.c:1119-1144, esp. 1139-1140 (scalar FP DP1 FCVT single<->double:
//                                          widening via an f64 value, narrowing via an
//                                          (float) cast -- the pattern fcvt_fp_lane reuses)
// TODO: integrate into run_interp dispatch (fetch/trace/pc-next, undef trap, and
//       deduplication of the locally defined Cpu/lane helpers/fp_to_int with the
//       earlier slices' shared definitions).
// TODO: interp.c has NO ASIMD vector FCVT between half/single/double: the block at
//       472-557 has no FP->FP opcode (size&1 selects 4/8-byte lanes, size>>1 is the
//       FCVT-to-int rounding selector), the scalar DP1 block rejects type>1, and the
//       FP16 code at 692-703 is FMOV-immediate bit construction only. The fcvt_fp_lane
//       and f16 helpers below are therefore standalone IEEE round-to-nearest-even lane
//       conversions (for a future FEAT_FP16 slice), NOT wired to any decode here; in
//       the current C those encodings remain undef. Do not dispatch them from
//       run_interp until a C counterpart exists.
// TODO: FRINT opcodes 17/19 share the one-source block at 490 (and the unreachable
//       duplicate at 518); they are deliberately left NotMatching for their own slice.
// TODO: FP exception flags are ignored, as in C; fp_to_int's clamping is the C manual
//       saturation, not hardware saturation. NaN payloads through the new f16 narrowing
//       helpers have no C counterpart to match (sign + quiet bit are preserved).

use std::os::raw::c_int;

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
    /// `get_v128`: vector register `r` as a `u128`, lane 0 in the low bits
    /// (the C `memcpy` of `cpu.v[r]` on a little-endian host).
    pub fn get_v128(&self, r: u32) -> u128 {
        let r = (r & 31) as usize;
        ((self.v[r][1] as u128) << 64) | (self.v[r][0] as u128)
    }

    /// `set_v128`: store all 16 bytes of `val` into vector register `r`.
    pub fn set_v128(&mut self, r: u32, val: u128) {
        let r = (r & 31) as usize;
        self.v[r][0] = val as u64;
        self.v[r][1] = (val >> 64) as u64;
    }
}

fn lane_mask(esz: u32) -> u64 {
    if esz >= 8 {
        u64::MAX
    } else if esz == 0 {
        0
    } else {
        (1u64 << (esz * 8)) - 1
    }
}

/// `get_elem` (`interp.c:32-35`): extract element `idx` of `esz` bytes from the
/// low end of `v`. Out-of-range shifts yield 0, as in C.
pub fn get_elem(v: u128, idx: u32, esz: u32) -> u64 {
    let sh = match idx.checked_mul(esz).and_then(|b| b.checked_mul(8)) {
        Some(s) => s,
        None => return 0,
    };
    if sh >= 128 {
        return 0;
    }
    ((v >> sh) as u64) & lane_mask(esz)
}

/// `set_elem` (`interp.c:36-40`): insert `val` (masked to `esz` bytes) as element
/// `idx` of `v`. C has no range guard here (its callers are always in range);
/// out-of-range indices leave `v` unchanged instead of invoking UB.
pub fn set_elem(v: u128, idx: u32, esz: u32, val: u64) -> u128 {
    let sh = match idx.checked_mul(esz).and_then(|b| b.checked_mul(8)) {
        Some(s) => s,
        None => return v,
    };
    if sh >= 128 {
        return v;
    }
    let m = lane_mask(esz);
    let mask = (m as u128) << sh;
    (v & !mask) | (((val & m) as u128) << sh)
}

/// `sext` (`tl.h:35`): sign-extend the low `bits` of `v`.
pub fn sext(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        v as i64
    } else if bits == 0 {
        0
    } else {
        let m = 1u64 << (bits - 1);
        ((v ^ m).wrapping_sub(m)) as i64
    }
}

// libm calls used by the C code, exactly as called there.
extern "C" {
    fn nearbyint(x: f64) -> f64;
    fn ceil(x: f64) -> f64;
    fn floor(x: f64) -> f64;
    fn round(x: f64) -> f64;
    fn trunc(x: f64) -> f64;
    fn ldexp(x: f64, exp: c_int) -> f64;
}

/// `fp_to_int` (`interp.c:59-68`): round `v` per `rmode` (0 = nearbyint,
/// 1 = ceil, 2 = floor, 4 = round, anything else = trunc), then convert to a
/// 32/64-bit signed/unsigned integer with the C code's manual saturation.
/// NaN yields 0. The magnitude bounds below are exact f64 values (2^64, 2^63, ...).
pub fn fp_to_int(v: f64, sf: bool, unsig: bool, rmode: i32) -> u64 {
    if v.is_nan() {
        return 0;
    }
    let rv = match rmode {
        0 => unsafe { nearbyint(v) },
        1 => unsafe { ceil(v) },
        2 => unsafe { floor(v) },
        4 => unsafe { round(v) },
        _ => unsafe { trunc(v) },
    };
    if unsig {
        if sf {
            if rv >= 18446744073709551616.0 {
                return u64::MAX;
            }
            if rv <= 0.0 {
                return 0;
            }
            return rv as u64;
        }
        if rv >= 4294967296.0 {
            return 0xFFFF_FFFF;
        }
        if rv <= 0.0 {
            return 0;
        }
        return (rv as u32) as u64;
    }
    if sf {
        if rv >= 9223372036854775808.0 {
            return i64::MAX as u64;
        }
        // The C literal -9223372036854775809.0 rounds to -2^63 in f64.
        if rv <= -9223372036854775808.0 {
            return i64::MIN as u64;
        }
        return (rv as i64) as u64;
    }
    if rv >= 2147483648.0 {
        return 0x7FFF_FFFF;
    }
    if rv <= -2147483649.0 {
        return 0x8000_0000;
    }
    (rv as i32) as u32 as u64
}

/// Round `sig >> shift` to nearest, ties to even. Private helper for the f16
/// narrowing below; callers pass a 53-bit significand.
fn shr_round_even(sig: u64, shift: u32) -> u64 {
    if shift == 0 {
        return sig;
    }
    if shift > 64 {
        return 0;
    }
    if shift == 64 {
        // kept == 0 and the halfway point is 2^63 (tie goes to even, i.e. 0).
        return if sig > (1u64 << 63) { 1 } else { 0 };
    }
    let kept = sig >> shift;
    let rem = sig & ((1u64 << shift) - 1);
    let halfway = 1u64 << (shift - 1);
    if rem > halfway || (rem == halfway && kept & 1 == 1) {
        kept + 1
    } else {
        kept
    }
}

/// Half-precision bits of `f` under IEEE round-to-nearest-even. No C counterpart:
/// interp.c never converts to FP16 (cf. the TODO at the top of this file).
pub fn f64_to_f16(f: f64) -> u16 {
    let bits = f.to_bits();
    let sign = ((bits >> 63) as u16) << 15;
    let exp = ((bits >> 52) & 0x7FF) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    if exp == 0x7FF {
        if frac == 0 {
            return sign | 0x7C00;
        }
        // NaN: keep the sign and the top payload bits, set the quiet bit.
        return sign | 0x7C00 | 0x0200 | (((frac >> 43) as u16) & 0x01FF);
    }
    if exp == 0 {
        // Zero, or an f64 subnormal (< 2^-1022, far below half of the smallest
        // FP16 subnormal): rounds to a signed zero.
        return sign;
    }
    let sig = frac | (1u64 << 52);
    let e = exp - 1023;
    if e > 15 {
        return sign | 0x7C00;
    }
    if e >= -14 {
        let mut mant = shr_round_even(sig, 42);
        let mut ee = e;
        if mant == 2048 {
            mant = 1024;
            ee += 1;
        }
        if ee > 15 {
            return sign | 0x7C00;
        }
        return sign | (((ee + 15) as u16) << 10) | ((mant & 0x3FF) as u16);
    }
    // FP16 subnormal (or rounds up to the smallest normal, encoding 0x0400):
    // units of 2^-24 are sig * 2^(e-28).
    let shift = (28 - e) as u32;
    let units = shr_round_even(sig, shift);
    sign | (units as u16)
}

/// Half-precision bits of `f`. Widening f32 to f64 is exact, so converting via
/// `f64_to_f16` is a single correct rounding (no double-rounding hazard).
pub fn f32_to_f16(f: f32) -> u16 {
    f64_to_f16(f as f64)
}

/// Exact widening of an FP16 bit pattern to f32.
pub fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h >> 15) & 1) as u32;
    let exp = ((h >> 10) & 0x1F) as i32;
    let frac = (h & 0x3FF) as u32;
    let bits: u32 = if exp == 31 {
        (sign << 31) | 0x7F80_0000 | (frac << 13)
    } else if exp == 0 {
        if frac == 0 {
            sign << 31
        } else {
            // Normalize the subnormal: m becomes 1.xxx (11-bit significand).
            let mut m = frac;
            let mut e: i32 = -14;
            while m & 0x0400 == 0 {
                m <<= 1;
                e -= 1;
            }
            (sign << 31) | (((e + 127) as u32) << 23) | ((m & 0x3FF) << 13)
        }
    } else {
        (sign << 31) | (((exp - 15 + 127) as u32) << 23) | (frac << 13)
    };
    f32::from_bits(bits)
}

/// Exact widening of an FP16 bit pattern to f64 (via f32, which is exact).
pub fn f16_to_f64(h: u16) -> f64 {
    f16_to_f32(h) as f64
}

/// Floating-point lane formats for `fcvt_fp_lane`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FpFormat {
    Half,
    Single,
    Double,
}

impl FpFormat {
    /// Lane size in bytes.
    pub const fn size_bytes(self) -> u32 {
        match self {
            FpFormat::Half => 2,
            FpFormat::Single => 4,
            FpFormat::Double => 8,
        }
    }

    fn mask(self) -> u64 {
        match self {
            FpFormat::Half => 0xFFFF,
            FpFormat::Single => 0xFFFF_FFFF,
            FpFormat::Double => u64::MAX,
        }
    }
}

/// Convert one floating-point lane between half/single/double, returning the
/// destination bit pattern zero-extended to `u64`. Single<->double follows the
/// C scalar DP1 shape (`interp.c:1139-1140`): widening through f64 is exact,
/// narrowing is a plain f32 cast. The half directions use the IEEE
/// round-to-nearest-even helpers above (no C counterpart; see the top TODO).
pub fn fcvt_fp_lane(src_bits: u64, src: FpFormat, dst: FpFormat) -> u64 {
    use FpFormat::*;
    match (src, dst) {
        (Half, Half) | (Single, Single) | (Double, Double) => src_bits & src.mask(),
        (Half, Single) => f16_to_f32(src_bits as u16).to_bits() as u64,
        (Half, Double) => f16_to_f64(src_bits as u16).to_bits(),
        (Single, Half) => f32_to_f16(f32::from_bits(src_bits as u32)) as u64,
        (Single, Double) => (f32::from_bits(src_bits as u32) as f64).to_bits(),
        (Double, Single) => (f64::from_bits(src_bits) as f32).to_bits() as u64,
        (Double, Half) => f64_to_f16(f64::from_bits(src_bits)) as u64,
    }
}

/// Vector lane `i` of `fesz` bytes (4 or 8) read as an f64, exactly as the C
/// loops do: an f32 lane is promoted to double, an f64 lane is read directly.
pub fn vec_fp_lane_as_f64(a: u128, i: u32, fesz: u32) -> f64 {
    if fesz == 4 {
        f32::from_bits(get_elem(a, i, 4) as u32) as f64
    } else {
        f64::from_bits(get_elem(a, i, 8))
    }
}

/// Integer lane to floating-point bits, as in `interp.c:494-498` (plain) and
/// `660-667` (fixed-point): the lane is converted to f64 (zero- or
/// sign-extended per `unsig`), scaled by `ldexp(.., scale_exp)` (0 for the
/// plain form, `-fbits` for the fixed-point form), then narrowed to f32 when
/// `fesz == 4`.
pub fn int_lane_to_fp_bits(iv: u64, fesz: u32, unsig: bool, scale_exp: i32) -> u64 {
    let x: f64 = if unsig {
        iv as f64
    } else {
        sext(iv, fesz * 8) as f64
    };
    let v = unsafe { ldexp(x, scale_exp as c_int) };
    if fesz == 4 {
        (v as f32).to_bits() as u64
    } else {
        v.to_bits()
    }
}

/// Outcome of attempting one of this slice's instructions against the interpreter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecFpConvOutcome {
    /// The encoding belongs to another slice; `cpu` is untouched.
    NotMatching,
    /// Executed; `cpu.pc` has advanced by 4.
    Executed,
    /// Matched this slice's encoding but the C code takes `goto undef`;
    /// `cpu` is completely untouched.
    Undef,
}

/// Detection exactly as in C (`interp.c:472`).
pub const fn is_asimd_fp_one_source(insn: u32) -> bool {
    ((insn >> 24) & 0x1F) == 0x0E && ((insn >> 21) & 1) == 1 && ((insn >> 10) & 3) == 2
}

/// The FCVT-to-int rounding selector of `interp.c:510`, as an `fp_to_int` rmode.
pub const fn fcvt_to_int_rmode(opc11: u32, b23: bool) -> i32 {
    if opc11 == 21 {
        if b23 {
            1
        } else {
            0
        }
    } else if opc11 == 23 {
        if b23 {
            3
        } else {
            2
        }
    } else {
        4
    }
}

/// Operation selected by opc11 (bits 15-11) and U (bit 29) in the one-source block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecFpConvOp {
    /// opc11 == 27, U == 0: SCVTF (vector).
    Scvtf,
    /// opc11 == 27, U == 1: UCVTF (vector).
    Ucvtf,
    /// opc11 == 21/23/25: FCVT to integer (vector); `U` selects signed/unsigned.
    FcvtToInt { rmode: i32 },
}

/// A decoded ASIMD one-source vector conversion (`f1716 == 1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VecFpConvDecoded {
    /// Bit 30.
    pub q: bool,
    /// Bit 29.
    pub u: bool,
    /// Bits 23-22.
    pub size: u32,
    /// Bit 23 (`size` bit 1): rounding selector for FCVT-to-int, unused otherwise.
    pub b23: bool,
    /// Bit 22 (`size` bit 0).
    pub isd: bool,
    /// Lane size in bytes: 8 if `isd`, else 4.
    pub fesz: u32,
    /// Bits 15-11.
    pub opc11: u32,
    pub op: VecFpConvOp,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

/// Decode an ASIMD one-source vector conversion. `None` if `insn` is outside
/// the `interp.c:472` block, has `f1716 != 1`, or has an opc11 this slice does
/// not own (27/21/23/25); the C code executes every such encoding, so there is
/// no `Undef` case in this family.
pub fn decode_vec_fp_conv(insn: u32) -> Option<VecFpConvDecoded> {
    if !is_asimd_fp_one_source(insn) {
        return None;
    }
    if ((insn >> 16) & 31) != 1 {
        return None;
    }
    let u = ((insn >> 29) & 1) != 0;
    let size = (insn >> 22) & 3;
    let b23 = ((size >> 1) & 1) != 0;
    let isd = (size & 1) != 0;
    let opc11 = (insn >> 11) & 31;
    let op = match opc11 {
        27 => {
            if u {
                VecFpConvOp::Ucvtf
            } else {
                VecFpConvOp::Scvtf
            }
        }
        21 | 23 | 25 => VecFpConvOp::FcvtToInt {
            rmode: fcvt_to_int_rmode(opc11, b23),
        },
        _ => return None,
    };
    Some(VecFpConvDecoded {
        q: ((insn >> 30) & 1) != 0,
        u,
        size,
        b23,
        isd,
        fesz: if isd { 8 } else { 4 },
        opc11,
        op,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    })
}

/// Execute an already-decoded one-source vector conversion: snapshot `rn`,
/// build the result from zero (so lanes at or above the Q-selected width are
/// cleared, as in C), write `rd`, then advance `pc` by 4 (wrapping).
pub fn execute_decoded_vec_fp_conv(cpu: &mut Cpu, decoded: &VecFpConvDecoded) -> VecFpConvOutcome {
    let next = cpu.pc.wrapping_add(4);
    let a = cpu.get_v128(decoded.rn);
    let fesz = decoded.fesz;
    let fn_count = (if decoded.q { 16 } else { 8 }) / fesz;
    let mut r: u128 = 0;
    for i in 0..fn_count {
        r = match decoded.op {
            VecFpConvOp::Scvtf => set_elem(r, i, fesz, int_lane_to_fp_bits(get_elem(a, i, fesz), fesz, false, 0)),
            VecFpConvOp::Ucvtf => set_elem(r, i, fesz, int_lane_to_fp_bits(get_elem(a, i, fesz), fesz, true, 0)),
            VecFpConvOp::FcvtToInt { rmode } => {
                let av = vec_fp_lane_as_f64(a, i, fesz);
                let res = fp_to_int(av, fesz == 8, decoded.u, rmode);
                set_elem(r, i, fesz, res)
            }
        };
    }
    cpu.set_v128(decoded.rd, r);
    cpu.pc = next;
    VecFpConvOutcome::Executed
}

/// Decode and, if this is a one-source vector conversion, execute it.
pub fn execute_vec_fp_conv(cpu: &mut Cpu, insn: u32) -> VecFpConvOutcome {
    match decode_vec_fp_conv(insn) {
        None => VecFpConvOutcome::NotMatching,
        Some(decoded) => execute_decoded_vec_fp_conv(cpu, &decoded),
    }
}

/// Detection exactly as in C (`interp.c:615`).
pub const fn is_asimd_shift_by_imm(insn: u32) -> bool {
    ((insn >> 24) & 0x1F) == 0x0F && ((insn >> 19) & 0x1F) != 0 && ((insn >> 10) & 1) != 0
}

/// Decoding matched a fixed-point conversion encoding the C code rejects
/// (`goto undef` at `interp.c:662`/`671`, or the `!ebits` check at `621`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecFpFixedError {
    Undef,
}

/// Operation selected by opc (bits 15-11) and U (bit 29) in the shift-by-immediate block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecFpFixedOp {
    /// opc == 28, U == 0: SCVTF fixed-point.
    ScvtfFixed,
    /// opc == 28, U == 1: UCVTF fixed-point.
    UcvtfFixed,
    /// opc == 31, U == 0: FCVTZS fixed-point.
    FcvtzsFixed,
    /// opc == 31, U == 1: FCVTZU fixed-point.
    FcvtzuFixed,
}

/// A decoded ASIMD shift-by-immediate fixed-point conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VecFpFixedDecoded {
    /// Bit 30.
    pub q: bool,
    /// Bit 29.
    pub u: bool,
    pub op: VecFpFixedOp,
    /// Bits 22-19.
    pub immh: u32,
    /// Bits 18-16.
    pub immb: u32,
    /// Bits 22-16 (`(immh << 3) | immb`, the C variable `V`).
    pub v_imm: u32,
    /// Element size in bits (32 or 64 here; 8/16/0 are `Undef`, as in C).
    pub ebits: u32,
    /// `2 * ebits - v_imm` (the C variable `fbits`).
    pub fbits: i32,
    /// Lane size in bytes (`ebits / 8`).
    pub esz: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

/// Decode an ASIMD shift-by-immediate fixed-point conversion. `Ok(None)` if
/// `insn` is outside the `interp.c:615` block or its opc (bits 15-11) is not
/// 28/31; `Err(Undef)` if it is one of those but `ebits` is not 32 or 64,
/// mirroring the C `goto undef` paths (destination untouched).
pub fn decode_vec_fp_fixed(insn: u32) -> Result<Option<VecFpFixedDecoded>, VecFpFixedError> {
    if !is_asimd_shift_by_imm(insn) {
        return Ok(None);
    }
    let opc = (insn >> 11) & 31;
    if opc != 28 && opc != 31 {
        return Ok(None);
    }
    let u = ((insn >> 29) & 1) != 0;
    let immh = (insn >> 19) & 15;
    let immb = (insn >> 16) & 7;
    let v_imm = (immh << 3) | immb;
    let ebits: u32 = if immh & 8 != 0 {
        64
    } else if immh & 4 != 0 {
        32
    } else if immh & 2 != 0 {
        16
    } else if immh & 1 != 0 {
        8
    } else {
        0
    };
    if ebits != 32 && ebits != 64 {
        return Err(VecFpFixedError::Undef);
    }
    let op = match (opc, u) {
        (28, false) => VecFpFixedOp::ScvtfFixed,
        (28, true) => VecFpFixedOp::UcvtfFixed,
        (31, false) => VecFpFixedOp::FcvtzsFixed,
        _ => VecFpFixedOp::FcvtzuFixed,
    };
    Ok(Some(VecFpFixedDecoded {
        q: ((insn >> 30) & 1) != 0,
        u,
        op,
        immh,
        immb,
        v_imm,
        ebits,
        fbits: 2 * (ebits as i32) - (v_imm as i32),
        esz: ebits / 8,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    }))
}

/// Execute an already-decoded fixed-point vector conversion: snapshot `rn`,
/// build the result from zero, write `rd`, then advance `pc` by 4 (wrapping).
pub fn execute_decoded_vec_fp_fixed(cpu: &mut Cpu, decoded: &VecFpFixedDecoded) -> VecFpConvOutcome {
    let next = cpu.pc.wrapping_add(4);
    let a = cpu.get_v128(decoded.rn);
    let esz = decoded.esz;
    let n = (if decoded.q { 16 } else { 8 }) / esz;
    let mut r: u128 = 0;
    for i in 0..n {
        r = match decoded.op {
            VecFpFixedOp::ScvtfFixed => set_elem(
                r,
                i,
                esz,
                int_lane_to_fp_bits(get_elem(a, i, esz), esz, false, -decoded.fbits),
            ),
            VecFpFixedOp::UcvtfFixed => set_elem(
                r,
                i,
                esz,
                int_lane_to_fp_bits(get_elem(a, i, esz), esz, true, -decoded.fbits),
            ),
            VecFpFixedOp::FcvtzsFixed | VecFpFixedOp::FcvtzuFixed => {
                let fv = vec_fp_lane_as_f64(a, i, esz);
                let v = unsafe { ldexp(fv, decoded.fbits as c_int) };
                let res = fp_to_int(v, decoded.ebits == 64, decoded.u, 3);
                set_elem(r, i, esz, res)
            }
        };
    }
    cpu.set_v128(decoded.rd, r);
    cpu.pc = next;
    VecFpConvOutcome::Executed
}

/// Decode and, if this is a fixed-point vector conversion, execute it. The
/// `Undef` case leaves `cpu` completely untouched, as in C.
pub fn execute_vec_fp_fixed(cpu: &mut Cpu, insn: u32) -> VecFpConvOutcome {
    match decode_vec_fp_fixed(insn) {
        Ok(None) => VecFpConvOutcome::NotMatching,
        Err(VecFpFixedError::Undef) => VecFpConvOutcome::Undef,
        Ok(Some(decoded)) => execute_decoded_vec_fp_fixed(cpu, &decoded),
    }
}

/// Try both conversion families of this slice against `insn`, in the C
/// dispatch order (the one-source block precedes shift-by-immediate; the two
/// encodings are disjoint, so the order is unobservable).
pub fn execute_neon_vec_fp_conv(cpu: &mut Cpu, insn: u32) -> VecFpConvOutcome {
    let one_source = execute_vec_fp_conv(cpu, insn);
    if one_source != VecFpConvOutcome::NotMatching {
        return one_source;
    }
    execute_vec_fp_fixed(cpu, insn)
}
