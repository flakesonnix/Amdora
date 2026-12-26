// Slice 35: ASIMD shift-by-immediate leftovers + compare-with-zero forms.
//
// C sources ported (verified line-by-line against the current tree):
//   - src/interp.c:30-40   get_v128 / set_v128 / get_elem / set_elem
//                          (lane helpers, adapted to [u64; 2] limbs)
//   - src/interp.c:407-445 three-same block, CMTST arm only (line 414:
//                          `opc==17`, split on U: CMEQ U=1 / CMTST U=0)
//   - src/interp.c:472-558 two-reg-misc block, f1716==0 compares-with-zero
//                          (lines 532-538)
//   - src/interp.c:615-682 ASIMD shift-by-immediate block: the saturating
//                          arms (lines 640-659) are ported from C; the
//                          spec-14 arms below fill C gaps (see verdicts)
//   - src/tl.h:35          sext
//   - src/tl.h:61          Cpu layout, mirrored locally as `Cpu`
//
// Specs ported:
//   - agents-next/13-simd-tst-fcmp.md:
//       SS2   CMTST (TST vector): `opc==17 && U==0`, incl. the `.1d` guard
//       SS3   FP vector compare vs zero: FCMEQ/FCMGT (U=0) and
//             FCMGE/FCMLE (U=1), `opc4` 12/13, incl. the FP16 trap (SS3.2)
//       SS4   non-goals stay undef / unmatched here (scalar compares,
//             three-same FP compares, FP16, `.1d`)
//   - agents-next/14-simd-more-shifts.md:
//       SS2   SRSRA/URSRA (`opc=6`, U = signed/unsigned), vector + scalar D
//       SS3   SSHLL/USHLL (`opc=20`, U), SSHLL2/USHLL2 (Q selects source
//             half), vector only; scalar-space `opc=20` -> Undef
//       SS4   SLI (`opc=10, U=1`) / SRI (`opc=8, U=1`); the SHL `!U` gate
//             (SS4.2) — SHL itself is owned by slices 23/30, see below
//       SS5   scalar shift-by-immediate gate (bit30=1 separates it from
//             the scalar FP fused class at top byte 0x1F)
//       SS6   decoder summary; SS1.2 shift-range discipline (out-of-range
//             -> Undef); worked examples from SS2/SS4 are in the lane
//             helpers' docs (the SS7 guest vectors test them end-to-end)
//
// Verified against C — findings (gaps implemented per spec, as briefed):
//   - CMTST: C already splits `opc==17` on U (line 414). C lacks the
//     spec-13 SS2.2 `.1d` guard (`size==3 && Q==0` assembles as
//     `<unknown>`); the guard is implemented here — deliberate deviation
//     from C, per spec. CMEQ (U=1) is NotMatched (sibling slice).
//   - FP compare-vs-zero (`opc4` 12/13): no arm in C's f1716==0 block
//     (lines 533-542: only opc4 5/9/8/4/0/1), so C goes `undef`.
//     Implemented per spec 13 SS3.3. Half-precision words never enter:
//     the gate requires f1716 == 0 exactly (spec 13 SS3.2 trap).
//   - Integer compare-vs-zero (`opc4` 8/9, lines 537-538): present in C,
//     ported verbatim. Note these signed forms have no unsigned sibling:
//     U selects GT/GE (opc4=8) and EQ/LE (opc4=9) against signed zero.
//   - SRSRA/URSRA, SRI, SSHLL/USHLL(+2): absent from C's shift block
//     (`else goto undef`, line 680). Implemented per spec 14 §§2-4.
//   - SLI (`opc=10, U=1`): C's SHL arm (line 624) ignores U, so `sli`
//     words silently execute as `shl` today (spec 14 SS1.4). Here
//     `opc=10 && U` is SLI; `opc=10 && !U` returns NotMatched (SHL is
//     slices 23/30's op — the SS4.2 `!U` gate, applied from this side).
//   - Saturating doubling ops SQSHL/UQSHL (`opc=14`) and SQSHLU
//     (`opc=12`): ported from C lines 640-659. One tightening vs C: C
//     ignores U for `opc=12`; here `opc=12 && !U` is Undef (ARM encodes
//     SQSHLU only with U=1). Flagged for the integrator (see TODOs).
//   - Scalar shift space: absent from C (vector gate only, line 615).
//     Gate per spec 14 SS5.1; scalar arms implemented only where the
//     spec says so (`opc` 6, 8/U=1, 10/U=1, all with ebits=64, one lane).
//     Scalar `opc=20` -> Undef (SS3.1). Scalar siblings (SHL/SSHR/.../
//     SQSHL/SCVTF fixed-point D forms) -> NotMatched here; in C they
//     undef (scalar gate absent), and under spec 14 SS5.2 they would
//     enter the widened block and hit `else goto undef` — same stated
//     outcome, routing left to the integrator + follow-up spec (SS8).
//   - `ebits == 0` (`immh==0`, `immb!=0`): Undef, mirroring C line 621.
//     Checked before opcode dispatch, for claimed and sibling opcodes
//     alike, exactly as C's block head does.
//
// Scope boundary: the basic shift-by-immediate ops (SHL, SSHR/USHR,
// SRSHR/URSHR, SCVTF/UCVTF/FCVTZS/FCVTZU fixed-point) belong to slices
// 23/30 and return NotMatched here. The narrowing family (SHRN and
// friends, SQXTN family — spec 12) is likewise NotMatched; its opcodes
// fall through untouched for its own slice.
//
// No extern "C" calls are needed: everything is bit ops over u128/i128
// plus IEEE compares of f32/f64 lanes (no libm). std only, no crates.
//
// TODOs (verify before changing behaviour):
//   - Deduplicate the local Cpu / get_v128 / set_v128 / get_elem /
//     set_elem / sext with slices 23/30 and the other NEON slices once
//     integrated; every slice defines its own copies for now.
//   - Integrator owns dispatch order and the C `undef:` landing pad
//     (diagnostic + exit 126, UNDEF_EXIT_CODE below). On Undef this
//     slice leaves cpu — including pc — completely untouched, as C's
//     `goto undef` jumps before any register write or pc advance.
//   - Integer compare-with-zero `.1d` (size=3, Q=0): spec 13 is silent
//     and C executes it as a single lane (no guard, lines 537-538);
//     preserved as in C. Verify against the ARM encodings whether it
//     should Undef like CMTST/FP-compare `.1d` before tightening.
//   - Vector shift gate bit31 is unchecked, exactly as in C line 615
//     (`(insn>>24)&0x1F` masks bits 28-24 only, so a bit31=1 word with
//     bits 28-24 = 01111 would enter). Preserved; verify on integration.
//     The compare gates below do test bit31==0, per spec 13's verified
//     fixed-bit masks (SS2.1 / SS3.1) — C's wider block predicates do not.
//   - The sibling SRSHR/URSHR arm's `s>=64 ? 0 : ...` shortcut (C line
//     633) is suspect at (ebits, s) = (64, 64) per spec 14 SS2.3; that
//     op is slices 23/30's, not ported here. The SRSRA arm below uses
//     exact u128/i128 shifts and gets that corner right.
//   - Specs were cross-assembled only (Apple clang 17, x86_64 host; no
//     hardware run — spec 13 SS6, spec 14 SS7). Run the SS5/SS7 guest
//     vectors on Apple Silicon or an emulator before merge; the
//     SLI/SRI preserved-field vectors in particular pin the formula.

