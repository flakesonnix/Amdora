// Slice 30 -- ASIMD narrowing/widening shifts by immediate and shift-and-insert.
//
// Ported from C sources:
//   TranslationLayer/src/interp.c:29-40   (get_v128/set_v128/get_elem/set_elem
//                                           lane helpers; lane 0 is low bits)
//   TranslationLayer/src/interp.c:615-682 (ASIMD shift-by-immediate block:
//                                           SHL opc10, SSHR/USHR+SRSHR/URSHR
//                                           opc0/4, SQSHL/UQSHL/SQSHLU opc14/12,
//                                           SCVTF opc28, FCVTZS/FCVTZU opc31)
//   TranslationLayer/src/interp.c:472-558 (ASIMD two-reg-misc block, bits11-10
//                                           == 10; the XTN insertion point is
//                                           inside it, after the FP one-source
//                                           brace at 475-531 and the total/esz/n
//                                           derivation at 532, before f1716==0)
//   TranslationLayer/src/tl.h:35          (sext)
//   TranslationLayer/src/tl.h:61          (Cpu layout, mirrored locally below)
// Specs ported (in TranslationLayer/agents-next/):
//   12-simd-narrowing.md      SS2 (SHRN/RSHRN/SQSHRN/UQSHRN/SQRSHRN/UQRSHRN
//                             shift-imm opc16-19, incl. sibling SQSHRUN/
//                             SQRSHRUN opc16/17 U=1), SS3 (XTN/SQXTN/UQXTN/
//                             SQXTUN two-reg-misc opc4 2/4), SS4 (scalar
//                             saturating forms of the same)
//   14-simd-more-shifts.md    SS2 (SRSRA/URSRA opc6), SS3 (SSHLL/USHLL
//                             opc20, vector only), SS4 (SLI opc10 U=1 /
//                             SRI opc8 U=1, incl. the SS1.4/SS4.2 SHL gate
//                             fix), SS5 (scalar D gate widening)
// TODO: integrate into run_interp dispatch -- widen the shift-imm gate at
//       interp.c:615 to admit the scalar space (SS5.1 of spec 14), split the
//       SHL arm on U there, add the opc6/8/10U/16-19/20 arms in that block,
//       and insert the XTN arm in the two-reg-misc block as above; advance
//       pc by 4 on Executed, map Undef to the `undef:` trap (return 126,
//       pc untouched), and map a final unmatched in-gate word to undef.
//       Deduplicate the local Cpu/sext/lane helpers with the earlier slices.
//       Pre-existing scalar D forms of SHL/SSHR/... stay Undef here (spec 14
//       SS5.2/SS8 follow-up); the neighbouring SSHR arm's unsigned
//       `s>=64 ? 0` shortcut (interp.c:633, suspect at ebits=64,s=64 per
//       spec 14 SS2.3) is not ported and not fixed by this slice.
//       No hardware run was possible for either spec; cross-check the
//       spec 12 SS6 / spec 14 SS7 vectors on Apple Silicon before trusting
//       placement beyond the assembler/disassembler evidence already taken.
//
// Deviations from C (only these; everything else mirrors the C lane style):
//   - C implements none of this slice: shift-imm opc6/8U/16-19/20 and the
//     XTN family fall to `else goto undef` (126), and scalar forms are
//     unreachable through the vector-only gate. Implemented here per spec.
//   - SHL-vs-SLI U-bit bug (spec 14 SS1.4): C's `if (opc==10)` arm ignores
//     U, so `sli` (U=1, opc10) silently executes as `shl`. Here opc10
//     splits on U: U=0 is SHL (vector, existing C arm, kept), U=1 is SLI.
//     SRI likewise requires U=1; opc8 with U=0 is Undef, as in the spec.
//   - SRSRA/URSRA rounding is done in u128/i128 with no `s>=64` shortcut,
//     so (ebits,s)=(64,64) unsigned gives (av + 2^63) >> 64 = 1 when
//     av >= 2^63 (spec 14 SS2.2/SS2.3), unlike the neighbouring SSHR arm.
//   - Gates also require bit31 == 0 (the leading 0 in every encoding
//     layout). C's `((insn>>24)&0x1F)` masks ignore bit31. Spec 14 SS5.1's
//     scalar gate additionally requires bit30 == 1, which is what keeps
//     scalar FP fused ops (top byte 0x1F.., bit30=0) out of this handler.
//   - Non-slice shift-imm opcs (0/4/12/14/28/31, owned by the C arms and
//     sibling slices) decode to NotMatching here instead of C's in-block
//     `goto undef`, so slices compose; the integrator's final fall-through
//     restores undef. Slice-claimed opcs with illegal parameters (range,
//     ebits=64 narrowing/widening, size=3 XTN, scalar plain SHRN/RSHRN/XTN,
//     scalar SSHLL, SRI with U=0) return Undef immediately.
//   - get_v128/set_v128 combine cpu.v[r][0]/[1] as low/high u64 halves
//     instead of C's memcpy into unsigned __int128; identical on the
//     little-endian hosts tl targets. No extern "C" calls are needed:
//     all arithmetic is integer and done in u128/i128, masked per lane
//     by set_elem, exactly as C's __int128 intermediates.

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
    /// `get_v128`: vector register `r` (masked to 5 bits) as a `u128`,
    /// lane 0 in the low bits.
    pub fn get_v128(&self, r: u32) -> u128 {
        let r = (r & 31) as usize;
        (self.v[r][0] as u128) | ((self.v[r][1] as u128) << 64)
    }

    /// `set_v128`: write all 128 bits of vector register `r`.
    pub fn set_v128(&mut self, r: u32, val: u128) {
        let r = (r & 31) as usize;
        self.v[r][0] = val as u64;
        self.v[r][1] = (val >> 64) as u64;
    }
}

