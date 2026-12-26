// Slice 14 -- scalar FP 1-source (DP1) and int <-> FP conversions.
//
// C sources ported (TranslationLayer/src/interp.c unless noted):
//   - lines 5-6:        get_reg / set_reg (subset needed by these blocks)
//   - tl.h line 35:     sext (needed by the fixed-point helpers)
//   - tl.h lines 61-62: Cpu layout (x[31], sp, pc, N/Z/C/V, v[32][2])
//   - lines 55-58:      gv_s / gv_d / sv_s / sv_d
//   - lines 59-68:      fp_to_int
//   - lines 1050-1070:  scalar FP <-> int conversions (bits 15-10 == 0):
//                       SCVTF / UCVTF (codes 34/35) and the
//                       FCVTNS/NU/PS/PU/MS/MU/ZS/ZU family (codes with
//                       (code & 7) <= 1, rmode = ((code - 32) >> 3) & 3)
//   - lines 1118-1145:  scalar FP DP1: FMOV (register), FABS, FNEG, FSQRT,
//                       FCVT between precisions, FRINTN/P/M/Z/A/I/X
//   - lines 660-679:    ASIMD fixed-point conversion arithmetic
//                       (SCVTF/UCVTF fixed-point, FCVTZS/U fixed-point):
//                       ported here as element helpers only; the decode
//                       belongs to the ASIMD shift-by-immediate slice.
//                       Line 496's vector SCVTF (ldexp(value, 0)) is the
//                       fbits == 0 case of int_to_fp_fixed.
//
// C semantics preserved faithfully, including the C quirks:
//   - FRINT uses nearbyint/ceil/floor/trunc/round exactly as C does
//     (lines 61, 1127-1132). There is no ldexp in C's FRINT; ldexp appears
//     only in the fixed-point conversions above and is ported via the
//     extern "C" ldexp declaration below.
//   - nearbyint is called through extern "C" so it uses the host current
//     rounding mode, exactly like C (the interpreter never touches FPCR).
//   - FRINTI and FRINTX (b2016 == 7, either b1510) both map to nearbyint,
//     as in C line 1132.
//   - fp_to_int: NaN -> 0 before any rounding/saturation; rmode 0 =
//     nearbyint, 1 = ceil, 2 = floor, 4 = round (half away from zero),
//     anything else (incl. 3, the FCVTZ case) = trunc; saturation bounds
//     and literal constants copied verbatim from C lines 63-67.
//   - Single-precision results are computed in f64 and narrowed with
//     `as f32`, exactly like C's `(float)` casts (double rounding and
//     NaN quieting behaviour preserved; no bit-exact shortcuts).
//   - sv_s/sv_d zero the upper 64 bits of the destination register.
//   - type (bits 23-22) values 2 and 3 are undef, as in C.
//
// TODO (integration / later slices):
//   - Wire try_exec_scalar_fp_int_conversion and try_exec_scalar_fp_dp1
//     into the 0x1E dispatch block in C order (conversions are checked
//     before FCSEL/FCMP/FMOV-immediate/DP2/DP1 there). Each function
//     returns FpOutcome::NotHandled when its C gate does not match,
//     FpOutcome::Undef where C does `goto undef`, and FpOutcome::Handled
//     after performing the register write. Advancing pc (`cpu.pc = next`)
//     is the caller's job, mirroring C; these functions never touch pc.
//   - FPSR exception flags are not modelled (C sets none for these ops).
//     FPCR is not modelled either: FRINTI/FRINTX stay conflated into
//     nearbyint until/unless FPCR tracking is added.
//   - Scalar fixed-point encoding (bits 15-10 = scale != 0) is undef in C
//     and is intentionally not decoded here; when it is added, decode
//     fbits from the scale field and reuse int_to_fp_fixed /
//     fp_to_int_fixed. The ASIMD shift-by-immediate slice should call the
//     same helpers for its opc 28/31 cases (C lines 660-679), applying
//     its ebits==32|64 undef guard at the decode site.
//   - When the shared Cpu/register helpers land in an earlier slice,
//     delete the local copies below (get_reg/set_reg/sext/Cpu) and keep
//     the gv_s/gv_d/sv_s/sv_d/fp_to_int names, which match C exactly.
//   - Link: nearbyint and ldexp come from libSystem/libm, as in C.

