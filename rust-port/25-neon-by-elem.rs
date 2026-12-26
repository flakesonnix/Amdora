// Slice 25: ASIMD vector x scalar (by-element) MLA/MLS/SMLAL/UMLAL/SMLSL/UMLSL.
//
// C sources ported / checked:
//   - src/interp.c:29-40: get_v128/set_v128/get_elem/set_elem (lane 0 = low bits).
//   - src/tl.h:35 (sext), src/tl.h:61 (Cpu layout, mirrored locally below).
//   - src/interp.c:450-471: three-different (long) block -- analogue for the
//     widening forms (Q selects source half, U is signedness, snapshot sources).
//   - src/interp.c:615,683: the 0x0F shift-by-immediate / modified-immediate
//     blocks; both require bit 10 == 1, so they are disjoint from this slice.
// Spec ported: agents-next/16-simd-mla-elem.md SS0-6 (encodings SS1-3,
// semantics S4, fall-through rules S5, insertion point S6).
//
// C coverage: NONE. interp.c has no by-element MLA/MLS/MLAL/MLSL block; words
// in this space fall past the bit10==1 blocks at lines 615/683 to `undef:`
// (line 1154). Everything claimed below is therefore implemented per spec.
// Deviations (only these):
//   - No `goto undef` equivalent for non-claimed rows in the 0x0F/bit10==0
//     guard space: decode returns None / execute returns NotMatching and the
//     caller falls through (spec S5), leaving MUL/SQDMULH/dot/FP by-element
//     neighbours to sibling slices. There is no Undef outcome: every claimed
//     encoding is valid (index/Rm ranges are encoding-inherent, spec S2.2).
//   - Guard also requires bit 31 == 0 (the leading 0 in the S2.1 layout; the
//     S6 sketch omitted it). All S3 samples have bit 31 == 0.
//   - Spec S7 vector 6 (`umlsl2`, upper lanes 10,-20,30,-40, Vm=3) lists the
//     signed-operand results [-30,60,-90,120]; SS2.3/4 define U=1 as
//     zero-extending, which gives [-30,-196548,-90,-196488] (mod 2^32). The
//     S2.3/4 semantics are implemented; those lanes are the `smlsl2` results.
//   - get_v128/set_v128 combine cpu.v[r][0]/[1] as low/high u64 halves instead
//     of C's memcpy into unsigned __int128; identical on the little-endian
//     hosts the C targets. Wrapping/i128 arithmetic mirrors C's modular lane
//     semantics without debug-build overflow panics.
// TODO: integrate into run_interp dispatch immediately after the
// three-different block (interp.c ending line 471, before the two-reg-misc
// block at line 472), advancing pc by 4 on Executed; deduplicate the local
// Cpu and lane helpers with the other rust-port slices when they are merged.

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

/// `get_elem` (interp.c:32): lane `idx` of `v` at `esz` bytes per lane,
/// zero-extended. Lane 0 is the low lane; out-of-range lanes read as 0.
pub fn get_elem(v: u128, idx: u32, esz: u32) -> u64 {
    let sh = idx as u64 * esz as u64 * 8;
    if sh >= 128 {
        return 0;
    }
    let mask = lane_mask(esz);
    ((v >> sh as u32) as u64) & mask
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

fn lane_mask(esz: u32) -> u64 {
    if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    }
}

/// `sext` (tl.h:35): sign-extend the low `bits` of `v` to `i64`.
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

/// Source element size from `size` bits 23-22: `01` = H, `10` = S (spec S2.3).
/// There are no B (`00`) or D (`11`) integer by-element forms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByElemSize {
    Half,
    Word,
}

impl ByElemSize {
    /// Source lane size in bytes: H = 2, S = 4.
    pub const fn bytes(self) -> u32 {
        match self {
            ByElemSize::Half => 2,
            ByElemSize::Word => 4,
        }
    }
}

/// The operation selected by `U` (bit 29) and `opc` (bits 15-12), spec S2.3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByElemOp {
    /// U=1, opc=0000: `Vd[i] += Vn[i] * Vm[idx]`, same-size lanes.
    Mla,
    /// U=1, opc=0100: `Vd[i] -= Vn[i] * Vm[idx]`, same-size lanes.
    Mls,
    /// U=0, opc=0010: widening signed multiply-accumulate (H->S, S->D).
    Smlal,
    /// U=1, opc=0010: widening unsigned multiply-accumulate (H->S, S->D).
    Umlal,
    /// U=0, opc=0110: widening signed multiply-subtract-accumulate.
    Smlsl,
    /// U=1, opc=0110: widening unsigned multiply-subtract-accumulate.
    Umlsl,
}

impl ByElemOp {
    /// True for the widening (long) forms SMLAL/UMLAL/SMLSL/UMLSL.
    pub const fn is_long(self) -> bool {
        match self {
            ByElemOp::Smlal | ByElemOp::Umlal | ByElemOp::Smlsl | ByElemOp::Umlsl => true,
            ByElemOp::Mla | ByElemOp::Mls => false,
        }
    }

    /// True for the subtracting forms MLS/SMLSL/UMLSL.
    pub const fn is_subtract(self) -> bool {
        match self {
            ByElemOp::Mls | ByElemOp::Smlsl | ByElemOp::Umlsl => true,
            ByElemOp::Mla | ByElemOp::Smlal | ByElemOp::Umlal => false,
        }
    }
}