fn lane_mask(esz: u32) -> u64 {
    if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    }
}

/// `get_elem` (interp.c:32): lane `idx` of `v` at `esz` bytes per lane,
/// zero-extended. Lane 0 is the low lane; out-of-range lanes read as 0.
pub fn get_elem(v: u128, idx: u32, esz: u32) -> u64 {
    let sh = idx as u64 * esz as u64 * 8;
    if sh >= 128 {
        return 0;
    }
    ((v >> sh as u32) as u64) & lane_mask(esz)
}

/// `set_elem` (interp.c:36): `v` with lane `idx` replaced by the low
/// `esz` bytes of `val`.
pub fn set_elem(v: u128, idx: u32, esz: u32, val: u64) -> u128 {
    let sh = idx as u64 * esz as u64 * 8;
    if sh >= 128 {
        return v;
    }
    let mask = (lane_mask(esz) as u128) << sh as u32;
    (v & !mask) | (((val & lane_mask(esz)) as u128) << sh as u32)
}

/// `sext` (tl.h:35): sign-extend the low `bits` of `v` to `i64`.
/// Callers pass `get_elem`-masked values, so tracing the C literal
/// formula and this shift form agree.
pub fn sext(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        return v as i64;
    }
    if bits == 0 {
        return 0;
    }
    let sh = 64 - bits;
    ((v << sh) as i64) >> sh
}

/// Sign-extend a masked lane to the `i128` working width used below.
fn sext128(v: u64, bits: u32) -> i128 {
    sext(v, bits) as i128
}

/// Full-lane mask at `ebits` width, computed wide so `ebits == 64` works.
fn full_mask(ebits: u32) -> u128 {
    (1u128 << ebits) - 1
}

/// Clamp `y` to the signed range of `ebits` bits (dest sizes here are
/// at most 32 bits, so the constants always fit `i128`).
fn clamp_signed(y: i128, ebits: u32) -> i128 {
    let mx = (1i128 << (ebits - 1)) - 1;
    let mn = -mx - 1;
    y.clamp(mn, mx)
}

/// Clamp `y` to the unsigned range of `ebits` bits.
fn clamp_unsigned(y: i128, ebits: u32) -> i128 {
    let mx = (1i128 << ebits) - 1;
    y.clamp(0, mx)
}

/// Element size from `immh` (bits 22-19), exactly as interp.c:620:
/// highest set bit wins; 0 means no element size (see decode).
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