// std + own extern "C" declarations only; no external crates.
use std::os::raw::c_int;

unsafe extern "C" {
    fn nearbyint(x: f64) -> f64;
    fn ldexp(x: f64, exp: c_int) -> f64;
}

/// Host nearbyint: round to integral value using the current rounding
/// mode (C `nearbyint`). The interpreter does not model FPCR, so this is
/// the host mode, exactly as in C.
fn host_nearbyint(x: f64) -> f64 {
    // SAFETY: nearbyint is a pure libc math function (same link
    // requirement as the C original).
    unsafe { nearbyint(x) }
}

/// Host ldexp (C `ldexp`): x * 2^exp with correct scaling of
/// subnormals/infinities, unlike a naive `x * 2f64.powi(exp)`.
fn ldexp_f64(x: f64, exp: i32) -> f64 {
    // SAFETY: ldexp is a pure libc math function (same link requirement
    // as the C original).
    unsafe { ldexp(x, exp as c_int) }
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

/// Sign-extend the low `bits` bits of `v` (tl.h line 35).
/// Precondition (as in C, where get_elem masks first): 1 <= bits <= 64
/// and any bits above `bits` in `v` are already clear.
pub fn sext(v: u64, bits: i32) -> i64 {
    if bits >= 64 {
        return v as i64;
    }
    let m = 1u64 << ((bits - 1) as u32);
    (v ^ m).wrapping_sub(m) as i64
}

/// C get_reg (interp.c line 5), with `sf`/`use_sp` as bools.
fn get_reg(cpu: &Cpu, r: u32, sf: bool, use_sp: bool) -> u64 {
    if r == 31 {
        return if use_sp { cpu.sp } else { 0 };
    }
    let v = cpu.x[r as usize];
    if sf {
        v
    } else {
        v as u32 as u64
    }
}

/// C set_reg (interp.c line 6), with `sf`/`use_sp` as bools.
fn set_reg(cpu: &mut Cpu, r: u32, sf: bool, use_sp: bool, val: u64) {
    if r == 31 {
        if use_sp {
            cpu.sp = val;
        }
        return;
    }
    cpu.x[r as usize] = if sf { val } else { val as u32 as u64 };
}

/// C gv_s (interp.c line 55): low 32 bits of vector register `r` as f32.
pub fn gv_s(cpu: &Cpu, r: usize) -> f32 {
    f32::from_bits(cpu.v[r][0] as u32)
}

/// C gv_d (interp.c line 56): low 64 bits of vector register `r` as f64.
pub fn gv_d(cpu: &Cpu, r: usize) -> f64 {
    f64::from_bits(cpu.v[r][0])
}

/// C sv_s (interp.c line 57): store f32 into vector register `r`,
/// zeroing the upper 64 bits.
pub fn sv_s(cpu: &mut Cpu, r: usize, f: f32) {
    cpu.v[r][0] = f.to_bits() as u64;
    cpu.v[r][1] = 0;
}

/// C sv_d (interp.c line 58): store f64 into vector register `r`,
/// zeroing the upper 64 bits.
pub fn sv_d(cpu: &mut Cpu, r: usize, d: f64) {
    cpu.v[r][0] = d.to_bits();
    cpu.v[r][1] = 0;
}

/// C fp_to_int (interp.c lines 59-68).
///
/// `rmode`: 0 = nearbyint, 1 = ceil, 2 = floor, 4 = round (half away
/// from zero), anything else = trunc. NaN converts to 0. Out-of-range
/// values saturate to the target integer type's min/max, using C's
/// exact literal bounds (note -9223372036854775809.0 and -2147483649.0
/// are kept verbatim; as f64 they round to -2^63 and -2147483649.0
/// respectively, exactly as in C).
pub fn fp_to_int(v: f64, sf: bool, unsigned: bool, rmode: i32) -> u64 {
    if v.is_nan() {
        return 0;
    }
    let rv = match rmode {
        0 => host_nearbyint(v),
        1 => v.ceil(),
        2 => v.floor(),
        4 => v.round(),
        _ => v.trunc(),
    };
    if unsigned {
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
        return rv as u32 as u64;
    }
    if sf {
        if rv >= 9223372036854775808.0 {
            return i64::MAX as u64;
        }
        if rv <= -9223372036854775809.0 {
            return i64::MIN as u64;
        }
        return rv as i64 as u64;
    }
    if rv >= 2147483648.0 {
        return 0x7FFF_FFFF;
    }
    if rv <= -2147483649.0 {
        return 0x8000_0000;
    }
    rv as i32 as u32 as u64
}

/// Outcome of a try_exec_* function, mirroring C control flow:
/// `Handled` = instruction executed (caller does `cpu.pc = next;
/// continue`), `Undef` = C's `goto undef` (unsupported instruction),
/// `NotHandled` = this slice's decode gate does not match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FpOutcome {
    Handled,
    Undef,
    NotHandled,
}