/// Exit code the C `undef:` pad returns from run_interp().
pub const UNDEF_EXIT_CODE: i32 = 126;

/// CPU state, layout-compatible with `Cpu` in src/tl.h:61: `x[31]`, `sp`,
/// `pc`, flags `N,Z,C,V`, then `v[32][2]` (lane 0 = low bits).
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
    /// C `get_v128(r)` (interp.c:30): the 128-bit vector register as u128,
    /// limb 0 in the low half.
    pub fn get_v128(&self, r: u32) -> u128 {
        let v = &self.v[(r & 31) as usize];
        (u128::from(v[1]) << 64) | u128::from(v[0])
    }

    /// C `set_v128(r, val)` (interp.c:31).
    pub fn set_v128(&mut self, r: u32, val: u128) {
        let v = &mut self.v[(r & 31) as usize];
        v[0] = val as u64;
        v[1] = (val >> 64) as u64;
    }
}

/// C `sext(v, bits)` (tl.h:35): sign-extend the low `bits` of `v` to i64.
/// Callers guarantee `1 <= bits <= 64`.
pub fn sext(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        v as i64
    } else {
        let m = 1u64 << (bits - 1);
        (v ^ m).wrapping_sub(m) as i64
    }
}

/// Lane element mask for `ebits`-bit lanes as u128 (`(1<<ebits)-1`, full
/// width at ebits=64). Callers guarantee `ebits <= 64`.
const fn lane_mask(ebits: u32) -> u128 {
    if ebits >= 64 {
        u128::MAX
    } else {
        (1u128 << ebits) - 1
    }
}

