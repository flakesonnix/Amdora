//! Slice 23 — ASIMD three-same (register) shifts, plus the closely
//! related shift-by-immediate forms named in the brief.
//!
//! C sources ported:
//! - `src/interp.c:361-447` ASIMD three-same dispatch; the shift cases
//!   are `opc == 8/9/10` at lines 419-437 (SSHL/USHL, SQSHL/UQSHL,
//!   SRSHL/URSHL), with `Q/U/size/Rm/opc/Rn/Rd` decoding at line 364.
//! - `src/interp.c:615-659` ASIMD shift-by-immediate: SSHR/USHR and
//!   SRSHR/URSHR (`opc 0/4`, lines 627-639), SHL (`opc 10`), SQSHLU
//!   (`opc 12`) and SQSHL/UQSHL immediate (`opc 14`).
//! - `src/interp.c:29-40` `get_v128`/`set_v128`/`get_elem`/`set_elem`
//!   and `src/tl.h:35` `sext`, reimplemented locally below.
//!
//! Extensions beyond the C (where `interp.c` currently goes to
//! `undef`): SRHADD/URHADD (three-same `opc 2`), SSRA/USRA and
//! SRSRA/URSRA (shift-by-immediate `opc 2/6`), and the narrowing
//! shifts SHRN/RSHRN/SQSHRN/UQSHRN/SQRSHRN/UQRSHRN/SQSHRUN/SQRSHRUN
//! (shift-by-immediate `opc 16..=19`). These follow the ARM
//! pseudocode; remove/gate them if strict C `undef` parity is wanted.
//!
//! TODO / C quirks preserved on purpose (change the isolated lane
//! helper if ARM behaviour is wanted instead):
//! - interp.c:420 derives the register shift amount from the *full*
//!   Rm lane (`sext(bv,bits)`); ARM uses `ShiftSat` on its low byte.
//! - interp.c:431-432 SRSHL/URSHL register has its directions
//!   swapped vs ARM (positive amount: rounding right shift;
//!   negative: left shift). Preserved in `srshl_lane`.
//! - interp.c:426 SQSHL register rounds the negative-amount right
//!   shift; ARM truncates it (rounding belongs to SQRSHL, opc 11,
//!   not implemented here). Preserved in `sqshl_lane`.
//! - interp.c:427 UQSHL register, 64-bit lanes: the clamp compares
//!   against `(__int128)~0u128 == -1`, so every lane saturates to
//!   all-ones. Preserved in `sqshl_lane`.
//! - interp.c:647 SQSHLU immediate, 64-bit lanes: the same cast makes
//!   any non-negative lane saturate to all-ones. Preserved.
//! - interp.c:633 USHR/SRSHR immediate discards the result when
//!   `s >= 64`. Preserved in `sshr_imm_lane` (core ops only; the
//!   SSRA extension below uses the wide ARM result at `s == 64`).
//! - UB left shifts in the C (`__int128` by >= 127, overflow) are
//!   given the mathematical saturating result here instead of a wrap.
//! - Saturation never sets FPSR.QC (the C has no FPSR state).
//!   Three-same opc 0,1,4,5,11,14,15, logical opc 3 and FP opc >= 24,
//!   SSHLL opc 20, scalar three-same and shift-imm opc 28/31 are not
//!   claimed here (`NotMatching` below) and belong to their own
//!   slices; the C also ignores `U` for shift-imm opc 10/12, and
//!   that is preserved here (slices 30/35 deliberately split/gate
//!   those U bits per spec — the integrator picks one behaviour).
//! - Duplicates with sibling slices, for the integrator to resolve:
//!   SRSRA opc 6 and narrowing opc 16-19 are also in slice 30 (and
//!   SRSRA in slice 35); SQSHLU/SQSHL imm opc 12/14 are also in
//!   slice 35; SHL opc 10 is also in slice 30. Lane semantics were
//!   cross-checked against slice 30 and agree; only the U-gating
//!   noted above and scalar forms (not here) differ.
//! - ARM reserved encodings the C does not check (e.g. three-same
//!   `size == 3 && Q == 0`) are likewise not checked, following the C.

/// A 128-bit NEON register as two little-endian `u64` words:
/// word 0 holds lanes at the low addresses (lane 0 = low bits),
/// matching `cpu.v[r][0]`, `cpu.v[r][1]` in `tl.h`.
pub type V128 = [u64; 2];