/// Shift-by-immediate operation claimed by this slice.
/// `opc` is bits 15-11; `U` is bit 29.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShiftImmOp {
    /// opc16, U=0: truncating narrowing right shift.
    ShrN,
    /// opc17, U=0: truncating narrowing rounding right shift.
    RShrN,
    /// opc16, U=1 (sibling row, spec 12 SS0/SS2.1): signed source,
    /// unsigned saturating narrow.
    SqShrun,
    /// opc17, U=1 (spec 12 sibling): same, with rounding.
    SqRshrun,
    /// opc18, U=0: signed saturating narrow.
    SqShrn,
    /// opc18, U=1: unsigned saturating narrow.
    UqShrn,
    /// opc19, U=0: signed saturating narrowing rounding shift.
    SqRshrn,
    /// opc19, U=1: unsigned saturating narrowing rounding shift.
    UqRshrn,
    /// opc6, U=0: rounding right shift accumulated into old Rd.
    Srsra,
    /// opc6, U=1: unsigned form of `Srsra`.
    Ursra,
    /// opc20, U=0: widening left shift (Q=1 spells `SSHLL2`).
    Sshll,
    /// opc20, U=1: unsigned widening left shift.
    Ushll,
    /// opc10, U=1: shift `Rn` left and insert into old `Rd` lanes.
    Sli,
    /// opc8, U=1: shift `Rn` right and insert into old `Rd` lanes.
    Sri,
    /// opc10, U=0: plain left shift (existing C arm, kept only to pin
    /// the U split against `Sli`; vector space only in this slice).
    Shl,
}

impl ShiftImmOp {
    /// True for the narrowing rows (opc16-19).
    pub const fn is_narrowing(self) -> bool {
        matches!(
            self,
            Self::ShrN
                | Self::RShrN
                | Self::SqShrun
                | Self::SqRshrun
                | Self::SqShrn
                | Self::UqShrn
                | Self::SqRshrn
                | Self::UqRshrn
        )
    }
}

/// A decoded shift-by-immediate instruction claimed by this slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShiftImmDecoded {
    pub op: ShiftImmOp,
    /// Bit 30. Vector narrowing/SRSRA/SLI/SRI: vector length.
    /// Narrowing `Q=1` is the `*2` upper-half form; widening `Q` picks
    /// the source half. Scalar space: fixed 1, ignored.
    pub q: bool,
    /// Bit 29. Part of the opcode (see [`ShiftImmOp`]).
    pub u: bool,
    /// Bits 28-24 = 11111 (scalar D space) as opposed to 01111 (vector).
    pub scalar: bool,
    /// Element size in bits from `immh`. Destination size for the
    /// narrowing rows, source size for the widening rows.
    pub ebits: u32,
    /// Shift amount `s`, already range-checked by the decoder:
    /// right shifts `1..=ebits`, left shifts `0..ebits`.
    pub shift: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

/// Narrowing-without-shift operation (two-reg-misc, `opc4` bits 15-12).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XtnOp {
    /// opc4=2, U=0: plain truncation (what clang lowers `vmovn_*` to).
    Xtn,
    /// opc4=2, U=1: signed source, unsigned saturating narrow.
    SqXtun,
    /// opc4=4, U=0: signed saturating narrow.
    SqXtn,
    /// opc4=4, U=1: unsigned saturating narrow (unsigned source).
    UqXtn,
}

/// A decoded XTN-family instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XtnDecoded {
    pub op: XtnOp,
    /// Bit 30. Vector: upper-half (`*2`) placement. Scalar: fixed 1.
    pub q: bool,
    /// Bit 29. Part of the opcode (see [`XtnOp`]).
    pub u: bool,
    /// Bits 28-24 = 11110 (scalar space) as opposed to 01110 (vector).
    pub scalar: bool,
    /// Bits 23-22: source size is `1 << size` bytes (8/16/32-bit lanes
    /// for size 0/1/2); destination lanes are half that wide.
    pub size: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

