// Slice 27 -- ASIMD modified-immediate MOVI/MVNI and FMOV (vector, immediate).
//
// Ported from Amdora tl (C):
// - `src/interp.c:683-715`: the ASIMD modified-immediate block
//   (MOVI/MVNI byte, halfword, single and doubleword forms, plus the
//   FMOV vector-immediate addition for `cmode == 15`).
// - `src/interp.c:29-40`: `get_v128`/`set_v128`/`get_elem`/`set_elem`
//   (lane 0 is the low bits), reimplemented locally below.
// - `src/tl.h:61`: `Cpu`, mirrored locally below. The C
//   `_Thread_local Cpu cpu` (`src/interp.c:4`) is not referenced here;
//   the core takes `&mut Cpu` (as in slices 18/28) until merge.
// - `src/interp.c:1154-1156`: `undef:` (report and return 126 from
//   `run_interp`; `pc` is not advanced, no register is written).
//
// Encoding map (all bit numbers are of the 32-bit instruction):
//   guard:   bits 28-24 == 0x0F, bits 23-19 == 0, bit 10 == 1
//            (bit 31 is not tested by the C mask and is ignored here too)
//   Q = bit 30, op = bit 29 (`op == 1` selects the MVNI/FMOV64 rows),
//   cmode = bits 15-12, Rd = bits 4-0.
//   imm8 = abc:defgh, where abc = insn bits 18-16 become imm8 bits 7-5
//   and defgh = insn bits 9-5 become imm8 bits 4-0 (`interp.c:686`).
//   For FMOV that reads as: bit 7 = sign, bits 6-4 = exponent-table
//   index, bits 3-0 = fraction (the ARM VFPExpandImm split).
//
//   cmode/op/b11 selection, in the C's branch order (`interp.c:688-714`):
//     1110, op=0          MOVI .8b/.16b: imm8 replicated in every byte
//     1110, op=1          MOVI .1d/.2d: imm8 zero-extended per 64-bit lane
//     1111, op=0, b11=0   FMOV FP32 lanes (.2s/.4s)
//     1111, op=1, b11=0   FMOV FP64, always written as .2d (see quirks)
//     1111, op=0, b11=1   FMOV FP16 lanes (.4h/.8h)
//     1111, op=1, b11=1   falls through the FMOV block to MVNI .8b/.16b
//                         (~imm8 replicated in every byte)
//     0000/0010/0100/0110 MOVI/MVNI .4s: imm8 << 0/8/16/24 per 32-bit lane
//     1000/1010           MOVI/MVNI .8h: imm8 << 0/8 per 16-bit lane
//     anything else       `goto undef` (odd cmodes, and cmode = 1100)
//
// TODOs / faithful quirks preserved from the C:
// - Not yet wired into a Rust `run_interp` dispatch loop. Insertion
//   point is the C position: after the shift-by-immediate block
//   (`interp.c:615-682`, disjoint via bits 23-19), before the scalar
//   FMOV block (`interp.c:716`). `Executed` advances `pc` to the
//   caller's `next_pc`; `Undef` must be reported by the caller exactly
//   as `undef:` does (message + return 126), with `pc` left unchanged.
// - FMOV FP64 (`op=1, b11=0`) writes BOTH 64-bit lanes even when
//   `Q=0` (`.1d`): the C unconditionally ORs `bits << 64`
//   (`interp.c:697`). Preserved; do not "fix" to zero the top lane.
// - The FMOV block's own `bit 10` test (`interp.c:691`) is redundant
//   given the guard already requires bit 10 == 1; it is kept in the
//   code so the branch structure (and the `op=1, b11=1` fall-through
//   to the MVNI-byte arm below it) stays visibly identical to C.
// - `f32_to_f16` below is the C's truncating float->half encoding
//   (`interp.c:700-702`), not a general IEEE round-to-nearest
//   conversion: it drops the low 13 f32 mantissa bits and has no
//   subnormal/inf/NaN handling. That is exact for every value this
//   block can produce (4-bit fraction, unbiased exponent -3..=4),
//   which is the only input the C ever feeds it.
// - `ldexp` is called through the `extern "C"` declaration below,
//   exactly as C calls it (`interp.c:694`); the values involved are
//   exact binary fractions, so a later pure-Rust scaling would be
//   bit-identical, but that rewrite is deliberately not made here.
// - Deduplicate the local `Cpu`, `get_v128`/`set_v128` and lane
//   helpers with the other rust-port slices when they are merged
//   into one binary.