/// Local mirror of the C `Cpu` (`tl.h:61`), as in the sibling
/// slices; replace with the shared definition when integrating.
/// Only `v` and `pc` are touched by this slice.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    /// C `N` flag.
    pub n_flag: bool,
    /// C `Z` flag.
    pub z_flag: bool,
    /// C `C` flag.
    pub c_flag: bool,
    /// C `V` flag.
    pub v_flag: bool,
    pub v: [[u64; 2]; 32],
}

/// Outcome of attempting one of this slice's instructions, in the
/// shape of the sibling NEON slices: `Executed` has written Rd and
/// advanced `pc` by 4; `Undef` is a claimed encoding the C sends to
/// `undef:`; `NotMatching` is not this slice's instruction. In the
/// latter two cases the CPU (including `pc`) is untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeonThreeSameShiftOutcome {
    Executed,
    Undef,
    NotMatching,
}

/// Mask of `bits` low bits (`bits` is 8, 16, 32 or 64 here).
pub fn lane_mask(bits: u32) -> u64 {
    if bits >= 64 {
        u64::MAX
    } else if bits == 0 {
        0
    } else {
        (1u64 << bits) - 1
    }
}

/// `sext` from `tl.h:35`, generalised to the given lane width.
pub fn sext_i64(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        v as i64
    } else if bits == 0 {
        0
    } else {
        let m = 1u64 << (bits - 1);
        (v ^ m).wrapping_sub(m) as i64
    }
}

/// Sign-extend the low `bits` of `v` to `i128` (the C's `__int128`).
pub fn sext_i128(v: u64, bits: u32) -> i128 {
    if bits >= 64 {
        v as i64 as i128
    } else if bits == 0 {
        0
    } else {
        let masked = (v as u128) & ((1u128 << bits) - 1);
        let shift = 128 - bits;
        ((masked << shift) as i128) >> shift
    }
}

fn to_u128(v: &V128) -> u128 {
    ((v[1] as u128) << 64) | v[0] as u128
}

fn from_u128(x: u128) -> V128 {
    [x as u64, (x >> 64) as u64]
}

/// `get_elem` from `interp.c:32-35`: lane `idx` of width `esz` bytes.
pub fn v128_get_elem(v: &V128, idx: usize, esz: usize) -> u64 {
    let shift = idx * esz * 8;
    if shift >= 128 {
        return 0;
    }
    let bits = esz * 8;
    let mask: u128 = if bits >= 64 {
        u128::MAX
    } else {
        (1u128 << bits) - 1
    };
    ((to_u128(v) >> shift) & mask) as u64
}

/// `set_elem` from `interp.c:36-40`: lane `idx` of width `esz` bytes.
pub fn v128_set_elem(v: V128, idx: usize, esz: usize, val: u64) -> V128 {
    let shift = idx * esz * 8;
    if shift >= 128 {
        return v;
    }
    let bits = esz * 8;
    let mask: u128 = if bits >= 64 {
        u128::MAX
    } else {
        (1u128 << bits) - 1
    };
    let x = to_u128(&v);
    let y = (x & !(mask << shift)) | (((val as u128) & mask) << shift);
    from_u128(y)
}

/// Clamp `x` to the signed range of a `bits`-wide lane, returned as
/// the lane's bit pattern (interp.c:428, 654-656).
pub fn clamp_to_signed_lane(x: i128, bits: u32) -> u64 {
    if bits == 0 {
        return 0;
    }
    let mx: i128 = if bits >= 64 {
        i64::MAX as i128
    } else {
        (1i128 << (bits - 1)) - 1
    };
    let mn: i128 = -mx - 1;
    let y = if x > mx {
        mx
    } else if x < mn {
        mn
    } else {
        x
    };
    (y as u64) & lane_mask(bits)
}

/// Clamp `x` to the unsigned range of a `bits`-wide lane.
pub fn clamp_to_unsigned_lane(x: i128, bits: u32) -> u64 {
    if bits == 0 {
        return 0;
    }
    if x < 0 {
        return 0;
    }
    let mx: u128 = if bits >= 64 {
        u128::MAX
    } else {
        (1u128 << bits) - 1
    };
    let xu = x as u128;
    if xu > mx {
        mx as u64
    } else {
        xu as u64
    }
}

/// `sv << amt` in `__int128`, saturating instead of wrapping/UB when
/// the true result does not fit (only the sign is needed downstream,
/// where the value is clamped to lane width).
fn shl_i128_saturating(sv: i128, amt: u32) -> i128 {
    if sv == 0 {
        return 0;
    }
    if amt >= 127 {
        return if sv > 0 { i128::MAX } else { i128::MIN };
    }
    match sv.checked_mul(1i128 << amt) {
        Some(v) => v,
        None => {
            if sv > 0 {
                i128::MAX
            } else {
                i128::MIN
            }
        }
    }
}