/// Outcome of attempting one of this slice's instructions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonNarrowWideOutcome {
    /// Executed; `cpu.pc` has advanced by 4.
    Executed,
    /// Matched a claimed encoding but an illegal parameter (shift range,
    /// reserved size) takes the C `goto undef` path; `cpu` untouched.
    Undef,
    /// Not a claimed row; `cpu` untouched, caller falls through.
    NotMatching,
}

/// Decode error for a word inside a claimed family whose parameters the
/// architecture leaves unallocated (the C `goto undef` cases).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonNarrowWideError {
    Undef,
}

/// Scalar-space predicate for shift-by-immediate (spec 14 SS5.1):
/// bit31=0, bit30=1, bits28-24=11111, immh field nonzero, bit10=1.
/// Bit30=1 is what separates this space from scalar FP fused ops.
fn is_scalar_shift_imm(insn: u32) -> bool {
    (insn >> 31) == 0
        && ((insn >> 24) & 0x1F) == 0x1F
        && ((insn >> 30) & 1) == 1
        && ((insn >> 19) & 0x1F) != 0
        && ((insn >> 10) & 1) == 1
}

/// Vector-space predicate, as in C (interp.c:615) plus bit31 == 0.
fn is_vector_shift_imm(insn: u32) -> bool {
    (insn >> 31) == 0
        && ((insn >> 24) & 0x1F) == 0x0F
        && ((insn >> 19) & 0x1F) != 0
        && ((insn >> 10) & 1) == 1
}

/// Decode a shift-by-immediate word of this slice.
///
/// `Ok(None)` if the word is outside both shift-imm gates, or inside the
/// vector gate with an `opc` owned elsewhere (SSHR/SQSHL/SCVTF/...).
/// `Err(Undef)` for claimed rows with illegal parameters, mirroring the
/// spec guards: shift out of range, `ebits=64` on narrowing/widening,
/// scalar plain narrowing, scalar `SSHLL`/`SHL`, `SRI` with `U=0`, and
/// scalar `SRSRA`/`SLI`/`SRI` at `ebits != 64`.
pub fn decode_shift_imm(insn: u32) -> Result<Option<ShiftImmDecoded>, NeonNarrowWideError> {
    let scalar = if is_vector_shift_imm(insn) {
        false
    } else if is_scalar_shift_imm(insn) {
        true
    } else {
        return Ok(None);
    };
    let q = ((insn >> 30) & 1) != 0;
    let u = ((insn >> 29) & 1) != 0;
    let immh = (insn >> 19) & 0xF;
    let immb = (insn >> 16) & 0x7;
    let opc = (insn >> 11) & 0x1F;
    let rn = (insn >> 5) & 31;
    let rd = insn & 31;
    let v = ((immh << 3) | immb) as i32;
    let ebits = ebits_from_immh(immh);
    if ebits == 0 {
        // C: `if (!ebits) goto undef;` inside the block (bit23 set with
        // immh=0 reaches here; immh:immb=0 is MOVI's block, gated out).
        return Err(NeonNarrowWideError::Undef);
    }
    let right_shift = |ebits: u32| -> Result<u32, NeonNarrowWideError> {
        let s = 2 * ebits as i32 - v;
        if s < 1 || s > ebits as i32 {
            Err(NeonNarrowWideError::Undef)
        } else {
            Ok(s as u32)
        }
    };
    let left_shift = |ebits: u32| -> Result<u32, NeonNarrowWideError> {
        let s = v - ebits as i32;
        if s < 0 || s >= ebits as i32 {
            Err(NeonNarrowWideError::Undef)
        } else {
            Ok(s as u32)
        }
    };
    // Scalar SRSRA/SLI/SRI exist only as D (ebits=64, spec 14 SS1.3).
    let scalar_d_only = scalar && ebits != 64;

    let (op, shift) = match opc {
        6 => {
            if scalar_d_only {
                return Err(NeonNarrowWideError::Undef);
            }
            let op = if u { ShiftImmOp::Ursra } else { ShiftImmOp::Srsra };
            (op, right_shift(ebits)?)
        }
        8 => {
            if !u || scalar_d_only {
                return Err(NeonNarrowWideError::Undef);
            }
            (ShiftImmOp::Sri, right_shift(ebits)?)
        }
        10 => {
            if u {
                if scalar_d_only {
                    return Err(NeonNarrowWideError::Undef);
                }
                (ShiftImmOp::Sli, left_shift(ebits)?)
            } else {
                // SHL: vector only here; scalar D SHL stays Undef
                // (spec 14 SS5.2 follow-up), it must not become SLI.
                if scalar {
                    return Err(NeonNarrowWideError::Undef);
                }
                (ShiftImmOp::Shl, left_shift(ebits)?)
            }
        }
        16..=19 => {
            // Plain scalar SHRN/RSHRN do not exist (spec 12 SS4 probes).
            if scalar && opc <= 17 && !u {
                return Err(NeonNarrowWideError::Undef);
            }
            if ebits == 64 {
                return Err(NeonNarrowWideError::Undef);
            }
            let op = match (opc, u) {
                (16, false) => ShiftImmOp::ShrN,
                (16, true) => ShiftImmOp::SqShrun,
                (17, false) => ShiftImmOp::RShrN,
                (17, true) => ShiftImmOp::SqRshrun,
                (18, false) => ShiftImmOp::SqShrn,
                (18, true) => ShiftImmOp::UqShrn,
                (19, false) => ShiftImmOp::SqRshrn,
                _ => ShiftImmOp::UqRshrn,
            };
            (op, right_shift(ebits)?)
        }
        20 => {
            // Widening: vector only, and widening from 64-bit lanes is
            // unallocated (spec 14 SS3.1/SS1.3).
            if scalar || ebits >= 64 {
                return Err(NeonNarrowWideError::Undef);
            }
            let op = if u { ShiftImmOp::Ushll } else { ShiftImmOp::Sshll };
            (op, left_shift(ebits)?)
        }
        _ => return Ok(None),
    };
    Ok(Some(ShiftImmDecoded {
        op,
        q,
        u,
        scalar,
        ebits,
        shift,
        rn,
        rd,
    }))
}