use std::ffi::c_int;

/// CPU state, layout-identical to `Cpu` in `src/tl.h:61`.
/// Field names/order follow the C struct; `v[r]` is `[lo, hi]`.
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
    /// `get_v128` (interp.c:30): vector register `r` (masked to 5 bits)
    /// as a `u128`, lane 0 in the low bits.
    pub fn get_v128(&self, r: u32) -> u128 {
        let w = self.v[(r & 31) as usize];
        ((w[1] as u128) << 64) | (w[0] as u128)
    }

    /// `set_v128` (interp.c:31): replace all 128 bits of vector register `r`.
    pub fn set_v128(&mut self, r: u32, val: u128) {
        self.v[(r & 31) as usize] = [val as u64, (val >> 64) as u64];
    }
}

extern "C" {
    /// `ldexp` from libm (<math.h>), as called at `interp.c:694`.
    fn ldexp(x: f64, exp: c_int) -> f64;
}

/// Lane mask for `esz`-byte lanes, as in `get_elem`/`set_elem`
/// (`interp.c:33,37`); also the `lmask` of the shifted forms
/// (`interp.c:711`), whose lane sizes are only 2 and 4 here.
fn lane_mask(esz: u32) -> u64 {
    if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    }
}

/// Read lane `idx` of `esz` bytes from a 128-bit register value.
/// Mirrors `get_elem` (`src/interp.c:32-35`); lane 0 is the low bits.
pub fn get_elem(v: u128, idx: u32, esz: u32) -> u64 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return 0;
    }
    ((v >> sh) as u64) & lane_mask(esz)
}

/// Write `val` (masked to `esz` bytes) into lane `idx` of `v`.
/// Mirrors `set_elem` (`src/interp.c:36-40`). The C shift is undefined
/// for `sh >= 128`; such lanes never occur here (every replicate loop
/// is bounded by `total`), and the value is kept as-is.
pub fn set_elem(v: u128, idx: u32, esz: u32, val: u64) -> u128 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return v;
    }
    let mask = (lane_mask(esz) as u128) << sh;
    (v & !mask) | (((val & lane_mask(esz)) as u128) << sh)
}

/// Replicate one byte into each of the low `total` bytes (`total` is
/// 8 or 16); bytes at and above `total` stay zero, as in the C where
/// the result starts at 0 and only `total` bytes are filled.
fn replicate_byte(byte: u8, total: u32) -> u128 {
    let mut r: u128 = 0;
    for i in 0..total {
        r |= (byte as u128) << (i * 8);
    }
    r
}

/// Replicate lane value `lv` into each of the `total / lane_bytes`
/// lanes of that size, via `set_elem` exactly as the C loops do.
fn replicate_lane(lv: u64, lane_bytes: u32, total: u32) -> u128 {
    let mut r: u128 = 0;
    for i in 0..total / lane_bytes {
        r = set_elem(r, i, lane_bytes, lv);
    }
    r
}

/// `imm8` extraction (`interp.c:686`): `abc` from insn bits 18-16 as
/// the high three bits, `defgh` from insn bits 9-5 as the low five.
pub fn modified_immediate_imm8(insn: u32) -> u8 {
    ((((insn >> 16) & 7) << 5) | ((insn >> 5) & 31)) as u8
}

/// Outer predicate of the C block (`interp.c:683`): bits 28-24 are
/// `01111`, bits 23-19 are zero, and bit 10 is set. Bit 31 is not
/// tested by the C mask and is therefore ignored here too.
pub fn matches_modified_immediate(insn: u32) -> bool {
    ((insn >> 24) & 0x1F) == 0x0F && ((insn >> 19) & 0x1F) == 0 && ((insn >> 10) & 1) == 1
}

/// Exponent table of the FMOV vector-immediate expansion
/// (`interp.c:693`), indexed by imm8 bits 6-4.
const FMOV_ETAB: [i32; 8] = [1, 2, 3, 4, -3, -2, -1, 0];