/// C `get_elem(v, idx, esz)` (interp.c:32-35): lane `idx` of `esz` bytes
/// in the 128-bit value, zero-extended to u64. Out-of-range lanes read 0.
pub fn get_elem(v: u128, idx: usize, esz: usize) -> u64 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return 0;
    }
    let m = if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    };
    ((v >> sh) as u64) & m
}

/// C `set_elem(v, idx, esz, val)` (interp.c:36-40): lane `idx` of `esz`
/// bytes replaced by `val`, masked to the lane width. Out-of-range
/// indices are a no-op (C's shift would be undefined behaviour there;
/// every call site here is in range by construction).
pub fn set_elem(v: u128, idx: usize, esz: usize, val: u64) -> u128 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return v;
    }
    let m = if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    };
    let mask = u128::from(m) << sh;
    (v & !mask) | (u128::from(val & m) << sh)
}

/// Outcome of attempting one slice-35 instruction, mirroring the C
/// control flow (`continue`, fallthrough, `undef`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonMoreShiftsStep {
    /// Executed: destination written, `cpu.pc` set to the caller's next_pc.
    /// Snapshotting of `Rd` (accumulating/insert ops) happened before the write.
    Executed,
    /// Not this slice's encoding: CPU untouched, fall through to the
    /// sibling slices (23/30 basic shifts, narrowing slice, CMEQ, ...).
    NotMatched,
    /// In-class encoding this slice claims but rejects (shift-range
    /// violation, `.1d` / scalar / unallocated-U forms): like C's
    /// `goto undef`, CPU untouched including pc; the integrator owns
    /// the diagnostic and exit code 126.
    Undef,
}

/// Which saturating left-shift ("doubling") operation an immediate
/// `opc=12/14` word selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaturatingShiftLeftKind {
    /// `opc=14, U=0`: SQSHL — signed value, signed saturation bounds.
    Sqshl,
    /// `opc=14, U=1`: UQSHL — unsigned value, unsigned saturation bounds.
    Uqshl,
    /// `opc=12, U=1`: SQSHLU — signed value, clamped to [0, 2^ebits-1].
    Sqshlu,
}

/// SRSRA/URSRA lane core (spec 14 SS2.2): rounding right shift of `av`
/// by `s`, then a lane-width (wrapping) add of accumulator `acc`.
///
/// `1 <= s <= ebits <= 64`. The rounding constant `1<<(s-1)` and the
/// shift run in u128/i128, so the `(ebits, s) = (64, 64)` corner is
/// exact: unsigned `(av + 2^63) >> 64` is 1 exactly when `av >= 2^63`
/// (spec 14 SS2.3 warns against C's sibling-arm `s>=64 ? 0` shortcut).
pub fn srsra_lane(av: u64, acc: u64, ebits: u32, s: u32, unsigned: bool) -> u64 {
    if unsigned {
        let shifted = (u128::from(av) + (1u128 << (s - 1))) >> s;
        (shifted + u128::from(acc)) as u64
    } else {
        let sv = i128::from(sext(av, ebits)) + (1i128 << (s - 1));
        let shifted = sv >> s;
        (shifted + i128::from(sext(acc, ebits))) as u64
    }
}