/// Decode an XTN-family word (two-reg-misc, `f1716==1`, `opc4` 2/4).
///
/// The `opc4` gate (equivalently bits15-11 = 5 or 9) is disjoint from
/// the FP one-source rows sharing `f1716==1` (spec 12 SS3.3). `size==3`
/// and scalar plain `XTN` are `Err(Undef)`; other two-reg-misc words
/// are `Ok(None)` for their owning slices.
pub fn decode_xtn(insn: u32) -> Result<Option<XtnDecoded>, NeonNarrowWideError> {
    let vector = (insn >> 31) == 0
        && ((insn >> 24) & 0x1F) == 0x0E
        && ((insn >> 21) & 1) == 1
        && ((insn >> 10) & 3) == 2;
    let scalar_space = (insn >> 31) == 0
        && ((insn >> 24) & 0x1F) == 0x1E
        && ((insn >> 30) & 1) == 1
        && ((insn >> 21) & 1) == 1
        && ((insn >> 10) & 3) == 2;
    if !vector && !scalar_space {
        return Ok(None);
    }
    let scalar = scalar_space;
    let f1716 = (insn >> 16) & 31;
    let opc4 = (insn >> 12) & 0xF;
    if f1716 != 1 || (opc4 != 2 && opc4 != 4) {
        return Ok(None);
    }
    let size = (insn >> 22) & 3;
    if size == 3 {
        return Err(NeonNarrowWideError::Undef);
    }
    let u = ((insn >> 29) & 1) != 0;
    // Plain XTN has no scalar form (spec 12 SS4 probe 0x5E212823).
    if scalar && opc4 == 2 && !u {
        return Err(NeonNarrowWideError::Undef);
    }
    let op = match (opc4, u) {
        (2, false) => XtnOp::Xtn,
        (2, true) => XtnOp::SqXtun,
        (4, false) => XtnOp::SqXtn,
        _ => XtnOp::UqXtn,
    };
    Ok(Some(XtnDecoded {
        op,
        q: ((insn >> 30) & 1) != 0,
        u,
        scalar,
        size,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    }))
}