/// Expand an FMOV imm8 to its f64 value (`interp.c:694-695`):
/// `ldexp(1.0 + (imm8 & 15) / 16.0, Etab[(imm8 >> 4) & 7])`, negated
/// when imm8 bit 7 (the sign, insn bit 18) is set.
pub fn fmov_immediate_value(imm8: u8) -> f64 {
    let eidx = ((imm8 >> 4) & 7) as usize;
    // SAFETY: ldexp is a pure libm function of its two scalar args.
    let mut v = unsafe { ldexp(1.0 + ((imm8 & 15) as f64) / 16.0, FMOV_ETAB[eidx] as c_int) };
    if ((imm8 >> 7) & 1) != 0 {
        v = -v;
    }
    v
}

/// Float->half encoding exactly as the C performs it for the FP16
/// FMOV form (`interp.c:700-702`): take the f32 bits of `f`, keep the
/// sign at bit 16 -> half bit 15, rebias the exponent by -127 + 15,
/// and truncate the mantissa to its top 10 bits (`>> 13`). The cast
/// to `u16` truncates the assembled word, as in C.
///
/// This is deliberately NOT IEEE round-to-nearest f32->f16 (no
/// rounding of the dropped bits, no subnormal/overflow handling);
/// see the header notes. It is exact for every FMOV-immediate value.
pub fn f32_to_f16(f: f32) -> u16 {
    let fb = f.to_bits();
    let sign = (fb >> 16) & 0x8000;
    let e = ((fb >> 23) & 0xff) as i32 - 127 + 15;
    let frac = (fb >> 13) & 0x3ff;
    (sign | ((e as u32) << 10) | frac) as u16
}

/// Pure core: the 128-bit result of one modified-immediate
/// instruction, with branches in the C's exact order
/// (`interp.c:688-714`).
///
/// Returns `None` both when the outer predicate does not match
/// (another block may claim the instruction) and where the C goes
/// to `undef` (an unlisted `cmode`); use
/// [`step_modified_immediate`] when the distinction matters. `Q`
/// selects 16 vs 8 total bytes, except for FP64 FMOV which always
/// fills both 64-bit lanes (see header quirks).
pub fn exec_modified_immediate(insn: u32) -> Option<u128> {
    if !matches_modified_immediate(insn) {
        return None;
    }
    let q = ((insn >> 30) & 1) != 0;
    let op = ((insn >> 29) & 1) != 0;
    let cmode = ((insn >> 12) & 0xF) as u8;
    let imm8 = modified_immediate_imm8(insn);
    let total: u32 = if q { 16 } else { 8 };

    // cmode == 1110, op == 0: MOVI .8b/.16b, byte replicated.
    if cmode == 14 && !op {
        return Some(replicate_byte(imm8, total));
    }
    // cmode == 1110, op == 1: MOVI .1d/.2d, imm8 zero-extended into
    // each 64-bit lane present (Q selects the high lane too).
    if cmode == 14 && op {
        let lane = imm8 as u128;
        return Some(if q { lane | (lane << 64) } else { lane });
    }
    // cmode == 1111 with bit 10 set: FMOV (vector, immediate). The
    // bit-10 test is redundant under the guard but kept as in C;
    // op == 1 with b11 == 1 matches no arm here and falls through
    // to the MVNI-byte arm below, exactly as in C.
    if cmode == 15 && ((insn >> 10) & 1) != 0 {
        let v = fmov_immediate_value(imm8);
        let b11 = ((insn >> 11) & 1) != 0;
        if op && !b11 {
            // FP64 (.2d): both lanes unconditionally, even for Q=0.
            let bits = v.to_bits() as u128;
            return Some(bits | (bits << 64));
        }
        if !op && !b11 {
            // FP32 lanes (.2s/.4s).
            let bits = (v as f32).to_bits() as u64;
            return Some(replicate_lane(bits, 4, total));
        }
        if !op && b11 {
            // FP16 lanes (.4h/.8h) via the C's truncating encoding.
            let hb = f32_to_f16(v as f32) as u64;
            return Some(replicate_lane(hb, 2, total));
        }
    }
    // cmode == 1111, op == 1 (only b11 == 1 reaches here): MVNI
    // .8b/.16b, ~imm8 replicated in every byte.
    if cmode == 15 && op {
        return Some(replicate_byte(!imm8, total));
    }
    // Shifted forms: 32-bit lanes at shifts 0/8/16/24 (cmode
    // 0/2/4/6) and 16-bit lanes at shifts 0/8 (cmode 8/10). MOVI
    // (op == 0) inserts imm8 << shift; MVNI (op == 1) complements
    // within the lane mask. Every other cmode is `goto undef`.
    let (lane_bytes, sh): (u32, u32) = match cmode {
        0 => (4, 0),
        2 => (4, 8),
        4 => (4, 16),
        6 => (4, 24),
        8 => (2, 0),
        10 => (2, 8),
        _ => return None,
    };
    let mut lv = (imm8 as u64) << sh;
    if op {
        lv = !lv & lane_mask(lane_bytes);
    }
    Some(replicate_lane(lv, lane_bytes, total))
}