/// Saturating left-shift lane core (C interp.c:640-659): `av << s`
/// clamped per `kind`. `0 <= s < ebits <= 64`.
pub fn saturating_shift_left_lane(av: u64, ebits: u32, s: u32, kind: SaturatingShiftLeftKind) -> u64 {
    let umax = lane_mask(ebits);
    match kind {
        SaturatingShiftLeftKind::Sqshlu => {
            let sv = i128::from(sext(av, ebits)) << s;
            if sv < 0 {
                0
            } else if sv > umax as i128 {
                umax as u64
            } else {
                sv as u64
            }
        }
        SaturatingShiftLeftKind::Uqshl => {
            let v = u128::from(av) << s;
            if v > umax { umax as u64 } else { v as u64 }
        }
        SaturatingShiftLeftKind::Sqshl => {
            let sv = i128::from(sext(av, ebits)) << s;
            let mx = if ebits >= 64 {
                i128::from(i64::MAX)
            } else {
                (1i128 << (ebits - 1)) - 1
            };
            let mn = -mx - 1;
            if sv > mx {
                mx as u64
            } else if sv < mn {
                mn as u64
            } else {
                sv as u64
            }
        }
    }
}

/// SSHLL/USHLL lane core (spec 14 SS3.2): sign- (`unsigned == false`) or
/// zero-extend the `ebits`-bit source lane to the 2*ebits destination
/// width, then shift left by `s`. `ebits < 64`, `0 <= s < ebits`; the
/// extended value shifted always fits exactly, so no saturation case
/// exists (the caller's `set_elem` mask is belt-and-braces).
pub fn sshll_lane(sv: u64, ebits: u32, s: u32, unsigned: bool) -> u64 {
    if unsigned {
        (u128::from(sv) << s) as u64
    } else {
        ((i128::from(sext(sv, ebits)) << s) as u128) as u64
    }
}

/// SLI lane core (spec 14 SS4.1): keep the low `s` bits of the old
/// destination lane, insert `src << s` (truncated to `ebits`) above
/// them. `0 <= s < ebits <= 64`. `s == 0` is a plain per-lane copy.
pub fn sli_lane(old: u64, src: u64, ebits: u32, s: u32) -> u64 {
    if s == 0 {
        return src;
    }
    let keep = (1u128 << s) - 1;
    let shifted = (u128::from(src) << s) & lane_mask(ebits);
    ((u128::from(old) & keep) | shifted) as u64
}

/// SRI lane core (spec 14 SS4.1): keep the top `s` bits of the old
/// destination lane, insert logical `src >> s` below them.
/// `1 <= s <= ebits <= 64`. At `s == ebits` the whole destination lane
/// is kept and the shifted-in field is zero (destination unchanged);
/// the `s >= 64` guard keeps the u64 shift defined where C's sketch
/// `(uint64_t) >> 64` would be undefined behaviour.
pub fn sri_lane(old: u64, src: u64, ebits: u32, s: u32) -> u64 {
    let lm = lane_mask(ebits);
    let keep = (lm << (ebits - s)) & lm;
    let shifted = if s >= 64 { 0 } else { u128::from(src >> s) };
    ((u128::from(old) & keep) | shifted) as u64
}

/// FP compare-vs-zero truth core (spec 13 SS3.3): ordered compare of a
/// lane against positive zero. `opc4 == 12`: GT family (`av > 0.0` when
/// `unsigned == false`, `av >= 0.0` when true); `opc4 == 13`: EQ family
/// (`av == 0.0` / `av <= 0.0`). NaN compares false in every row, and
/// `-0.0` satisfies EQ/GE/LE — the spec's truth table, via plain IEEE
/// compares. Other `opc4` values are unreachable through the decoder
/// and return false.
pub fn fp_cmp_zero_hit(av: f64, opc4: u32, unsigned: bool) -> bool {
    match (opc4, unsigned) {
        (13, false) => av == 0.0, // FCMEQ vs zero
        (13, true) => av <= 0.0,  // FCMLE vs zero
        (12, false) => av > 0.0,  // FCMGT vs zero
        (12, true) => av >= 0.0,  // FCMGE vs zero
        _ => false,
    }
}

