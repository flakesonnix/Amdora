// Slice 21: ASIMD three-same logic ops (AND/BIC/ORR/ORN/EOR/BSL/BIT/BIF).
//
// C sources ported:
//   - src/interp.c:29-31  get_v128/set_v128 (lane 0 is the low 64 bits)
//   - src/interp.c:32-40  get_elem/set_elem (needed lane helpers, defined
//                         locally below; the logic ops themselves work on
//                         whole registers, so they are not used in the
//                         evaluation path itself)
//   - src/interp.c:360-365  ASIMD three-same header decode: detection
//                         ((insn>>24)&0x1F)==0x0E && bit21 && bit10, and
//                         Q=bit30, U=bit29, size=bits23-22, rm=bits20-16,
//                         opc=bits15-11, rn=bits9-5, rd=bits4-0,
//                         total=Q?16:8, esz=1<<size, n=total/esz
//   - src/interp.c:394-405  the `opc == 3` logic block
//   - src/tl.h:61-62      Cpu layout (x[31], sp, pc, N/Z/C/V, v[32][2])
//
// No extern "C" calls are needed in this slice: the ops are pure bitwise
// operations on u128 values (std only, no crates).
//
// TODO / preserved C quirks (do not "fix" without diverging from C):
//   - BSL/BIT/BIF: the C formulas are ported verbatim (see
//     eval_asimd_three_same_logic), including BIF's double assignment
//     (the `else` arm, then the `if (U && size == 3)` overwrite at
//     interp.c:403-404). They do NOT match the ARM ARM, where, with
//     a=Vn, b=Vm, old=Vd:
//       BSL = (old & a) | (~old & b)   (mask is the old destination)
//       BIT = (a & b) | (old & ~b)     (insert Vn where Vm is 1)
//       BIF = (a & ~b) | (old & b)     (insert Vn where Vm is 0)
//     In C, BIT already equals the architectural BIF, and BSL and
//     (final) BIF are the same expression, (a & b) | (~a & old).
//     Fix C first, then mirror the fix here.
//   - Q handling: for Q=0 the C code masks a, b and old to the low
//     64 bits before evaluating (interp.c:396-397) and masks the
//     result again on store (interp.c:405), so the upper 64 bits of
//     the destination are always zeroed, including for BSL/BIT/BIF
//     (where the old destination's upper half is discarded).
//   - `size`/`esz`/`n` play no element-size role in this block: the
//     ops are whole-register bitwise ops; (U, size) merely selects
//     which of the eight ops executes. `old` is read unconditionally
//     (interp.c:395) even for AND/BIC/ORR/ORN/EOR, which ignore it.
//   - Detection is the full three-same header, but this slice only
//     handles opc == 3. Other three-same encodings (FP opc >= 24 at
//     interp.c:366-393, integer opc at interp.c:407-445) report
//     NotMatching and leave `cpu` untouched; the caller must fall
//     through to those slices and only then to `undef`, exactly as
//     the C if-chain does. There is no Undef case here: all eight
//     (U, size) combinations are covered by the C block.
//   - Integration: deduplicate the locally defined Cpu / get_v128 /
//     set_v128 / get_elem / set_elem with the earlier slices; wire
//     Executed -> continue (pc already advanced, as `cpu.pc = next`
//     in C), NotMatching -> next decoder in the interp.c:361 chain.

/// Local mirror of the C `Cpu` struct (`tl.h:61`). Layout-compatible via
/// `#[repr(C)]`; replace with the shared definition when integrating.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
    /// `get_v128` (interp.c:30): vector register `r` as a `u128`; lane 0
    /// (`v[r][0]`) is the low 64 bits, as in the C `memcpy`.
    pub fn get_v128(&self, r: u32) -> u128 {
        let reg = &self.v[(r & 31) as usize];
        ((reg[1] as u128) << 64) | (reg[0] as u128)
    }

    /// `set_v128` (interp.c:31): store `v` into vector register `r`;
    /// the low 64 bits go to lane 0 (`v[r][0]`), as in the C `memcpy`.
    pub fn set_v128(&mut self, r: u32, v: u128) {
        let reg = &mut self.v[(r & 31) as usize];
        reg[0] = v as u64;
        reg[1] = (v >> 64) as u64;
    }
}