/// Scalar int -> FP value conversion (C lines 1057-1058):
/// unsigned zero-extends from 32 bits when `sf` is clear, signed
/// sign-extends from 32 bits when `sf` is clear; conversion to f64
/// is the plain C cast.
pub fn gp_int_to_fp(iv: u64, sf: bool, unsigned: bool) -> f64 {
    if unsigned {
        if sf {
            iv as f64
        } else {
            iv as u32 as f64
        }
    } else if sf {
        iv as i64 as f64
    } else {
        iv as i32 as f64
    }
}

/// Fixed-point int -> FP element conversion (C lines 665, and 496 with
/// fbits == 0): ldexp((double)iv, -fbits), signed via sext(iv, ebits)
/// first. `iv` is one element, already masked to `ebits` bits (as
/// get_elem guarantees in C). Precondition: 1 <= ebits <= 64; C's
/// call sites only use 32 and 64 (guarded at decode).
pub fn int_to_fp_fixed(iv: u64, ebits: u32, unsigned: bool, fbits: i32) -> f64 {
    debug_assert!((1..=64).contains(&ebits));
    let masked = if ebits >= 64 {
        iv
    } else {
        iv & ((1u64 << ebits) - 1)
    };
    if unsigned {
        ldexp_f64(masked as f64, -fbits)
    } else {
        ldexp_f64(sext(masked, ebits as i32) as f64, -fbits)
    }
}

/// Fixed-point FP -> int element conversion (C lines 676-677):
/// fp_to_int(ldexp(fv, fbits), sf, unsigned, 3), where rmode 3 hits
/// fp_to_int's trunc fallthrough (FCVTZS/FCVTZU).
pub fn fp_to_int_fixed(fv: f64, sf: bool, unsigned: bool, fbits: i32) -> u64 {
    let v = ldexp_f64(fv, fbits);
    fp_to_int(v, sf, unsigned, 3)
}