/// Register shift amount: interp.c:420 takes the *entire* Rm lane,
/// sign-extended from the lane width. (ARM instead uses
/// `ShiftSat(SInt(Rm_lane[7:0]), esize)`; see the top TODO. This
/// helper is the single place to change if that is ever wanted.)
fn rm_shift_amount(bv: u64, bits: u32) -> i64 {
    sext_i64(bv, bits)
}

// ---------------------------------------------------------------------
// Per-lane three-same (register) shift operations, interp.c:419-437.
// `av` is the Rn lane, `bv` the Rm lane; returns are masked to `bits`.
// ---------------------------------------------------------------------

/// SSHL/USHL (three-same opc 8), interp.c:433-437.
pub fn sshl_lane(av: u64, bv: u64, bits: u32, unsigned: bool) -> u64 {
    let mask = lane_mask(bits);
    let av = av & mask;
    let amt = rm_shift_amount(bv, bits);
    if amt >= 0 {
        if amt >= bits as i64 {
            return 0;
        }
        let s = amt as u32;
        if unsigned {
            (av << s) & mask
        } else {
            (((sext_i128(av, bits) << s) as u128) as u64) & mask
        }
    } else {
        let s_mag = (-(amt as i128)) as u128;
        if s_mag >= bits as u128 {
            if !unsigned && sext_i128(av, bits) < 0 {
                mask
            } else {
                0
            }
        } else {
            let s = s_mag as u32;
            if unsigned {
                (av >> s) & mask
            } else {
                ((sext_i128(av, bits) >> s) as u64) & mask
            }
        }
    }
}

/// SQSHL/UQSHL register (three-same opc 9), interp.c:421-428.
pub fn sqshl_lane(av: u64, bv: u64, bits: u32, unsigned: bool) -> u64 {
    let mask = lane_mask(bits);
    let av = av & mask;
    let amt = rm_shift_amount(bv, bits);
    let sv: i128 = if unsigned {
        av as i128
    } else {
        sext_i128(av, bits)
    };
    let rv: i128 = if amt >= 0 {
        if amt >= 127 {
            shl_i128_saturating(sv, 127)
        } else {
            shl_i128_saturating(sv, amt as u32)
        }
    } else {
        // interp.c:426 — the C rounds this right shift (ARM truncates
        // SQSHL here and reserves rounding for SQRSHL); preserved.
        let s_mag = (-(amt as i128)) as u128;
        if s_mag >= 127 {
            if sv < 0 {
                -1
            } else {
                0
            }
        } else {
            let s = s_mag as u32;
            let rr = sv + (1i128 << (s - 1));
            if unsigned {
                ((rr as u128) >> s) as i128
            } else {
                rr >> s
            }
        }
    };
    if unsigned {
        // interp.c:427 C quirk: for 64-bit lanes the clamp compares
        // `rv > (__int128)mx` with mx == ~0u128, i.e. against -1, so
        // a non-negative rv always "saturates" to all-ones.
        if bits >= 64 {
            u64::MAX
        } else {
            clamp_to_unsigned_lane(rv, bits)
        }
    } else {
        clamp_to_signed_lane(rv, bits)
    }
}

/// SRSHL/URSHL register (three-same opc 10), interp.c:429-432.
/// NOTE: as in the C, a positive amount rounds *right* and a negative
/// amount shifts *left* — the opposite of the ARM meanings.
pub fn srshl_lane(av: u64, bv: u64, bits: u32, unsigned: bool) -> u64 {
    let mask = lane_mask(bits);
    let av = av & mask;
    let amt = rm_shift_amount(bv, bits);
    if amt >= 0 {
        if amt == 0 {
            return av;
        }
        if unsigned {
            // interp.c:431: shift is capped at 63, then discarded to
            // 0 when s >= 64.
            if amt >= 64 {
                return 0;
            }
            let s = amt as u32;
            let add = 1u64 << (s - 1).min(63);
            (av.wrapping_add(add) >> s) & mask
        } else {
            let sv = sext_i128(av, bits);
            if amt >= 127 {
                return if sv < 0 { mask } else { 0 };
            }
            let s = amt as u32;
            let v = sv + (1i128 << (s - 1));
            ((v >> s) as u64) & mask
        }
    } else {
        let s_mag = (-(amt as i128)) as u128;
        if s_mag >= bits as u128 {
            return if !unsigned && sext_i128(av, bits) < 0 {
                mask
            } else {
                0
            };
        }
        let s = s_mag as u32;
        if unsigned {
            (av << s) & mask
        } else {
            (((sext_i128(av, bits) << s) as u128) as u64) & mask
        }
    }
}