/// `get_elem` (interp.c:32-35): element `idx` of size `esz` bytes of the
/// 128-bit value `v` (lane 0 is the low bits). `esz` is 1, 2, 4 or 8 in
/// every C caller; `esz >= 8` yields the full 64-bit lane, `esz == 0`
/// yields a zero mask, and an out-of-range shift yields 0, as in C.
pub fn get_elem(v: u128, idx: u32, esz: u32) -> u64 {
    let sh = match idx.checked_mul(esz).and_then(|b| b.checked_mul(8)) {
        Some(s) => s,
        None => return 0,
    };
    if sh >= 128 {
        return 0;
    }
    let m: u64 = if esz >= 8 { u64::MAX } else { (1u64 << (esz * 8)) - 1 };
    ((v >> sh) as u64) & m
}

/// `set_elem` (interp.c:36-40): `v` with element `idx` of size `esz`
/// replaced by the (masked) `val`. As in C, `esz >= 8` masks to the
/// full 64-bit lane. Shifts of 128 or more are undefined behaviour in
/// C; here the value is returned unchanged instead.
pub fn set_elem(v: u128, idx: u32, esz: u32, val: u64) -> u128 {
    let sh = match idx.checked_mul(esz).and_then(|b| b.checked_mul(8)) {
        Some(s) => s,
        None => return v,
    };
    if sh >= 128 {
        return v;
    }
    let m: u64 = if esz >= 8 { u64::MAX } else { (1u64 << (esz * 8)) - 1 };
    let mask = ((m as u128) << sh);
    (v & !mask) | (((val & m) as u128) << sh)
}

/// The `opc` field value (bits 15-11) of the three-same logic ops.
pub const ASIMD_THREE_SAME_LOGIC_OPC: u32 = 3;

/// The eight ASIMD three-same logic operations, selected by `U`
/// (bit 29) and `size` (bits 23-22) — interp.c:398-404.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsimdLogicOp {
    /// `!U`, `size == 0`: `a & b`
    And,
    /// `!U`, `size == 1`: `a & ~b`
    Bic,
    /// `!U`, `size == 2`: `a | b`
    Orr,
    /// `!U`, `size == 3`: `a | ~b`
    Orn,
    /// `U`, `size == 0`: `a ^ b`
    Eor,
    /// `U`, `size == 1`: `(a & b) | (~a & old)` in C (see top TODO)
    Bsl,
    /// `U`, `size == 2`: `(a & ~b) | (old & b)` in C (see top TODO)
    Bit,
    /// `U`, `size == 3`: `(old & ~a) | (b & a)` in C (see top TODO)
    Bif,
}

impl AsimdLogicOp {
    /// Select the op from the C `U` flag and the 2-bit `size` field
    /// (interp.c:398-404). `size` is masked to two bits, as when the
    /// C code extracts it from the instruction.
    pub const fn from_u_size(u: bool, size: u32) -> Self {
        match (u, size & 3) {
            (false, 0) => AsimdLogicOp::And,
            (false, 1) => AsimdLogicOp::Bic,
            (false, 2) => AsimdLogicOp::Orr,
            (false, 3) => AsimdLogicOp::Orn,
            (true, 0) => AsimdLogicOp::Eor,
            (true, 1) => AsimdLogicOp::Bsl,
            (true, 2) => AsimdLogicOp::Bit,
            _ => AsimdLogicOp::Bif,
        }
    }
}

/// Q mask (interp.c:396): all 128 bits for `Q`, the low 64 bits else.
pub const fn asimd_logic_mask(q: bool) -> u128 {
    if q {
        u128::MAX
    } else {
        u64::MAX as u128
    }
}