/// Scalar FP <-> int conversions (C lines 1050-1070): SCVTF/UCVTF and
/// FCVTNS/NU/PS/PU/MS/MU/ZS/ZU. Gate: ((insn >> 24) & 0x7F) == 0x1E and
/// bits 15-10 == 0. Does not advance pc (see FpOutcome).
pub fn try_exec_scalar_fp_int_conversion(cpu: &mut Cpu, insn: u32) -> FpOutcome {
    if (insn >> 24) & 0x7F != 0x1E {
        return FpOutcome::NotHandled;
    }
    if (insn >> 10) & 63 != 0 {
        return FpOutcome::NotHandled;
    }
    let typ = (insn >> 22) & 3;
    let sf = ((insn >> 31) & 1) != 0;
    let rn = (insn >> 5) & 31;
    let rd = insn & 31;
    let code = (insn >> 16) & 63;

    if code == 34 || code == 35 {
        // SCVTF (34) / UCVTF (35), GP -> FP scalar.
        if typ > 1 {
            return FpOutcome::Undef;
        }
        let unsigned = code == 35;
        let iv = get_reg(cpu, rn, sf, false);
        let v = gp_int_to_fp(iv, sf, unsigned);
        if typ == 0 {
            sv_s(cpu, rd as usize, v as f32);
        } else {
            sv_d(cpu, rd as usize, v);
        }
        return FpOutcome::Handled;
    }

    if code >= 32 && (code & 7) <= 1 {
        // FCVT*N/P/M/Z S/U: FP scalar -> GP, rmode from the code.
        if typ > 1 {
            return FpOutcome::Undef;
        }
        let v = if typ == 0 {
            gv_s(cpu, rn as usize) as f64
        } else {
            gv_d(cpu, rn as usize)
        };
        let rmode = (((code - 32) >> 3) & 3) as i32;
        let unsigned = (code & 1) != 0;
        let res = fp_to_int(v, sf, unsigned, rmode);
        set_reg(cpu, rd, sf, false, res);
        return FpOutcome::Handled;
    }

    FpOutcome::Undef
}

/// Scalar FP data-processing 1-source (C lines 1118-1145): FMOV
/// (register), FABS, FNEG, FSQRT, FCVT between precisions, and the
/// FRINT family. Gate: ((insn >> 24) & 0x7F) == 0x1E and bits 15-10 in
/// {16, 48}. Everything is computed in f64 and narrowed back to f32
/// for single precision, as in C. Does not advance pc (see FpOutcome).
pub fn try_exec_scalar_fp_dp1(cpu: &mut Cpu, insn: u32) -> FpOutcome {
    if (insn >> 24) & 0x7F != 0x1E {
        return FpOutcome::NotHandled;
    }
    let b1510 = (insn >> 10) & 63;
    if b1510 != 16 && b1510 != 48 {
        return FpOutcome::NotHandled;
    }
    let typ = (insn >> 22) & 3;
    if typ > 1 {
        return FpOutcome::Undef;
    }
    let rn = ((insn >> 5) & 31) as usize;
    let rd = (insn & 31) as usize;
    let a: f64 = if typ == 0 {
        gv_s(cpu, rn) as f64
    } else {
        gv_d(cpu, rn)
    };

    let b2016 = (insn >> 16) & 31;
    let key = (b2016 << 6) | b1510;

    let r: f64 = if (4..=7).contains(&b2016) {
        // FRINT family (C lines 1124-1134): rmode5 in 4..=7 selects the
        // rounding; b1510 (16 vs 48) the P/Z/I-style variant. b2016 == 7
        // (FRINTI/FRINTX) is nearbyint for either b1510, as in C.
        match (b2016, b1510) {
            (4, 16) => host_nearbyint(a),
            (4, 48) => a.ceil(),
            (5, 16) => a.floor(),
            (5, 48) => a.trunc(),
            (6, 16) => a.round(),
            (7, _) => host_nearbyint(a),
            _ => return FpOutcome::Undef,
        }
    } else if key == 16 {
        a // FMOV (register)
    } else if key == 48 {
        a.abs() // FABS
    } else if key == 80 {
        -a // FNEG
    } else if key == 112 {
        a.sqrt() // FSQRT
    } else if key == 144 {
        // FCVT to single precision (source must be double).
        if typ != 1 {
            return FpOutcome::Undef;
        }
        sv_s(cpu, rd, a as f32);
        return FpOutcome::Handled;
    } else if key == 176 {
        // FCVT to double precision (source must be single).
        if typ != 0 {
            return FpOutcome::Undef;
        }
        sv_d(cpu, rd, a);
        return FpOutcome::Handled;
    } else {
        return FpOutcome::Undef;
    };

    if typ == 0 {
        sv_s(cpu, rd, r as f32);
    } else {
        sv_d(cpu, rd, r);
    }
    FpOutcome::Handled
}