/// SRHADD/URHADD (three-same opc 2): `(a + b + 1) >> 1`, arithmetic
/// for the signed form. Extension — interp.c goes to `undef` here.
pub fn srhadd_lane(av: u64, bv: u64, bits: u32, unsigned: bool) -> u64 {
    let mask = lane_mask(bits);
    let a = av & mask;
    let b = bv & mask;
    if unsigned {
        ((((a as u128) + (b as u128) + 1) >> 1) as u64) & mask
    } else {
        (((sext_i128(a, bits) + sext_i128(b, bits) + 1) >> 1) as u64) & mask
    }
}

// ---------------------------------------------------------------------
// Per-lane shift-by-immediate operations, interp.c:615-659.
// `shift` for the right shifts is in `1..=bits`; for the left shifts
// in `0..bits`. Results are masked to `bits`.
// ---------------------------------------------------------------------

/// SSHR/USHR (shift-imm opc 0) and SRSHR/URSHR (opc 4), interp.c:627-639.
pub fn sshr_imm_lane(av: u64, bits: u32, unsigned: bool, rounding: bool, shift: u32) -> u64 {
    let mask = lane_mask(bits);
    let av = av & mask;
    if shift == 0 {
        return av;
    }
    if unsigned {
        // interp.c:633: the C forces 0 when s >= 64 (s == 64 only for
        // 64-bit lanes); preserved for these core ops.
        if shift >= 64 {
            return 0;
        }
        let mut v = av as u128;
        if rounding {
            v += 1u128 << (shift - 1);
        }
        ((v >> shift) as u64) & mask
    } else {
        let sv = sext_i128(av, bits);
        if shift >= 127 {
            return if sv < 0 { mask } else { 0 };
        }
        let mut v = sv;
        if rounding {
            v += 1i128 << (shift - 1);
        }
        ((v >> shift) as u64) & mask
    }
}

/// SQSHL/UQSHL immediate (shift-imm opc 14), interp.c:648-658.
pub fn sqshl_imm_lane(av: u64, bits: u32, unsigned: bool, shift: u32) -> u64 {
    let mask = lane_mask(bits);
    let av = av & mask;
    if unsigned {
        let v = (av as u128) << shift;
        let mx: u128 = if bits >= 64 {
            u128::MAX
        } else {
            (1u128 << bits) - 1
        };
        if v > mx {
            mx as u64
        } else {
            v as u64
        }
    } else {
        clamp_to_signed_lane(sext_i128(av, bits) << shift, bits)
    }
}

/// SQSHLU immediate (shift-imm opc 12), interp.c:644-647. The C
/// ignores `U` and always treats the lane as signed-in /
/// unsigned-out; preserved, including its 64-bit cast quirk.
pub fn sqshlu_imm_lane(av: u64, bits: u32, shift: u32) -> u64 {
    let mask = lane_mask(bits);
    let av = av & mask;
    let sv = sext_i128(av, bits) << shift;
    if sv < 0 {
        0
    } else if bits >= 64 {
        // interp.c:647 compares against (__int128)~0u128 == -1.
        u64::MAX
    } else {
        clamp_to_unsigned_lane(sv, bits)
    }
}

/// The shifted element of SSRA/USRA (shift-imm opc 2) and
/// SRSRA/URSRA (opc 6), with wide (non-C) semantics at `shift == 64`.
/// Extension — interp.c goes to `undef` for these opcodes.
pub fn ssra_shifted_lane(av: u64, bits: u32, unsigned: bool, rounding: bool, shift: u32) -> u64 {
    let mask = lane_mask(bits);
    let av = av & mask;
    if unsigned {
        let mut v = av as u128;
        if rounding && shift > 0 && shift < 128 {
            v += 1u128 << (shift - 1);
        }
        if shift >= 128 {
            0
        } else {
            ((v >> shift) as u64) & mask
        }
    } else {
        let sv = sext_i128(av, bits);
        if shift >= 127 {
            return if sv < 0 { mask } else { 0 };
        }
        let mut v = sv;
        if rounding && shift > 0 {
            v += 1i128 << (shift - 1);
        }
        ((v >> shift) as u64) & mask
    }
}