/// A decoded ASIMD three-same logic instruction (`opc == 3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AsimdThreeSameLogicDecoded {
    /// Bit 30: 128-bit (true) or 64-bit (false) form.
    pub q: bool,
    /// Bit 29.
    pub u: bool,
    /// Bits 23-22, raw (also encoded in `op`).
    pub size: u32,
    /// Bits 20-16.
    pub rm: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
    /// Bits 15-11; always [`ASIMD_THREE_SAME_LOGIC_OPC`] here.
    pub opc: u32,
    /// `Q ? 16 : 8` (interp.c:365); unused by the logic ops.
    pub total: u32,
    /// `1 << size` (interp.c:365); unused by the logic ops.
    pub esz: u32,
    /// `total / esz` (interp.c:365); unused by the logic ops.
    pub n: u32,
    /// The operation selected by `(u, size)`.
    pub op: AsimdLogicOp,
}

/// Outcome of attempting one ASIMD three-same logic instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsimdThreeSameLogicOutcome {
    /// Executed; `cpu.pc` has advanced by 4.
    Executed,
    /// Not a three-same logic encoding (`opc != 3`, or not three-same
    /// at all); `cpu` is completely untouched, as in C fall-through.
    NotMatching,
}

/// Detection exactly as in C (interp.c:361):
/// `((insn >> 24) & 0x1F) == 0x0E && ((insn >> 21) & 1) && ((insn >> 10) & 1)`.
pub const fn is_asimd_three_same(insn: u32) -> bool {
    ((insn >> 24) & 0x1F) == 0x0E && ((insn >> 21) & 1) != 0 && ((insn >> 10) & 1) != 0
}

/// Decode an ASIMD three-same logic instruction. `None` if `insn` is
/// not three-same, or is three-same with `opc != 3` (the FP and
/// integer three-same slices own those encodings, interp.c:366-445).
pub fn decode_asimd_three_same_logic(insn: u32) -> Option<AsimdThreeSameLogicDecoded> {
    if !is_asimd_three_same(insn) {
        return None;
    }
    let opc = (insn >> 11) & 31;
    if opc != ASIMD_THREE_SAME_LOGIC_OPC {
        return None;
    }
    let q = ((insn >> 30) & 1) != 0;
    let u = ((insn >> 29) & 1) != 0;
    let size = (insn >> 22) & 3;
    let total: u32 = if q { 16 } else { 8 };
    let esz: u32 = 1 << size;
    Some(AsimdThreeSameLogicDecoded {
        q,
        u,
        size,
        rm: (insn >> 16) & 31,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
        opc,
        total,
        esz,
        n: total / esz,
        op: AsimdLogicOp::from_u_size(u, size),
    })
}

/// Evaluate one logic op on whole 128-bit registers, exactly as in
/// interp.c:394-405: `a`, `b` and `old` are masked to the Q width
/// first, the op is applied (with BIF's C double assignment kept
/// literal), and the result is masked again. `old` is the current
/// destination register, read by C even for ops that ignore it.
pub fn eval_asimd_three_same_logic(op: AsimdLogicOp, q: bool, a: u128, b: u128, old: u128) -> u128 {
    let mask = asimd_logic_mask(q);
    let a = a & mask;
    let b = b & mask;
    let old = old & mask;
    let mut r: u128 = 0;
    match op {
        AsimdLogicOp::And => r = a & b,
        AsimdLogicOp::Bic => r = a & !b,
        AsimdLogicOp::Orr => r = a | b,
        AsimdLogicOp::Orn => r = a | !b,
        AsimdLogicOp::Eor => r = a ^ b,
        AsimdLogicOp::Bsl => r = (a & b) | (!a & old),
        AsimdLogicOp::Bit => r = (a & !b) | (old & b),
        AsimdLogicOp::Bif => {
            // C `else` arm (interp.c:403), then overwritten by the
            // `if (U && size == 3)` arm (interp.c:404); kept literal.
            r = (a & b) | (!a & old);
            r = (old & !a) | (b & a);
        }
    }
    r & mask
}

/// Execute an already-decoded three-same logic instruction: read
/// `rn`/`rm`/`rd` into locals first (so `rd` may alias a source, as
/// in C), write `rd`, then set `pc = pc + 4` (wrapping, as C's
/// `uint64_t` arithmetic). No flags are touched, as in C.
pub fn execute_decoded_asimd_three_same_logic(
    cpu: &mut Cpu,
    decoded: &AsimdThreeSameLogicDecoded,
) -> AsimdThreeSameLogicOutcome {
    let next = cpu.pc.wrapping_add(4);
    let a = cpu.get_v128(decoded.rn);
    let b = cpu.get_v128(decoded.rm);
    let old = cpu.get_v128(decoded.rd);
    let r = eval_asimd_three_same_logic(decoded.op, decoded.q, a, b, old);
    cpu.set_v128(decoded.rd, r);
    cpu.pc = next;
    AsimdThreeSameLogicOutcome::Executed
}