/// A decoded ASIMD by-element multiply-accumulate instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByElemDecoded {
    pub op: ByElemOp,
    /// Bit 30. MLA/MLS: destination width. Long forms: source half
    /// (Q=0 low `SMLAL`, Q=1 upper `SMLAL2`).
    pub q: bool,
    /// Bit 29. Part of the opcode for MLA/MLS (always 1); signedness
    /// for the long forms (0 signed, 1 unsigned).
    pub u: bool,
    /// Source element size (H or S).
    pub size: ByElemSize,
    /// Lane index into the full 128-bit `Vm` (spec S2.2).
    pub idx: u32,
    /// Bits 19-16 for H (Vm in V0..V15); full bits 20-16 for S (V0..V31).
    pub rm: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

/// Outcome of attempting one by-element instruction against the interpreter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByElemOutcome {
    /// Not a claimed row (spec S2.3): `cpu` untouched, caller falls through
    /// to the next dispatch block (spec S5) -- never `undef` from here.
    NotMatching,
    /// Executed; `cpu.pc` has advanced by 4.
    Executed,
}

/// Guard for the vector x scalar space (spec S2.1/S6): bit 31 == 0,
/// bits 28-24 == 01111, bit 10 == 0. This claims the whole space for
/// inspection; `decode_asimd_by_elem` claims only the S2.3 rows within it.
pub const fn is_asimd_by_elem_space(insn: u32) -> bool {
    (insn >> 31) == 0 && ((insn >> 24) & 0x1F) == 0x0F && ((insn >> 10) & 1) == 0
}

/// Decode an ASIMD by-element MLA/MLS/MLAL/MLSL instruction.
///
/// `None` for everything not claimed: words outside the guard space and
/// sibling rows inside it (MUL, SQDMULH, dot products, FP by-element, ...).
pub fn decode_asimd_by_elem(insn: u32) -> Option<ByElemDecoded> {
    if !is_asimd_by_elem_space(insn) {
        return None;
    }
    let q = ((insn >> 30) & 1) != 0;
    let u = ((insn >> 29) & 1) != 0;
    let opc = (insn >> 12) & 0xF;
    let size = match (insn >> 22) & 3 {
        1 => ByElemSize::Half,
        2 => ByElemSize::Word,
        _ => return None,
    };
    // Index/Rm split (spec S2.2): H puts index bit 0 in bit 20, leaving
    // Rm in bits 19-16; S puts Rm bit 4 in bit 20.
    let (idx, rm) = match size {
        ByElemSize::Half => {
            let idx = (((insn >> 11) & 1) << 2) | (((insn >> 21) & 1) << 1) | ((insn >> 20) & 1);
            (idx, (insn >> 16) & 0xF)
        }
        ByElemSize::Word => {
            let idx = (((insn >> 11) & 1) << 1) | ((insn >> 21) & 1);
            (idx, (insn >> 16) & 0x1F)
        }
    };
    let op = match (u, opc) {
        (true, 0) => ByElemOp::Mla,
        (true, 4) => ByElemOp::Mls,
        (false, 2) => ByElemOp::Smlal,
        (true, 2) => ByElemOp::Umlal,
        (false, 6) => ByElemOp::Smlsl,
        (true, 6) => ByElemOp::Umlsl,
        _ => return None,
    };
    Some(ByElemDecoded {
        op,
        q,
        u,
        size,
        idx,
        rm,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    })
}

/// Execute an already-decoded by-element instruction (spec S4): snapshot
/// `Vn`, `Vm` and the old `Vd` before writing anything, so `Rd` may alias
/// `Rn` or `Rm`. No flags are set. Sets `pc = pc + 4` (wrapping).
pub fn execute_decoded_asimd_by_elem(cpu: &mut Cpu, decoded: &ByElemDecoded) -> ByElemOutcome {
    let next = cpu.pc.wrapping_add(4);
    let esz = decoded.size.bytes();
    let a = cpu.get_v128(decoded.rn);
    let b = cpu.get_v128(decoded.rm);
    let old = cpu.get_v128(decoded.rd);
    let s = get_elem(b, decoded.idx, esz);
    let mut r = if decoded.op.is_long() { old } else { 0 };
    if decoded.op.is_long() {
        // Widening: esize 2 -> dest 4 (.4S) or 4 -> 8 (.2D); Q picks the half.
        let desz = esz * 2;
        let dn = 16 / desz;
        let off = if decoded.q { dn } else { 0 };
        let ss: i128 = if decoded.u {
            s as i128
        } else {
            sext(s, esz * 8) as i128
        };
        for i in 0..dn {
            let av = get_elem(a, off + i, esz);
            let sa: i128 = if decoded.u {
                av as i128
            } else {
                sext(av, esz * 8) as i128
            };
            let ov = get_elem(old, i, desz) as i128;
            let rr = if decoded.op.is_subtract() {
                ov - sa * ss
            } else {
                ov + sa * ss
            };
            r = set_elem(r, i, desz, rr as u64);
        }
    } else {
        // Same-size accumulate; r starts at 0, so Q=0 zeroes bits [127:64].
        let n = (if decoded.q { 16 } else { 8 }) / esz;
        for i in 0..n {
            let prod = get_elem(a, i, esz).wrapping_mul(s);
            let ov = get_elem(old, i, esz);
            let res = if decoded.op.is_subtract() {
                ov.wrapping_sub(prod)
            } else {
                ov.wrapping_add(prod)
            };
            r = set_elem(r, i, esz, res);
        }
    }
    cpu.set_v128(decoded.rd, r);
    cpu.pc = next;
    ByElemOutcome::Executed
}

/// Decode and, if this is a claimed by-element row, execute it. Any other
/// word leaves `cpu` completely untouched (fall-through, spec S5).
pub fn execute_asimd_by_elem(cpu: &mut Cpu, insn: u32) -> ByElemOutcome {
    match decode_asimd_by_elem(insn) {
        Some(decoded) => execute_decoded_asimd_by_elem(cpu, &decoded),
        None => ByElemOutcome::NotMatching,
    }
}