/// One narrowing shift lane (shift-imm opc 16..=19): shift `src`
/// (of `src_bits`, signed iff `!src_unsigned`) right by `shift`,
/// optionally rounding, then saturate/truncate to `dest_bits`.
/// Extension — interp.c goes to `undef` for these opcodes.
pub fn narrowing_lane(
    src: u64,
    src_bits: u32,
    dest_bits: u32,
    src_unsigned: bool,
    dest_unsigned: bool,
    saturating: bool,
    rounding: bool,
    shift: u32,
) -> u64 {
    let shifted: i128 = if src_unsigned {
        let mut v = (src & lane_mask(src_bits)) as u128;
        if rounding && shift > 0 && shift < 128 {
            v += 1u128 << (shift - 1);
        }
        if shift >= 128 {
            0
        } else {
            (v >> shift) as i128
        }
    } else {
        let sv = sext_i128(src, src_bits);
        if shift >= 127 {
            if sv < 0 {
                -1
            } else {
                0
            }
        } else {
            let mut v = sv;
            if rounding && shift > 0 {
                v += 1i128 << (shift - 1);
            }
            v >> shift
        }
    };
    if !saturating {
        (shifted as u64) & lane_mask(dest_bits)
    } else if dest_unsigned {
        clamp_to_unsigned_lane(shifted, dest_bits)
    } else {
        clamp_to_signed_lane(shifted, dest_bits)
    }
}

// ---------------------------------------------------------------------
// Three-same (register) decoding and execution, interp.c:361-447.
// ---------------------------------------------------------------------

/// Decoded three-same fields (interp.c:363-364).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreeSameShift {
    pub q: bool,
    pub unsigned: bool,
    pub size: u32,
    pub rm: usize,
    pub opcode: u32,
    pub rn: usize,
    pub rd: usize,
}

impl ThreeSameShift {
    pub fn esz_bytes(&self) -> usize {
        1usize << self.size
    }
    pub fn lane_bits(&self) -> u32 {
        (self.esz_bytes() * 8) as u32
    }
}

/// Matches interp.c:361: bits 28-24 == 0x0E, bit 21 set, bit 10 set
/// (bit 31 is ignored, as in the C).
pub fn decode_three_same_shift(insn: u32) -> Option<ThreeSameShift> {
    if ((insn >> 24) & 0x1F) != 0x0E || ((insn >> 21) & 1) == 0 || ((insn >> 10) & 1) == 0 {
        return None;
    }
    Some(ThreeSameShift {
        q: ((insn >> 30) & 1) != 0,
        unsigned: ((insn >> 29) & 1) != 0,
        size: (insn >> 22) & 3,
        rm: ((insn >> 16) & 31) as usize,
        opcode: (insn >> 11) & 31,
        rn: ((insn >> 5) & 31) as usize,
        rd: (insn & 31) as usize,
    })
}

/// Value-level three-same shift execution (interp.c:407-445 for
/// opc 8/9/10, with `r` seeded from the old destination and the top
/// half cleared when `Q == 0`). Opc 2 (SRHADD) is the extension
/// noted at the top; every other opcode returns `None`, which the
/// register-file entry point reports as `NotMatching`.
pub fn exec_three_same_shift_value(
    q: bool,
    size: u32,
    unsigned: bool,
    opcode: u32,
    a: &V128,
    b: &V128,
    old: &V128,
) -> Option<V128> {
    if size > 3 {
        return None;
    }
    if !matches!(opcode, 2 | 8 | 9 | 10) {
        return None;
    }
    let total: usize = if q { 16 } else { 8 };
    let esz = 1usize << size;
    let n = total / esz;
    let bits = (esz * 8) as u32;
    let mut r = *old;
    for i in 0..n {
        let av = v128_get_elem(a, i, esz);
        let bv = v128_get_elem(b, i, esz);
        let res = match opcode {
            8 => sshl_lane(av, bv, bits, unsigned),
            9 => sqshl_lane(av, bv, bits, unsigned),
            10 => srshl_lane(av, bv, bits, unsigned),
            _ => srhadd_lane(av, bv, bits, unsigned),
        };
        r = v128_set_elem(r, i, esz, res);
    }
    if !q {
        r[1] = 0;
    }
    Some(r)
}