/// Outcome of [`step_modified_immediate`], mirroring the C control flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    /// Executed; destination written and `cpu.pc` set to the next pc.
    Executed,
    /// Matched the outer predicate but the C goes to `undef`
    /// (unlisted `cmode`); `pc` and all registers are left unchanged,
    /// as in C where `run_interp` returns 126 without advancing.
    Undef,
    /// The outer predicate did not match; nothing was touched.
    NotMatched,
}

/// Interpreter step for this block, operating on `cpu` exactly as
/// `src/interp.c:683-715` does: the result (built from zero) is
/// stored with `set_v128` into Rd (bits 4-0), so with `Q=0` the top
/// half of Vd is cleared, and `cpu.pc` becomes `next_pc`. The
/// instruction reads no source registers, so no snapshot is needed.
pub fn step_modified_immediate(cpu: &mut Cpu, insn: u32, next_pc: u64) -> StepOutcome {
    if !matches_modified_immediate(insn) {
        return StepOutcome::NotMatched;
    }
    let rd = insn & 31;
    match exec_modified_immediate(insn) {
        Some(r) => {
            cpu.set_v128(rd, r);
            cpu.pc = next_pc;
            StepOutcome::Executed
        }
        None => StepOutcome::Undef,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Inverse of the C extractions, for building test encodings:
    /// bits 28-24 = 0x0F, bits 23-19 = 0, cmode at 15-12, b11 at 11,
    /// imm8 abc at 18-16 and defgh at 9-5, bit 10 set (the guard).
    fn encode(q: bool, op: bool, cmode: u32, b11: bool, imm8: u8, rd: u32) -> u32 {
        ((q as u32) << 30)
            | ((op as u32) << 29)
            | (0x0F << 24)
            | (((imm8 >> 5) & 7) as u32) << 16
            | (cmode << 12)
            | ((b11 as u32) << 11)
            | (1 << 10)
            | (((imm8 & 31) as u32) << 5)
            | (rd & 31)
    }

    #[test]
    fn imm8_split_abc_defgh() {
        // 0xAB = abc=101, defgh=01011.
        let insn = encode(false, false, 14, false, 0xAB, 3);
        assert_eq!(modified_immediate_imm8(insn), 0xAB);
        assert_eq!(modified_immediate_imm8(encode(true, true, 15, true, 0x00, 31)), 0x00);
        assert_eq!(modified_immediate_imm8(encode(false, false, 0, false, 0xFF, 0)), 0xFF);
    }

    #[test]
    fn guard_bits_and_bit31_ignored() {
        let base = encode(true, false, 14, false, 0xAB, 0);
        assert!(matches_modified_immediate(base));
        // Bit 31 is outside the C mask (bits 28-24 only): ignored.
        assert!(matches_modified_immediate(base | (1 << 31)));
        // Bit 10 clear, or bits 23-19 nonzero, or bits 28-24 != 0x0F: no match.
        assert!(!matches_modified_immediate(base & !(1 << 10)));
        assert!(!matches_modified_immediate(base | (1 << 19)));
        assert!(!matches_modified_immediate((base & !(0x1F << 24)) | (0x0E << 24)));
    }

    #[test]
    fn movi_bytes_replicates_and_zeroes_top_when_q0() {
        let q1 = exec_modified_immediate(encode(true, false, 14, false, 0xAB, 0)).unwrap();
        assert_eq!(q1 as u64, 0xABAB_ABAB_ABAB_ABAB);
        assert_eq!((q1 >> 64) as u64, 0xABAB_ABAB_ABAB_ABAB);
        let q0 = exec_modified_immediate(encode(false, false, 14, false, 0xAB, 0)).unwrap();
        assert_eq!(q0 as u64, 0xABAB_ABAB_ABAB_ABAB);
        assert_eq!((q0 >> 64) as u64, 0);
    }

    #[test]
    fn movi_doubleword_zero_extends_per_lane() {
        // cmode=1110, op=1: imm8 per 64-bit lane, NOT a byte splat.
        let q1 = exec_modified_immediate(encode(true, true, 14, false, 0x5A, 0)).unwrap();
        assert_eq!(q1 as u64, 0x5A);
        assert_eq!((q1 >> 64) as u64, 0x5A);
        let q0 = exec_modified_immediate(encode(false, true, 14, false, 0x5A, 0)).unwrap();
        assert_eq!(q0, 0x5A);
    }

    #[test]
    fn shifted_movi_and_mvni_lanes() {
        // MOVI .4s, imm8<<24 per 32-bit lane (cmode=0110).
        let v = exec_modified_immediate(encode(true, false, 6, false, 0x12, 0)).unwrap();
        assert_eq!(v as u64, 0x1200_0000_1200_0000);
        assert_eq!((v >> 64) as u64, 0x1200_0000_1200_0000);
        // MVNI .4s with imm8=0xFF at <<0 (cmode=0000, op=1): ~0xFF in-lane.
        let v = exec_modified_immediate(encode(false, true, 0, false, 0xFF, 0)).unwrap();
        assert_eq!(v as u64, 0xFFFF_FF00_FFFF_FF00);
        assert_eq!((v >> 64) as u64, 0);
        // MVNI .8h, imm8=0x00 at <<8 (cmode=1010, op=1): ~0 within 16 bits.
        let v = exec_modified_immediate(encode(false, true, 10, false, 0x00, 0)).unwrap();
        assert_eq!(v as u64, 0xFFFF_FFFF_FFFF_FFFF);
        // MOVI .8h, imm8<<8 (cmode=1010, op=0), Q=0.
        let v = exec_modified_immediate(encode(false, false, 10, false, 0xAB, 0)).unwrap();
        assert_eq!(v as u64, 0xAB00_AB00_AB00_AB00);
        assert_eq!((v >> 64) as u64, 0);
    }

    #[test]
    fn mvni_bytes_via_cmode15_op_b11_fallthrough() {
        // cmode=1111, op=1, b11=1 must NOT decode as FMOV FP64; the C
        // falls through to the MVNI byte arm: ~0x0F = 0xF0 per byte.
        let v = exec_modified_immediate(encode(true, true, 15, true, 0x0F, 0)).unwrap();
        assert_eq!(v as u64, 0xF0F0_F0F0_F0F0_F0F0);
        assert_eq!((v >> 64) as u64, 0xF0F0_F0F0_F0F0_F0F0);
        let v = exec_modified_immediate(encode(false, true, 15, true, 0x0F, 0)).unwrap();
        assert_eq!((v >> 64) as u64, 0);
    }

    #[test]
    fn fmov_immediate_expansion() {
        // Etab = [1,2,3,4,-3,-2,-1,0] over imm8 bits 6-4; frac = bits 3-0.
        assert_eq!(fmov_immediate_value(0x00), 2.0); // 1.0 * 2^1
        assert_eq!(fmov_immediate_value(0x10), 4.0); // 1.0 * 2^2
        assert_eq!(fmov_immediate_value(0x30), 16.0); // 1.0 * 2^4
        assert_eq!(fmov_immediate_value(0x40), 0.125); // 1.0 * 2^-3
        assert_eq!(fmov_immediate_value(0x70), 1.0); // 1.0 * 2^0
        assert_eq!(fmov_immediate_value(0x7F), 1.9375); // (1 + 15/16) * 2^0
        assert_eq!(fmov_immediate_value(0x44), 0.15625); // 1.25 * 2^-3
        assert_eq!(fmov_immediate_value(0xF0), -1.0); // sign bit 7 set
    }

    #[test]
    fn fmov32_lanes() {
        // imm8=0x70: sign 0, idx 7 -> 2^0, frac 0 -> 1.0f32 = 0x3F80_0000.
        let v = exec_modified_immediate(encode(true, false, 15, false, 0x70, 0)).unwrap();
        assert_eq!(v as u64, 0x3F80_0000_3F80_0000);
        assert_eq!((v >> 64) as u64, 0x3F80_0000_3F80_0000);
        // imm8=0xF0: sign set -> -1.0f32.
        let v = exec_modified_immediate(encode(false, false, 15, false, 0xF0, 0)).unwrap();
        assert_eq!(v as u64, 0xBF80_0000_BF80_0000);
        assert_eq!((v >> 64) as u64, 0);
    }

    #[test]
    fn fmov64_fills_both_lanes_even_when_q0() {
        // imm8=0x70 -> 1.0f64 = 0x3FF0_0000_0000_0000 in BOTH lanes;
        // the C ignores Q here (quirk pinned deliberately).
        let v = exec_modified_immediate(encode(false, true, 15, false, 0x70, 0)).unwrap();
        assert_eq!(v as u64, 0x3FF0_0000_0000_0000);
        assert_eq!((v >> 64) as u64, 0x3FF0_0000_0000_0000);
    }

    #[test]
    fn fmov16_lanes() {
        // 1.0 in half = 0x3C00, replicated over .8h.
        let v = exec_modified_immediate(encode(true, false, 15, true, 0x70, 0)).unwrap();
        assert_eq!(v as u64, 0x3C00_3C00_3C00_3C00);
        assert_eq!((v >> 64) as u64, 0x3C00_3C00_3C00_3C00);
        // imm8=0x44: idx 4 -> 2^-3, frac 4 -> 1.25 * 0.125 = 0.15625;
        // half: exp 12, frac 256 -> 0x3100.
        let v = exec_modified_immediate(encode(false, false, 15, true, 0x44, 0)).unwrap();
        assert_eq!(v as u64, 0x3100_3100_3100_3100);
        assert_eq!((v >> 64) as u64, 0);
        // Negative: imm8=0xF0 -> -1.0 half = 0xBC00.
        let v = exec_modified_immediate(encode(false, false, 15, true, 0xF0, 0)).unwrap();
        assert_eq!(v as u64, 0xBC00_BC00_BC00_BC00);
    }

    #[test]
    fn f32_to_f16_is_the_c_truncating_encoding() {
        assert_eq!(f32_to_f16(1.0), 0x3C00);
        assert_eq!(f32_to_f16(-2.0), 0xC000);
        assert_eq!(f32_to_f16(0.15625), 0x3100);
        // 1 + 2^-11 sets only f32 mantissa bit 12 -- inside the low
        // 13 bits the C drops, so the result is still exactly 1.0's
        // half encoding (a rounding converter would give 0x3C01).
        assert_eq!(f32_to_f16(f32::from_bits(0x3F80_1000)), 0x3C00);
    }

    #[test]
    fn unlisted_cmode_is_undef_and_touches_nothing() {
        for &cmode in [1u32, 3, 5, 7, 9, 11, 12, 13].iter() {
            let insn = encode(true, false, cmode, false, 0xAB, 5);
            assert!(matches_modified_immediate(insn));
            assert_eq!(exec_modified_immediate(insn), None);
            let mut cpu = Cpu::default();
            cpu.v[5] = [0xDEAD_DEAD_DEAD_DEAD, 0xBEEF_BEEF_BEEF_BEEF];
            cpu.pc = 0x1000;
            assert_eq!(step_modified_immediate(&mut cpu, insn, 0x1004), StepOutcome::Undef);
            assert_eq!(cpu.v[5], [0xDEAD_DEAD_DEAD_DEAD, 0xBEEF_BEEF_BEEF_BEEF]);
            assert_eq!(cpu.pc, 0x1000);
        }
    }

    #[test]
    fn step_executes_writes_rd_and_advances_pc() {
        let mut cpu = Cpu::default();
        cpu.v[3] = [u64::MAX, u64::MAX];
        cpu.pc = 0x2000;
        let insn = encode(false, false, 14, false, 0xAB, 3);
        assert_eq!(step_modified_immediate(&mut cpu, insn, 0x2004), StepOutcome::Executed);
        // Q=0: low half splatted, top half cleared (result built from 0).
        assert_eq!(cpu.v[3], [0xABAB_ABAB_ABAB_ABAB, 0]);
        assert_eq!(cpu.pc, 0x2004);
        assert_eq!(cpu.get_v128(3), 0xABAB_ABAB_ABAB_ABAB);
        // Non-matching insn (bit 10 clear): fall through, untouched.
        let insn = encode(false, false, 14, false, 0xAB, 3) & !(1 << 10);
        assert_eq!(step_modified_immediate(&mut cpu, insn, 0x2008), StepOutcome::NotMatched);
        assert_eq!(cpu.v[3], [0xABAB_ABAB_ABAB_ABAB, 0]);
        assert_eq!(cpu.pc, 0x2004);
    }
}