/// Execute an already-decoded shift-by-immediate instruction.
/// `Rn` and old `Rd` are snapshotted before any write, so
/// accumulating/insert forms with `Rd == Rn` read pre-instruction values.
pub fn execute_decoded_shift_imm(
    cpu: &mut Cpu,
    d: &ShiftImmDecoded,
) -> NeonNarrowWideOutcome {
    let a = cpu.get_v128(d.rn);
    let old = cpu.get_v128(d.rd);
    let s = d.shift;
    let ebits = d.ebits;
    let esz = ebits / 8;
    let mut r: u128 = 0;

    match d.op {
        ShiftImmOp::ShrN
        | ShiftImmOp::RShrN
        | ShiftImmOp::SqShrun
        | ShiftImmOp::SqRshrun
        | ShiftImmOp::SqShrn
        | ShiftImmOp::UqShrn
        | ShiftImmOp::SqRshrn
        | ShiftImmOp::UqRshrn => {
            // ebits is the destination size; sources are twice as wide
            // and always read from the full 128-bit Rn (scalar: lane 0).
            let desz = esz;
            let sesz = esz * 2;
            let dn: u32 = if d.scalar { 1 } else { 8 / desz };
            let off: u32 = if d.scalar || !d.q { 0 } else { dn };
            // Signed source unless UQSHRN/UQRSHRN (opc>=18 && U).
            let signed_src = !matches!(d.op, ShiftImmOp::UqShrn | ShiftImmOp::UqRshrn);
            let rounding = matches!(
                d.op,
                ShiftImmOp::RShrN
                    | ShiftImmOp::SqRshrun
                    | ShiftImmOp::SqRshrn
                    | ShiftImmOp::UqRshrn
            );
            let truncate = matches!(d.op, ShiftImmOp::ShrN | ShiftImmOp::RShrN);
            let clamp_s = matches!(d.op, ShiftImmOp::SqShrn | ShiftImmOp::SqRshrn);
            // Q=1 (*2) preserves the old low half; Q=0/scalar zeroes above.
            r = if !d.scalar && d.q { old } else { 0 };
            for i in 0..dn {
                let av = get_elem(a, i, sesz);
                let mut x: i128 = if signed_src {
                    sext128(av, sesz * 8)
                } else {
                    av as i128
                };
                if rounding {
                    // In the wide intermediate: must not wrap before clamp.
                    x += 1i128 << (s - 1);
                }
                let y = x >> s;
                let res: i128 = if truncate {
                    y // set_elem keeps only the low dest bits
                } else if clamp_s {
                    clamp_signed(y, ebits)
                } else {
                    clamp_unsigned(y, ebits)
                };
                r = set_elem(r, off + i, desz, res as u64);
            }
        }
        ShiftImmOp::Srsra | ShiftImmOp::Ursra => {
            let n: u32 = if d.scalar { 1 } else { (if d.q { 16 } else { 8 }) / esz };
            for i in 0..n {
                let av = get_elem(a, i, esz);
                let acc = get_elem(old, i, esz);
                let res: i128 = if d.u {
                    let v = (av as u128) + (1u128 << (s - 1));
                    ((v >> s) as i128) + (acc as i128)
                } else {
                    let sv = sext128(av, ebits) + (1i128 << (s - 1));
                    (sv >> s) + sext128(acc, ebits)
                };
                r = set_elem(r, i, esz, res as u64);
            }
        }
        ShiftImmOp::Sshll | ShiftImmOp::Ushll => {
            let desz = esz * 2;
            let dn = 16 / desz;
            let off = if d.q { dn } else { 0 };
            for i in 0..dn {
                let sv = get_elem(a, off + i, esz);
                let res: u64 = if d.u {
                    ((sv as u128) << s) as u64
                } else {
                    (sext128(sv, ebits) << s) as u64
                };
                r = set_elem(r, i, desz, res);
            }
        }
        ShiftImmOp::Sli => {
            let n: u32 = if d.scalar { 1 } else { (if d.q { 16 } else { 8 }) / esz };
            let lm = full_mask(ebits);
            let keep: u128 = if s == 0 { 0 } else { (1u128 << s) - 1 };
            for i in 0..n {
                let res = ((get_elem(old, i, esz) as u128 & keep)
                    | (((get_elem(a, i, esz) as u128) << s) & lm)) as u64;
                r = set_elem(r, i, esz, res);
            }
        }
        ShiftImmOp::Sri => {
            let n: u32 = if d.scalar { 1 } else { (if d.q { 16 } else { 8 }) / esz };
            let lm = full_mask(ebits);
            // Top s bits of the old lane survive; s == ebits keeps all.
            let keep = (lm << (ebits - s)) & lm;
            for i in 0..n {
                // Shift in u128: s may be 64 at ebits=64.
                let res = ((get_elem(old, i, esz) as u128 & keep)
                    | ((get_elem(a, i, esz) as u128) >> s)) as u64;
                r = set_elem(r, i, esz, res);
            }
        }
        ShiftImmOp::Shl => {
            let n: u32 = (if d.q { 16 } else { 8 }) / esz;
            for i in 0..n {
                let res = ((get_elem(a, i, esz) as u128) << s) as u64;
                r = set_elem(r, i, esz, res);
            }
        }
    }

    cpu.set_v128(d.rd, r);
    cpu.pc = cpu.pc.wrapping_add(4);
    NeonNarrowWideOutcome::Executed
}