/// Execute a three-same shift instruction against a register file.
/// Claimed opcodes are 2 (extension), 8, 9 and 10; the C has no
/// illegal-parameter case for them, so this never returns `Undef`.
/// Other three-same opcodes are `NotMatching` (sibling slices), with
/// the register file untouched.
pub fn exec_three_same_shift(regs: &mut [[u64; 2]; 32], insn: u32) -> NeonThreeSameShiftOutcome {
    let d = match decode_three_same_shift(insn) {
        Some(d) => d,
        None => return NeonThreeSameShiftOutcome::NotMatching,
    };
    if !matches!(d.opcode, 2 | 8 | 9 | 10) {
        return NeonThreeSameShiftOutcome::NotMatching;
    }
    let a = regs[d.rn];
    let b = regs[d.rm];
    let old = regs[d.rd];
    match exec_three_same_shift_value(d.q, d.size, d.unsigned, d.opcode, &a, &b, &old) {
        Some(r) => {
            regs[d.rd] = r;
            NeonThreeSameShiftOutcome::Executed
        }
        None => NeonThreeSameShiftOutcome::NotMatching,
    }
}

/// `Cpu` entry point: on `Executed`, writes Rd and advances
/// `cpu.pc` by 4 (wrapping, like the C loop's `next = pc + 4`).
pub fn execute_three_same_shift(cpu: &mut Cpu, insn: u32) -> NeonThreeSameShiftOutcome {
    execute_on_cpu(cpu, insn, exec_three_same_shift)
}

// ---------------------------------------------------------------------
// Shift-by-immediate decoding and execution, interp.c:615-682.
// ---------------------------------------------------------------------

/// Decoded shift-by-immediate fields (interp.c:617-618).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShiftByImmediate {
    pub q: bool,
    pub unsigned: bool,
    pub immh: u32,
    pub immb: u32,
    pub opcode: u32,
    pub rn: usize,
    pub rd: usize,
}

impl ShiftByImmediate {
    /// `V = (immh << 3) | immb` (interp.c:619).
    pub fn imm7(&self) -> u32 {
        (self.immh << 3) | self.immb
    }
    /// Element size in bits (interp.c:620); 0 means unallocated.
    pub fn lane_bits(&self) -> u32 {
        if self.immh & 8 != 0 {
            64
        } else if self.immh & 4 != 0 {
            32
        } else if self.immh & 2 != 0 {
            16
        } else if self.immh & 1 != 0 {
            8
        } else {
            0
        }
    }
}

/// Matches interp.c:615: bits 28-24 == 0x0F, immh:immb != 0, bit 10
/// set (the immh:immb check in the C is on bits 23-19).
pub fn decode_shift_by_immediate(insn: u32) -> Option<ShiftByImmediate> {
    if ((insn >> 24) & 0x1F) != 0x0F || ((insn >> 19) & 0x1F) == 0 || ((insn >> 10) & 1) == 0 {
        return None;
    }
    Some(ShiftByImmediate {
        q: ((insn >> 30) & 1) != 0,
        unsigned: ((insn >> 29) & 1) != 0,
        immh: (insn >> 19) & 15,
        immb: (insn >> 16) & 7,
        opcode: (insn >> 11) & 31,
        rn: ((insn >> 5) & 31) as usize,
        rd: (insn & 31) as usize,
    })
}

fn ebits_from_immh(immh: u32) -> u32 {
    if immh & 8 != 0 {
        64
    } else if immh & 4 != 0 {
        32
    } else if immh & 2 != 0 {
        16
    } else if immh & 1 != 0 {
        8
    } else {
        0
    }
}