/// Vector shift-by-immediate gate, exactly as in C (interp.c:615):
/// bits 28-24 = 01111, immh:immb nonzero, bit10 = 1. (Bit31 unchecked,
/// as in C — see the module TODO.)
pub fn is_shift_by_imm_vector(insn: u32) -> bool {
    ((insn >> 24) & 0x1F) == 0x0F && ((insn >> 19) & 0x1F) != 0 && ((insn >> 10) & 1) == 1
}

/// Scalar (single-lane D) shift-by-immediate gate (spec 14 SS5.1):
/// bit31 = 0, bit30 (Q) = 1, bits 28-24 = 11111, immh:immb nonzero,
/// bit10 = 1. The bit30 test is what keeps the scalar FP fused
/// multiply class (top byte 0x1F, bit30 = 0) out of this handler.
pub fn is_shift_by_imm_scalar(insn: u32) -> bool {
    (insn >> 31) & 1 == 0
        && ((insn >> 24) & 0x1F) == 0x1F
        && ((insn >> 30) & 1) == 1
        && ((insn >> 19) & 0x1F) != 0
        && ((insn >> 10) & 1) == 1
}

/// Element size in bits from `immh`, per C's derivation (interp.c:620):
/// `immh&8 ? 64 : immh&4 ? 32 : immh&2 ? 16 : immh&1 ? 8 : 0`.
const fn ebits_of(immh: u32) -> u32 {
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

/// Right-shift amount `2*ebits - V` (callers range-check to [1, ebits]).
fn right_shift_amount(ebits: u32, v: u32) -> i64 {
    2 * i64::from(ebits) - i64::from(v)
}

/// Left-shift amount `V - ebits` (callers range-check to [0, ebits)).
fn left_shift_amount(ebits: u32, v: u32) -> i64 {
    i64::from(v) - i64::from(ebits)
}

/// Executes the shift-by-immediate families this slice owns. Assumes a
/// vector or scalar gate already matched. Returns NotMatched for
/// sibling opcodes (basic shifts, fixed-point converts, narrowing)
/// without touching the CPU.
fn exec_shift_by_imm(
    cpu: &mut Cpu,
    scalar: bool,
    q: bool,
    u: bool,
    v: u32,
    opc: u32,
    rn: u32,
    rd: u32,
) -> NeonMoreShiftsStep {
    let ebits = ebits_of((v >> 3) & 0xF);
    if ebits == 0 {
        // C line 621: immh==0 (immb nonzero passed the gate) -> undef,
        // before any opcode dispatch.
        return NeonMoreShiftsStep::Undef;
    }
    // Spec 14 SS5.2: scalar arms exist only at ebits=64, one lane.
    // A scalar-space word below that width has no mnemonic (SS1.3) and
    // the arms below Undef it; the vector lane geometry is otherwise
    // esz/n from Q exactly as in C line 622.
    let (esz, n): (usize, usize) = if scalar {
        (8, 1)
    } else {
        let esz = (ebits / 8) as usize;
        let total = if q { 16 } else { 8 };
        (esz, total / esz)
    };
    let a = cpu.get_v128(rn);
    let mut r: u128 = 0;

    match opc {
        6 => {
            // SRSRA (U=0) / URSRA (U=1), vector + scalar (spec 14 SS2).
            if scalar && ebits != 64 {
                return NeonMoreShiftsStep::Undef;
            }
            let s = right_shift_amount(ebits, v);
            if s < 1 || s > i64::from(ebits) {
                return NeonMoreShiftsStep::Undef;
            }
            let old = cpu.get_v128(rd);
            for i in 0..n {
                let res = srsra_lane(get_elem(a, i, esz), get_elem(old, i, esz), ebits, s as u32, u);
                r = set_elem(r, i, esz, res);
            }
        }
        8 => {
            // SRI requires U=1; U=0 is unallocated (spec 14 SS1.4).
            if !u {
                return NeonMoreShiftsStep::Undef;
            }
            if scalar && ebits != 64 {
                return NeonMoreShiftsStep::Undef;
            }
            let s = right_shift_amount(ebits, v);
            if s < 1 || s > i64::from(ebits) {
                return NeonMoreShiftsStep::Undef;
            }
            let old = cpu.get_v128(rd);
            for i in 0..n {
                let res = sri_lane(get_elem(old, i, esz), get_elem(a, i, esz), ebits, s as u32);
                r = set_elem(r, i, esz, res);
            }
        }
        10 if u => {
            // SLI (spec 14 SS4): reached only with U=1 — the !U words
            // are SHL, slices 23/30's op (SS4.2 gate).
            if scalar && ebits != 64 {
                return NeonMoreShiftsStep::Undef;
            }
            let s = left_shift_amount(ebits, v);
            if s < 0 || s >= i64::from(ebits) {
                return NeonMoreShiftsStep::Undef;
            }
            let old = cpu.get_v128(rd);
            for i in 0..n {
                let res = sli_lane(get_elem(old, i, esz), get_elem(a, i, esz), ebits, s as u32);
                r = set_elem(r, i, esz, res);
            }
        }
        12 | 14 => {
            // SQSHL/UQSHL (14) and SQSHLU (12, U=1), vector only in this
            // slice (C lines 640-659; scalar D forms are the spec-14
            // SS8 follow-up and Undef here, as they do in C today).
            if scalar {
                return NeonMoreShiftsStep::Undef;
            }
            let kind = match opc {
                14 if u => SaturatingShiftLeftKind::Uqshl,
                14 => SaturatingShiftLeftKind::Sqshl,
                _ if u => SaturatingShiftLeftKind::Sqshlu,
                // opc=12, U=0: unallocated (SQSHLU requires U=1). C
                // ignores U here; tightening flagged in the header.
                _ => return NeonMoreShiftsStep::Undef,
            };
            let s = left_shift_amount(ebits, v);
            if s < 0 || s >= i64::from(ebits) {
                return NeonMoreShiftsStep::Undef;
            }
            for i in 0..n {
                let res = saturating_shift_left_lane(get_elem(a, i, esz), ebits, s as u32, kind);
                r = set_elem(r, i, esz, res);
            }
        }
        20 => {
            // SSHLL/USHLL (Q=0) and SSHLL2/USHLL2 (Q=1), vector only
            // (spec 14 SS3). ebits is the *source* element size;
            // widening from 64-bit lanes is unallocated -> Undef.
            // Scalar space -> Undef (SS3.1: no scalar form exists).
            if scalar || ebits >= 64 {
                return NeonMoreShiftsStep::Undef;
            }
            let s = left_shift_amount(ebits, v);
            if s < 0 || s >= i64::from(ebits) {
                return NeonMoreShiftsStep::Undef;
            }
            let desz = esz * 2;
            let dn = 16 / desz;
            let off = if q { dn } else { 0 };
            for i in 0..dn {
                let res = sshll_lane(get_elem(a, off + i, esz), ebits, s as u32, u);
                r = set_elem(r, i, desz, res);
            }
        }
        10 => {
            // SHL (opc=10, U=0): slices 23/30 own it. NotMatched here
            // (the SS4.2 `!U` gate from the other side) — never SLI.
            return NeonMoreShiftsStep::NotMatched;
        }
        _ => {
            // Sibling shift-by-immediate opcodes: SSHR/USHR (0),
            // SRSHR/URSHR (4), SCVTF/UCVTF (28), FCVTZS/FCVTZU (31),
            // and the narrowing family (spec 12). Not this slice.
            return NeonMoreShiftsStep::NotMatched;
        }
    }
    cpu.set_v128(rd, r);
    NeonMoreShiftsStep::Executed
}

/// Executes one compare-with-zero instruction (two-reg-misc, f1716==0):
/// integer CMEQ/CMLE/CMGT/CMGE vs zero (C lines 537-538) and FP
/// FCMEQ/FCMGT/FCMGE/FCMLE vs #0.0 (spec 13 SS3.3; C gap).
/// `size` is bits 23-22, `opc4` bits 15-12.
fn exec_cmp_zero(
    cpu: &mut Cpu,
    q: bool,
    u: bool,
    size: u32,
    opc4: u32,
    rn: u32,
    rd: u32,
) -> NeonMoreShiftsStep {
    let a = cpu.get_v128(rn);
    let mut r: u128 = 0;
    match opc4 {
        9 => {
            // CMEQ (U=0) / CMLE (U=1) with zero — ported from C line 537.
            let esz = 1usize << size;
            let total = if q { 16 } else { 8 };
            let n = total / esz;
            let bits = (esz * 8) as u32;
            let em = if esz >= 8 { u64::MAX } else { (1u64 << bits) - 1 };
            for i in 0..n {
                let av = get_elem(a, i, esz);
                let hit = if u { sext(av, bits) <= 0 } else { av == 0 };
                if hit {
                    r = set_elem(r, i, esz, em);
                }
            }
        }
        8 => {
            // CMGT (U=0) / CMGE (U=1) with zero — ported from C line 538
            // (signed compare; `sv` is sign-extended for both U values).
            let esz = 1usize << size;
            let total = if q { 16 } else { 8 };
            let n = total / esz;
            let bits = (esz * 8) as u32;
            let em = if esz >= 8 { u64::MAX } else { (1u64 << bits) - 1 };
            for i in 0..n {
                let sv = sext(get_elem(a, i, esz), bits);
                let hit = if u { sv >= 0 } else { sv > 0 };
                if hit {
                    r = set_elem(r, i, esz, em);
                }
            }
        }
        12 | 13 => {
            // FP compare vs zero (spec 13 SS3.3). FP sizes recomputed
            // explicitly rather than relying on the integer esz/n above
            // coinciding: size<2 is not an FP type here, and `.1d`
            // (size=3, Q=0) is `<unknown>` — both Undef.
            if size < 2 {
                return NeonMoreShiftsStep::Undef;
            }
            let fesz: usize = if size == 3 { 8 } else { 4 };
            if fesz == 8 && !q {
                return NeonMoreShiftsStep::Undef;
            }
            let total = if q { 16 } else { 8 };
            let fn_ = total / fesz;
            let em: u64 = if fesz >= 8 { u64::MAX } else { 0xFFFF_FFFF };
            for i in 0..fn_ {
                // Reading an S lane as f32 (exact for sign/zero/NaN-ness)
                // and widening to f64 preserves the vs-zero truth table.
                let av: f64 = if fesz == 4 {
                    f64::from(f32::from_bits(get_elem(a, i, 4) as u32))
                } else {
                    f64::from_bits(get_elem(a, i, 8))
                };
                if fp_cmp_zero_hit(av, opc4, u) {
                    r = set_elem(r, i, fesz, em);
                }
            }
        }
        _ => return NeonMoreShiftsStep::NotMatched,
    }
    cpu.set_v128(rd, r);
    NeonMoreShiftsStep::Executed
}

/// Executes CMTST (TST vector): per-element `(Rn & Rm) != 0` -> all-ones
/// (spec 13 SS2; C line 414, plus the `.1d` guard C lacks).
fn exec_cmtst(
    cpu: &mut Cpu,
    q: bool,
    size: u32,
    rm: u32,
    rn: u32,
    rd: u32,
) -> NeonMoreShiftsStep {
    if size == 3 && !q {
        // `.1d` is `<unknown>` (spec 13 SS1.2 probe 0x0EE28C23) -> Undef.
        return NeonMoreShiftsStep::Undef;
    }
    let a = cpu.get_v128(rn);
    let b = cpu.get_v128(rm);
    let esz = 1usize << size;
    let total = if q { 16 } else { 8 };
    let n = total / esz;
    let bits = esz * 8;
    let em = if esz >= 8 { u64::MAX } else { (1u64 << bits) - 1 };
    let mut r: u128 = 0;
    for i in 0..n {
        if get_elem(a, i, esz) & get_elem(b, i, esz) != 0 {
            r = set_elem(r, i, esz, em);
        }
    }
    cpu.set_v128(rd, r);
    NeonMoreShiftsStep::Executed
}

/// Executes `insn` on `cpu` if it is in this slice's scope, setting
/// `cpu.pc = next_pc` on success (the C `cpu.pc = next`).
///
/// Claimed encodings:
///   - shift-by-immediate: SRSRA/URSRA, SRI (U=1), SLI (U=1), vector
///     SQSHL/UQSHL/SQSHLU, vector SSHLL/USHLL/SSHLL2/USHLL2 (plus the
///     scalar-D forms of the first three — spec 14 §§2/4/5);
///   - two-reg-misc compares-with-zero (f1716==0, opc4 8/9/12/13);
///   - CMTST three-same (`opc=17, U=0`).
/// Everything else returns NotMatched without touching the CPU. In-
/// class-but-rejected encodings return Undef, also untouched.
pub fn try_exec_neon_more_shifts(cpu: &mut Cpu, insn: u32, next_pc: u64) -> NeonMoreShiftsStep {
    // ASIMD shift by immediate (vector and scalar-D gates disjoint by
    // bit28; bits27-24=1111 and bit10=1 shared).
    let vector = is_shift_by_imm_vector(insn);
    let scalar = !vector && is_shift_by_imm_scalar(insn);
    if vector || scalar {
        let step = exec_shift_by_imm(
            cpu,
            scalar,
            (insn >> 30) & 1 == 1,
            (insn >> 29) & 1 == 1,
            (((insn >> 19) & 0xF) << 3) | ((insn >> 16) & 7),
            (insn >> 11) & 31,
            (insn >> 5) & 31,
            insn & 31,
        );
        if step == NeonMoreShiftsStep::Executed {
            cpu.pc = next_pc;
        }
        return step;
    }

    // ASIMD two-reg-misc compares-with-zero: bits28-24=01110, bit21=1,
    // bits11-10=`10`, f1716==0, opc4 in {8, 9, 12, 13}. The f1716==0
    // test is load-bearing (spec 13 SS3.2): it keeps the FP16 forms
    // (f1716=24) and every sibling one-source op out of this arm.
    if (insn >> 31) & 1 == 0
        && ((insn >> 24) & 0x1F) == 0x0E
        && ((insn >> 21) & 1) == 1
        && ((insn >> 10) & 3) == 2
        && ((insn >> 16) & 31) == 0
    {
        let opc4 = (insn >> 12) & 0xF;
        if matches!(opc4, 8 | 9 | 12 | 13) {
            let step = exec_cmp_zero(
                cpu,
                (insn >> 30) & 1 == 1,
                (insn >> 29) & 1 == 1,
                (insn >> 22) & 3,
                opc4,
                (insn >> 5) & 31,
                insn & 31,
            );
            if step == NeonMoreShiftsStep::Executed {
                cpu.pc = next_pc;
            }
            return step;
        }
        // Other f1716==0 one-source ops (MVN/CNT/CLS/CLZ/REV): sibling slice.
        return NeonMoreShiftsStep::NotMatched;
    }

    // CMTST: ASIMD three-same, opc==17, U==0. Mask/value per spec 13
    // SS2.1: (insn & 0xBF20FC00) == 0x0E208C00. CMEQ (U=1, same opc)
    // falls through as NotMatched.
    if (insn >> 31) & 1 == 0
        && ((insn >> 24) & 0x1F) == 0x0E
        && ((insn >> 21) & 1) == 1
        && ((insn >> 10) & 1) == 1
        && ((insn >> 11) & 31) == 17
        && ((insn >> 29) & 1) == 0
    {
        let step = exec_cmtst(
            cpu,
            (insn >> 30) & 1 == 1,
            (insn >> 22) & 3,
            (insn >> 16) & 31,
            (insn >> 5) & 31,
            insn & 31,
        );
        if step == NeonMoreShiftsStep::Executed {
            cpu.pc = next_pc;
        }
        return step;
    }

    NeonMoreShiftsStep::NotMatched
}