/// Decode and, if this is a claimed shift-by-immediate row, execute it.
pub fn execute_shift_imm(cpu: &mut Cpu, insn: u32) -> NeonNarrowWideOutcome {
    match decode_shift_imm(insn) {
        Ok(None) => NeonNarrowWideOutcome::NotMatching,
        Err(NeonNarrowWideError::Undef) => NeonNarrowWideOutcome::Undef,
        Ok(Some(decoded)) => execute_decoded_shift_imm(cpu, &decoded),
    }
}

/// Execute an already-decoded XTN-family instruction.
pub fn execute_decoded_xtn(cpu: &mut Cpu, d: &XtnDecoded) -> NeonNarrowWideOutcome {
    let a = cpu.get_v128(d.rn);
    let old = cpu.get_v128(d.rd);
    let sesz: u32 = 1 << d.size;
    let desz = sesz / 2;
    let dn: u32 = if d.scalar { 1 } else { 16 / sesz };
    let off: u32 = if d.scalar || !d.q { 0 } else { dn };
    let ebits = desz * 8;
    // Unsigned source only for UQXTN (opc4==4 && U).
    let signed_src = d.op != XtnOp::UqXtn;
    let mut r: u128 = if !d.scalar && d.q { old } else { 0 };
    for i in 0..dn {
        let av = get_elem(a, i, sesz);
        let x: i128 = if signed_src {
            sext128(av, sesz * 8)
        } else {
            av as i128
        };
        let res: i128 = match d.op {
            XtnOp::Xtn => x,
            XtnOp::SqXtn => clamp_signed(x, ebits),
            XtnOp::SqXtun | XtnOp::UqXtn => clamp_unsigned(x, ebits),
        };
        r = set_elem(r, off + i, desz, res as u64);
    }
    cpu.set_v128(d.rd, r);
    cpu.pc = cpu.pc.wrapping_add(4);
    NeonNarrowWideOutcome::Executed
}

/// Decode and, if this is an XTN-family word, execute it.
pub fn execute_xtn(cpu: &mut Cpu, insn: u32) -> NeonNarrowWideOutcome {
    match decode_xtn(insn) {
        Ok(None) => NeonNarrowWideOutcome::NotMatching,
        Err(NeonNarrowWideError::Undef) => NeonNarrowWideOutcome::Undef,
        Ok(Some(decoded)) => execute_decoded_xtn(cpu, &decoded),
    }
}

/// Combined entry point for this slice: shift-by-immediate rows first,
/// then the XTN family (the gates are disjoint).
pub fn execute_neon_narrow_wide(cpu: &mut Cpu, insn: u32) -> NeonNarrowWideOutcome {
    match execute_shift_imm(cpu, insn) {
        NeonNarrowWideOutcome::NotMatching => execute_xtn(cpu, insn),
        outcome => outcome,
    }
}