/// Value-level shift-by-immediate execution. Opc 0/4/10/12/14 are
/// the C cases (interp.c:624-659, result register zeroed before the
/// lanes are filled); opc 2/6 (SSRA family) and 16..=19 (narrowing)
/// are the extensions noted at the top. Anything else is `None`.
pub fn exec_shift_by_immediate_value(
    q: bool,
    unsigned: bool,
    immh: u32,
    immb: u32,
    opcode: u32,
    a: &V128,
    old: &V128,
) -> Option<V128> {
    let ebits = ebits_from_immh(immh);
    if ebits == 0 {
        return None;
    }
    let v = ((immh << 3) | immb) as i32;
    let total: usize = if q { 16 } else { 8 };
    let esz = (ebits / 8) as usize;
    let n = total / esz;
    match opcode {
        10 => {
            // SHL (the C ignores U here; ARM SLI with U=1 is separate).
            let s = v - ebits as i32;
            if s < 0 || s >= ebits as i32 {
                return None;
            }
            let s = s as u32;
            let mut r: V128 = [0, 0];
            for i in 0..n {
                let av = v128_get_elem(a, i, esz);
                r = v128_set_elem(r, i, esz, (av << s) & lane_mask(ebits));
            }
            Some(r)
        }
        0 | 4 => {
            let s = 2 * ebits as i32 - v;
            if s < 1 || s > ebits as i32 {
                return None;
            }
            let s = s as u32;
            let mut r: V128 = [0, 0];
            for i in 0..n {
                let av = v128_get_elem(a, i, esz);
                let res = sshr_imm_lane(av, ebits, unsigned, opcode == 4, s);
                r = v128_set_elem(r, i, esz, res);
            }
            Some(r)
        }
        2 | 6 => {
            // SSRA/USRA (2), SRSRA/URSRA (6): shifted element added
            // (modulo lane width) to the old destination lane.
            let s = 2 * ebits as i32 - v;
            if s < 1 || s > ebits as i32 {
                return None;
            }
            let s = s as u32;
            let mut r: V128 = [0, 0];
            for i in 0..n {
                let av = v128_get_elem(a, i, esz);
                let ov = v128_get_elem(old, i, esz);
                let shifted = ssra_shifted_lane(av, ebits, unsigned, opcode == 6, s);
                r = v128_set_elem(r, i, esz, ov.wrapping_add(shifted));
            }
            Some(r)
        }
        12 => {
            let s = v - ebits as i32;
            if s < 0 || s >= ebits as i32 {
                return None;
            }
            let s = s as u32;
            let mut r: V128 = [0, 0];
            for i in 0..n {
                let av = v128_get_elem(a, i, esz);
                r = v128_set_elem(r, i, esz, sqshlu_imm_lane(av, ebits, s));
            }
            Some(r)
        }
        14 => {
            let s = v - ebits as i32;
            if s < 0 || s >= ebits as i32 {
                return None;
            }
            let s = s as u32;
            let mut r: V128 = [0, 0];
            for i in 0..n {
                let av = v128_get_elem(a, i, esz);
                let res = sqshl_imm_lane(av, ebits, unsigned, s);
                r = v128_set_elem(r, i, esz, res);
            }
            Some(r)
        }
        16..=19 => {
            // Narrowing: immh<3> must be 0. The C's generic ebits is
            // the *destination* width here; source lanes are twice
            // as wide, read from lanes 0..elements of Rn, and written
            // to the half of Rd selected by Q (upper preserved).
            if immh & 8 != 0 {
                return None;
            }
            let dest_bits = ebits;
            let src_bits = 2 * ebits;
            let shift = src_bits as i32 - v;
            if shift < 1 || shift > dest_bits as i32 {
                return None;
            }
            let shift = shift as u32;
            let (src_unsigned, dest_unsigned, saturating, rounding) = match (unsigned, opcode) {
                (false, 16) => (false, false, false, false), // SHRN
                (true, 16) => (false, true, true, false),    // SQSHRUN
                (false, 17) => (false, false, false, true),  // RSHRN
                (true, 17) => (false, true, true, true),     // SQRSHRUN
                (false, 18) => (false, false, true, false),  // SQSHRN
                (true, 18) => (true, true, true, false),     // UQSHRN
                (false, 19) => (false, false, true, true),   // SQRSHRN
                _ => (true, true, true, true),               // UQRSHRN
            };
            let src_esz = (src_bits / 8) as usize;
            let dst_esz = (dest_bits / 8) as usize;
            let elements = 64 / dest_bits as usize;
            let dst_off = if q { elements } else { 0 };
            let mut r: V128 = if q { *old } else { [0, 0] };
            for i in 0..elements {
                let src = v128_get_elem(a, i, src_esz);
                let res = narrowing_lane(
                    src,
                    src_bits,
                    dest_bits,
                    src_unsigned,
                    dest_unsigned,
                    saturating,
                    rounding,
                    shift,
                );
                r = v128_set_elem(r, dst_off + i, dst_esz, res);
            }
            Some(r)
        }
        _ => None,
    }
}