/// Decode and, if this is a three-same logic instruction, execute
/// it. The `NotMatching` case leaves `cpu` completely untouched.
pub fn execute_asimd_three_same_logic(cpu: &mut Cpu, insn: u32) -> AsimdThreeSameLogicOutcome {
    match decode_asimd_three_same_logic(insn) {
        None => AsimdThreeSameLogicOutcome::NotMatching,
        Some(decoded) => execute_decoded_asimd_three_same_logic(cpu, &decoded),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Vector fixtures (a = Vn, b = Vm, old = Vd), lanes little-endian.
    const A: u128 = 0x0123_4567_89AB_CDEF_FEDC_BA98_7654_3210;
    const B: u128 = 0x0F0F_0F0F_FF00_FF00_AA55_AA55_AA55_AA55;
    const OLD: u128 = 0x5555_AAAA_5555_AAAA_3333_CCCC_3333_CCCC;

    fn encode(q: bool, u: bool, size: u32, rm: u32, rn: u32, rd: u32) -> u32 {
        ((q as u32) << 30)
            | ((u as u32) << 29)
            | (0x0E << 24)
            | ((size & 3) << 22)
            | (1 << 21)
            | ((rm & 31) << 16)
            | (ASIMD_THREE_SAME_LOGIC_OPC << 11)
            | (1 << 10)
            | ((rn & 31) << 5)
            | (rd & 31)
    }

    #[test]
    fn eval_all_ops_q1_matches_c() {
        // Expected values computed from the C block (interp.c:398-404).
        assert_eq!(eval_asimd_three_same_logic(AsimdLogicOp::And, true, A, B, OLD), 0x0103_0507_8900_CD00_AA54_AA10_2254_2210);
        assert_eq!(eval_asimd_three_same_logic(AsimdLogicOp::Bic, true, A, B, OLD), 0x0020_4060_00AB_00EF_5488_1088_5400_1000);
        assert_eq!(eval_asimd_three_same_logic(AsimdLogicOp::Orr, true, A, B, OLD), 0x0F2F_4F6F_FFAB_FFEF_FEDD_BADD_FE55_BA55);
        assert_eq!(eval_asimd_three_same_logic(AsimdLogicOp::Orn, true, A, B, OLD), 0xF1F3_F5F7_89FF_CDFF_FFFE_FFBA_77FE_77BA);
        assert_eq!(eval_asimd_three_same_logic(AsimdLogicOp::Eor, true, A, B, OLD), 0x0E2C_4A68_76AB_32EF_5489_10CD_DC01_9845);
        // C BSL and (final) BIF coincide; C BIT differs from both.
        assert_eq!(eval_asimd_three_same_logic(AsimdLogicOp::Bsl, true, A, B, OLD), 0x5557_AF8F_DD54_EF00_AB77_EE54_2377_EEDC);
        assert_eq!(eval_asimd_three_same_logic(AsimdLogicOp::Bit, true, A, B, OLD), 0x0525_4A6A_55AB_AAEF_7699_98CC_7611_9844);
        assert_eq!(eval_asimd_three_same_logic(AsimdLogicOp::Bif, true, A, B, OLD), 0x5557_AF8F_DD54_EF00_AB77_EE54_2377_EEDC);
    }

    #[test]
    fn eval_q0_masks_operands_and_result() {
        // Low 64 bits only; upper halves of a/b/old (here all junk)
        // must not leak into the result, which must have them zeroed.
        assert_eq!(eval_asimd_three_same_logic(AsimdLogicOp::Bsl, false, A, B, OLD), 0xAB77_EE54_2377_EEDC);
        assert_eq!(eval_asimd_three_same_logic(AsimdLogicOp::Orn, false, A, B, OLD), 0xFFFE_FFBA_77FE_77BA);
        assert_eq!(eval_asimd_three_same_logic(AsimdLogicOp::And, false, A, B, OLD), 0xAA54_AA10_2254_2210);
    }

    #[test]
    fn decode_fields() {
        let d = decode_asimd_three_same_logic(encode(true, false, 1, 4, 5, 6)).unwrap();
        assert_eq!(d.op, AsimdLogicOp::Bic);
        assert!(d.q && !d.u);
        assert_eq!((d.size, d.rm, d.rn, d.rd, d.opc), (1, 4, 5, 6, 3));
        assert_eq!((d.total, d.esz, d.n), (16, 2, 8));
        let d0 = decode_asimd_three_same_logic(encode(false, true, 3, 0, 0, 0)).unwrap();
        assert_eq!(d0.op, AsimdLogicOp::Bif);
        assert_eq!((d0.total, d0.esz, d0.n), (8, 8, 1));
    }

    #[test]
    fn execute_q0_zeroes_upper_and_advances_pc() {
        let mut cpu = Cpu { pc: 0x1000, ..Default::default() };
        cpu.set_v128(1, A); // rn
        cpu.set_v128(2, B); // rm
        cpu.set_v128(3, OLD); // rd (old destination)
        let insn = encode(false, true, 1, 2, 1, 3); // BSL (C form), Q=0
        assert_eq!(execute_asimd_three_same_logic(&mut cpu, insn), AsimdThreeSameLogicOutcome::Executed);
        assert_eq!(cpu.get_v128(3), 0xAB77_EE54_2377_EEDC);
        assert_eq!(cpu.v[3][1], 0);
        assert_eq!(cpu.pc, 0x1004);
        assert_eq!(cpu.get_v128(1), A);
        assert_eq!(cpu.get_v128(2), B);
    }

    #[test]
    fn execute_rd_aliases_rn() {
        let mut cpu = Cpu::default();
        cpu.set_v128(1, A);
        cpu.set_v128(2, B);
        // BIC V1, V1, V2: reads happen before the write, as in C.
        let insn = encode(true, false, 1, 2, 1, 1);
        execute_asimd_three_same_logic(&mut cpu, insn);
        assert_eq!(cpu.get_v128(1), A & !B);
        assert_eq!(cpu.get_v128(2), B);
    }

    #[test]
    fn not_matching_leaves_cpu_untouched() {
        let mut cpu = Cpu { pc: 0x2000, ..Default::default() };
        cpu.set_v128(1, A);
        let before = cpu;
        // Three-same header but opc=26 (FP slice), and a non-ASIMD word.
        let fp = (0x0E << 24) | (1 << 21) | (1 << 10) | (26 << 11) | (2 << 16) | (1 << 5) | 3;
        assert_eq!(execute_asimd_three_same_logic(&mut cpu, fp), AsimdThreeSameLogicOutcome::NotMatching);
        assert_eq!(execute_asimd_three_same_logic(&mut cpu, 0x0000_0000), AsimdThreeSameLogicOutcome::NotMatching);
        assert_eq!(cpu, before);
    }

    #[test]
    fn lane_helpers_roundtrip() {
        let mut cpu = Cpu::default();
        cpu.v[3] = [0x0123_4567_89AB_CDEF, 0xFEDC_BA98_7654_3210];
        assert_eq!(cpu.get_v128(3), 0xFEDC_BA98_7654_3210_0123_4567_89AB_CDEF);
        cpu.set_v128(3, 0x0000_1111_2222_3333_4444_5555_6666_7777);
        assert_eq!(cpu.v[3], [0x4444_5555_6666_7777, 0x0000_1111_2222_3333]);

        let v = set_elem(set_elem(0, 0, 8, 0x1122_3344_5566_7788), 1, 2, 0xBEEF);
        assert_eq!(get_elem(v, 1, 2), 0xBEEF);
        assert_eq!(get_elem(v, 0, 8), 0x1122_3344_BEEF_7788);
        assert_eq!(get_elem(v, 8, 8), 0);
        // idx 16 at esz 2 shifts by 256 bits: unchanged (see set_elem).
        assert_eq!(set_elem(v, 16, 2, 0xFFFF), v);
    }
}