/// Execute a shift-by-immediate instruction against a register file.
/// Claimed opcodes are 0, 2, 4, 6, 10, 12, 14 and 16..=19 (see the
/// duplicate-slice note at the top). A claimed opcode with an
/// out-of-range shift — or `ebits == 0`, the C's `goto undef` at
/// interp.c:621 — is `Undef`; anything else is `NotMatching`.
/// The register file is untouched unless the outcome is `Executed`.
pub fn exec_shift_by_immediate(regs: &mut [[u64; 2]; 32], insn: u32) -> NeonThreeSameShiftOutcome {
    use NeonThreeSameShiftOutcome::{Executed, NotMatching, Undef};
    let d = match decode_shift_by_immediate(insn) {
        Some(d) => d,
        None => return NotMatching,
    };
    // interp.c:619-621: inside the claimed block, ebits == 0 is undef
    // before any opcode dispatch.
    if d.lane_bits() == 0 {
        return Undef;
    }
    if !matches!(d.opcode, 0 | 2 | 4 | 6 | 10 | 12 | 14 | 16..=19) {
        return NotMatching;
    }
    let a = regs[d.rn];
    let old = regs[d.rd];
    match exec_shift_by_immediate_value(d.q, d.unsigned, d.immh, d.immb, d.opcode, &a, &old) {
        Some(r) => {
            regs[d.rd] = r;
            Executed
        }
        None => Undef,
    }
}

/// `Cpu` entry point for shift-by-immediate; see
/// [`execute_three_same_shift`].
pub fn execute_shift_by_immediate(cpu: &mut Cpu, insn: u32) -> NeonThreeSameShiftOutcome {
    execute_on_cpu(cpu, insn, exec_shift_by_immediate)
}

/// Combined entry point for this slice: try the three-same
/// (register) form first, then shift-by-immediate. The encodings
/// are disjoint, so the order does not matter.
pub fn exec_neon_three_same_shift(
    regs: &mut [[u64; 2]; 32],
    insn: u32,
) -> NeonThreeSameShiftOutcome {
    use NeonThreeSameShiftOutcome::NotMatching;
    match exec_three_same_shift(regs, insn) {
        NotMatching => exec_shift_by_immediate(regs, insn),
        outcome => outcome,
    }
}

/// `Cpu` entry point for the whole slice; see
/// [`execute_three_same_shift`].
pub fn execute_neon_three_same_shift(cpu: &mut Cpu, insn: u32) -> NeonThreeSameShiftOutcome {
    execute_on_cpu(cpu, insn, exec_neon_three_same_shift)
}

/// Run a register-file entry point on `cpu.v`, writing back and
/// advancing `pc` by 4 only on `Executed` (so `Undef`/`NotMatching`
/// leave the CPU completely untouched, as the C's `goto undef` and
/// fall-through do).
fn execute_on_cpu(
    cpu: &mut Cpu,
    insn: u32,
    exec: fn(&mut [[u64; 2]; 32], u32) -> NeonThreeSameShiftOutcome,
) -> NeonThreeSameShiftOutcome {
    let mut regs = cpu.v;
    let outcome = exec(&mut regs, insn);
    if outcome == NeonThreeSameShiftOutcome::Executed {
        cpu.v = regs;
        cpu.pc = cpu.pc.wrapping_add(4);
    }
    outcome
}

// ---------------------------------------------------------------------
// C ABI glue. `vregs` points to the 32x128-bit register file as 64
// little-endian u64 words (the `cpu.v` layout in tl.h), so a C
// caller can hand over `&cpu.v[0][0]`. Returns 1 if the instruction
// was handled (and the destination written), 0 otherwise.
// ---------------------------------------------------------------------

fn exec_via_flat(vregs: *mut u64, insn: u32, immediate_only: bool) -> i32 {
    if vregs.is_null() {
        return 0;
    }
    let flat: &mut [u64] = unsafe { std::slice::from_raw_parts_mut(vregs, 64) };
    let mut regs = [[0u64; 2]; 32];
    for i in 0..32 {
        regs[i] = [flat[2 * i], flat[2 * i + 1]];
    }
    let outcome = if immediate_only {
        exec_shift_by_immediate(&mut regs, insn)
    } else {
        exec_neon_three_same_shift(&mut regs, insn)
    };
    if outcome == NeonThreeSameShiftOutcome::Executed {
        for i in 0..32 {
            flat[2 * i] = regs[i][0];
            flat[2 * i + 1] = regs[i][1];
        }
        1
    } else {
        0
    }
}

/// # Safety
/// `vregs` must be null or point to 64 writable `u64`s holding the
/// SIMD register file (see above).
#[no_mangle]
pub unsafe extern "C" fn slice23_exec_three_same_shift(vregs: *mut u64, insn: u32) -> i32 {
    exec_via_flat(vregs, insn, false)
}

/// # Safety
/// `vregs` must be null or point to 64 writable `u64`s holding the
/// SIMD register file (see above).
#[no_mangle]
pub unsafe extern "C" fn slice23_exec_shift_by_immediate(vregs: *mut u64, insn: u32) -> i32 {
    exec_via_flat(vregs, insn, true)
}
