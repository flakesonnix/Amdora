//! Slice 34 — NEON copy: DUP / INS / SMOV / UMOV.
//!
//! C sources ported:
//! - `src/interp.c:584-592` — scalar INS block
//!   (`((insn >> 24) & 0x1F) == 0x1E && ((insn >> 21) & 1) == 0 &&
//!   ((insn >> 10) & 63) == 1`): "mov s/d, v[lane]". One element of
//!   `Vn` becomes the low element of `Vd`, all other bits zeroed. This
//!   is also the scalar DUP (element) encoding (same word).
//! - `src/interp.c:593-614` — vector copy block
//!   (`((insn >> 24) & 0x1F) == 0x0E && ((insn >> 21) & 1) == 0 &&
//!   ((insn >> 10) & 1)`): `sub = (insn >> 12) & 0xF` selects
//!   DUP from GP (0), INS from GP (1), SMOV (2), UMOV (3); anything
//!   else is `undef` in C.
//! - `src/interp.c:29-40` — `get_v128` / `set_v128` / `get_elem` /
//!   `set_elem` (lane 0 is the low bits), reimplemented locally below.
//! - `src/interp.c:5-6` — `get_reg` / `set_reg` (SMOV/UMOV write with
//!   `use_sp == 0`, so register 31 is XZR and the write is discarded).
//! - `src/tl.h:35` — `sext`, used by SMOV.
//! - `src/tl.h:61` — `Cpu` layout, reproduced locally as `Cpu` below.
//! - `src/interp.c:1154-1156` — the `undef:` label (diagnostic +
//!   exit 126, `pc` not advanced); this slice only reports
//!   [`NeonDupInsStep::Undef`] and leaves the CPU untouched.
//!
//! No `extern "C"` declarations are needed by this slice: it touches
//! only `Cpu` register state. Only `std` is used.
//!
//! Deviations from C (architectural forms C misdecodes or misses;
//! everything else follows C exactly):
//! - DUP (element): C's vector block keys only on `sub` (bits 15-12)
//!   and ignores bit 11, so `sub == 0` conflates DUP (element)
//!   (bit 11 = 0, U = 0, source is a lane of `Vn`) with DUP (GP)
//!   (bit 11 = 1, source is `Rn`). C splats `cpu.x[rn]` for both.
//!   This port distinguishes them: bits 15-11 == 0 splats the
//!   `Vn` lane, bits 15-11 == 1 splats the GP register as in C.
//! - INS (element), vector: C has no correct arm for this form. It
//!   ignores U (bit 29), so depending on the source-lane field most
//!   INS (element) words either go to `undef` (`sub > 3`) or are
//!   misdecoded as DUP (GP) / INS (GP) / SMOV / UMOV. This port implements
//!   U = 1 correctly: destination lane from `imm5`, source lane
//!   from bits 15-11 (see [`decode_vector_copy`]), source register
//!   `Rn`, other destination lanes preserved as in C's INS (GP).
//! - Reserved vector combinations U = 0, bit 11 = 0, `sub` in
//!   1..=3 are `Undef` here. C treated any `sub` in 1..=3 as a GP
//!   form regardless of bit 11; the assembler never emits these.
//! - `set_elem` with a lane shift >= 128: undefined behaviour in C
//!   (`unsigned __int128` shift overflow); here the value is kept
//!   unchanged, matching the other NEON slices. Such lanes never
//!   arise from assembler encodings handled here.
//!
//! TODOs (verify before changing behaviour):
//! - Wire into `run_interp` dispatch at the C insertion point:
//!   after the ZIP/UZP/TRN block (`interp.c:568-583`) and before the
//!   ASIMD shift-by-immediate block (`interp.c:615`). The scalar
//!   guard (584) runs before the vector guard (593) in C; the two
//!   guards are disjoint (bits 28-24 are `0x1E` vs `0x0E`), so the
//!   order does not affect the result.
//! - Deduplicate the local `Cpu`, `sext`, `get_reg`/`set_reg` and
//!   lane helpers with the other rust-port slices when merging.
//! - GP source register 31 for DUP (GP) / INS (GP): C reads
//!   `cpu.x[rn]` directly rather than via `get_reg`. With `rn == 31`
//!   that reads the word after `x[30]` in the C struct, i.e. `sp`.
//!   [`gp_source_direct`] preserves that layout read (architecturally
//!   register 31 should read as XZR, 0); audit before "fixing".
//! - Bit 31 is tested by neither C guard and is ignored here too.
//!   Architecturally these classes have bit 31 = 0; decide at
//!   integration time whether a bit-31 word could reach this block
//!   without an earlier block claiming it.
//! - `Q` (bit 30) is only used as in C: it selects the splat total
//!   (16 vs 8 bytes) for DUP, and is otherwise ignored. SMOV/UMOV
//!   destination width follows the element size (`esz == 8` writes
//!   a 64-bit register, otherwise 32-bit), exactly as C. INS forms
//!   preserve all untouched lanes of the full 128-bit destination,
//!   including above the `Q` width, as C's `set_elem` on the whole
//!   `get_v128(rd)` does; confirm against the ARM ARM for Q = 0.
//! - Lane indexes are not range-checked against `Q`/`esz`, as in C:
//!   `get_elem` returns 0 at shift >= 128 and `set_elem` (above)
//!   keeps the destination unchanged there.
//! - `pc` advances by wrapping_add(4), mirroring C `next = pc + 4`
//!   for `uint64_t`. If the integrator already computed `next`,
//!   adapt [`try_exec_neon_dup_ins`] to take it instead.

/// CPU state, layout-compatible with `Cpu` in `src/tl.h:61`:
/// `x[31]`, `sp`, `pc`, flags `N,Z,C,V`, then `v[32][2]`.
/// Only `x`/`sp`/`pc`/`v` are touched by this slice.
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
    /// C `V` flag (`V` in C, to avoid clashing with the vector file).
    pub v_flag: bool,
    /// C `v`: SIMD registers as two little-endian `u64` limbs (lane 0 low).
    pub v: [[u64; 2]; 32],
}

impl Cpu {
    /// Port of `get_reg(r, sf, use_sp)` (`interp.c:5`).
    /// Register 31 reads as `sp` when `use_sp`, otherwise as XZR (0);
    /// 32-bit reads zero-extend the low word. Kept alongside
    /// `set_reg` for shared-helper parity; this slice's GP sources
    /// use [`gp_source_direct`] to mirror C's direct `cpu.x[rn]` read.
    #[allow(dead_code)]
    pub fn get_reg(&self, r: u32, sf: bool, use_sp: bool) -> u64 {
        if r == 31 {
            return if use_sp { self.sp } else { 0 };
        }
        let value = self.x[r as usize];
        if sf { value } else { value & 0xFFFF_FFFF }
    }

    /// Port of `set_reg(r, sf, use_sp, v)` (`interp.c:6`).
    /// Register 31 writes `sp` only when `use_sp`, otherwise the write
    /// is discarded (XZR); 32-bit writes zero-extend.
    pub fn set_reg(&mut self, r: u32, sf: bool, use_sp: bool, v: u64) {
        if r == 31 {
            if use_sp {
                self.sp = v;
            }
            return;
        }
        self.x[r as usize] = if sf { v } else { v & 0xFFFF_FFFF };
    }

    /// `get_v128(r)`: vector register `r` as a `u128`, lane 0 low.
    /// C gathers it with `memcpy` from `cpu.v[r]`; combining the
    /// `[lo, hi]` words gives the same value.
    pub fn get_v128(&self, r: u32) -> u128 {
        let words = self.v[(r & 31) as usize];
        (words[0] as u128) | ((words[1] as u128) << 64)
    }

    /// `set_v128(r, val)`: write all 128 bits of vector register `r`.
    pub fn set_v128(&mut self, r: u32, val: u128) {
        let r = (r & 31) as usize;
        self.v[r][0] = val as u64;
        self.v[r][1] = (val >> 64) as u64;
    }
}

/// Port of `sext(v, bits)` (`src/tl.h:35`). `bits == 0` is UB in C
/// (shift by -1) and unreachable here; it returns 0 instead of
/// panicking. Callers pass `get_elem`-masked values.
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

fn lane_mask(esz: u32) -> u64 {
    if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    }
}

/// `get_elem(v, idx, esz)` (`interp.c:32-35`): lane `idx` of `esz`
/// bytes from a 128-bit register value, zero-extended. Lane 0 is the
/// low lane; a shift >= 128 reads as 0, exactly as in C.
pub fn get_elem(v: u128, idx: u32, esz: u32) -> u64 {
    let sh = idx as u64 * esz as u64 * 8;
    if sh >= 128 {
        return 0;
    }
    ((v >> sh as u32) as u64) & lane_mask(esz)
}

/// `set_elem(v, idx, esz, val)` (`interp.c:36-40`): `v` with lane
/// `idx` replaced by the low `esz` bytes of `val`. A shift >= 128 is
/// UB in C; the value is kept unchanged here (see module deviations).
pub fn set_elem(v: u128, idx: u32, esz: u32, val: u64) -> u128 {
    let sh = idx as u64 * esz as u64 * 8;
    if sh >= 128 {
        return v;
    }
    let mask = (lane_mask(esz) as u128) << sh as u32;
    (v & !mask) | (((val & lane_mask(esz)) as u128) << sh as u32)
}

/// Decodes an `imm5` lane/size field exactly as both C blocks do:
/// `p` is the position of the lowest set bit, `esz = 1 << p` bytes
/// and `idx = imm5 >> (p + 1)`. Returns `None` where C goes to
/// `undef`: `imm5 == 0` (C loop ends at `p == 5`) or `p >= 4`
/// (vector block `p >= 4`, scalar block `p > 3` — the same bound).
pub fn decode_imm5(imm5: u32) -> Option<(u32, u32)> {
    if imm5 == 0 {
        return None;
    }
    let p = imm5.trailing_zeros();
    if p >= 4 {
        return None;
    }
    Some((1u32 << p, imm5 >> (p + 1)))
}

/// Splat `value` into every `esz`-byte lane of a `total`-byte
/// (8 or 16) vector: the loop of the C DUP arms with `r = 0` first,
/// so bytes at or above `total` are zero.
pub fn splat(value: u64, esz: u32, total: u32) -> u128 {
    let mut r: u128 = 0;
    for i in 0..total / esz {
        r = set_elem(r, i, esz, value);
    }
    r
}

/// DUP (element) core: splat lane `src_idx` of `src` into all lanes
/// of a `total`-byte vector.
pub fn dup_from_element(src: u128, src_idx: u32, esz: u32, total: u32) -> u128 {
    splat(get_elem(src, src_idx, esz), esz, total)
}

/// INS (element) core: lane `src_idx` of `src` into lane `dest_idx`
/// of `old_dest`, all other lanes preserved (as C's INS (GP) arm).
pub fn ins_element(old_dest: u128, src: u128, src_idx: u32, dest_idx: u32, esz: u32) -> u128 {
    let value = get_elem(src, src_idx, esz);
    set_elem(old_dest, dest_idx, esz, value)
}

/// SMOV/UMOV core value: lane `idx` of `vec`, sign-extended from
/// `esz` bytes when `sign_extend` (SMOV), zero-extended otherwise
/// (UMOV; `get_elem` already masked the lane). Mirrors the C
/// `res` computation; the caller's `set_reg` applies the width.
pub fn element_to_gp(vec: u128, idx: u32, esz: u32, sign_extend: bool) -> u64 {
    let av = get_elem(vec, idx, esz);
    if sign_extend {
        sext(av, esz * 8) as u64
    } else {
        av
    }
}

/// GP source for DUP (GP) / INS (GP), mirroring C's direct
/// `cpu.x[rn]` read (truncated to 32 bits when `esz < 8`, exactly as
/// the C ternary `(esz==8) ? cpu.x[rn] : (uint32_t)cpu.x[rn]`).
/// Register 31 therefore reads layout-adjacent `sp`, not XZR; see
/// the module TODO. This must be read before any destination write.
pub fn gp_source_direct(cpu: &Cpu, rn: u32, esz: u32) -> u64 {
    let raw = if rn == 31 { cpu.sp } else { cpu.x[rn as usize] };
    if esz == 8 { raw } else { raw & 0xFFFF_FFFF }
}

/// Operation selected by a NEON copy encoding in this slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeonDupInsOp {
    /// Vector DUP (element): splat a lane of `Vn` into `Vd`.
    DupElement,
    /// Vector DUP (GP): splat `Rn` into all lanes of `Vd`.
    DupGp,
    /// Vector INS (element): lane of `Vn` into a lane of `Vd`.
    InsElement,
    /// Vector INS (GP): `Rn` into a lane of `Vd` (C `sub == 1`).
    InsGp,
    /// SMOV (element): sign-extended lane of `Vn` into `Rd` (GP).
    Smov,
    /// UMOV (element): zero-extended lane of `Vn` into `Rd` (GP).
    Umov,
    /// Scalar INS (element) (also scalar DUP/MOV element encoding):
    /// lane of `Vn` into the low lane of `Vd`, rest zeroed.
    ScalarInsElement,
}

/// Decoded fields of one NEON copy instruction, as extracted in C.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeonDupInsInsn {
    pub op: NeonDupInsOp,
    /// Q bit (30). Only DUP uses it (splat total 16 vs 8 bytes).
    pub q: bool,
    /// U bit (29). Selects INS (element) in the vector block.
    pub u: bool,
    /// Element size in bytes (1, 2, 4 or 8), from `imm5`.
    pub esz: u32,
    /// Lane from `imm5`: the source lane, except for INS (element)
    /// and INS (GP) where it is the destination lane.
    pub lane: u32,
    /// Source lane for INS (element), decoded from bits 15-11;
    /// equal to `lane` for every other operation.
    pub src_lane: u32,
    /// Bits 9-5: vector source register, or GP source for
    /// DUP (GP) / INS (GP).
    pub rn: u32,
    /// Bits 4-0: vector destination, or GP destination for
    /// SMOV/UMOV.
    pub rd: u32,
}

/// C scalar guard (`interp.c:584`): bits 28-24 are `0x1E`, bit 21 is
/// 0 and bits 15-10 are exactly 1. Bit 31, Q and U are not tested.
pub fn matches_scalar_ins(insn: u32) -> bool {
    ((insn >> 24) & 0x1F) == 0x1E && ((insn >> 21) & 1) == 0 && ((insn >> 10) & 0x3F) == 1
}

/// C vector-copy guard (`interp.c:593`): bits 28-24 are `0x0E`,
/// bit 21 is 0 and bit 10 is 1. Bit 31 is not tested.
pub fn matches_vector_copy(insn: u32) -> bool {
    ((insn >> 24) & 0x1F) == 0x0E && ((insn >> 21) & 1) == 0 && ((insn >> 10) & 1) == 1
}

/// Decodes the scalar INS block (`interp.c:584-592`). Returns `None`
/// if the guard does not match or C would go to `undef` (`p > 3`).
pub fn decode_scalar_ins(insn: u32) -> Option<NeonDupInsInsn> {
    if !matches_scalar_ins(insn) {
        return None;
    }
    let imm5 = (insn >> 16) & 31;
    let (esz, lane) = decode_imm5(imm5)?;
    Some(NeonDupInsInsn {
        op: NeonDupInsOp::ScalarInsElement,
        q: (insn >> 30) & 1 == 1,
        u: (insn >> 29) & 1 == 1,
        esz,
        lane,
        src_lane: lane,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    })
}

/// Decodes the vector copy block (`interp.c:593-614`), with the
/// element forms distinguished as described in the module docs:
/// U = 1 is INS (element); with U = 0, bits 15-11 select
/// DUP (element) (`00000`), DUP (GP) (`00001`), INS (GP) (`00011`),
/// SMOV (`00101`) and UMOV (`00111`). For INS (element) the source
/// lane is the bits 15-11 field shifted right by `p` (the log2 of
/// the element size from `imm5`): encodings carry
/// `src_lane << p` there (0 for lane 0). Returns `None` if the
/// guard does not match or the encoding is `undef` (bad `imm5`, or
/// an unlisted/reserved opcode), matching C's `goto undef` cases.
pub fn decode_vector_copy(insn: u32) -> Option<NeonDupInsInsn> {
    if !matches_vector_copy(insn) {
        return None;
    }
    let q = (insn >> 30) & 1 == 1;
    let u = (insn >> 29) & 1 == 1;
    let imm5 = (insn >> 16) & 31;
    let (esz, lane) = decode_imm5(imm5)?;
    let sub = (insn >> 12) & 0xF;
    let op5 = (insn >> 11) & 0x1F;
    let rn = (insn >> 5) & 31;
    let rd = insn & 31;

    let (op, src_lane) = if u {
        let p = esz.trailing_zeros();
        (NeonDupInsOp::InsElement, op5 >> p)
    } else {
        let op = match (sub, (insn >> 11) & 1) {
            (0, 0) => NeonDupInsOp::DupElement,
            (0, 1) => NeonDupInsOp::DupGp,
            (1, 1) => NeonDupInsOp::InsGp,
            (2, 1) => NeonDupInsOp::Smov,
            (3, 1) => NeonDupInsOp::Umov,
            _ => return None,
        };
        (op, lane)
    };

    Some(NeonDupInsInsn {
        op,
        q,
        u,
        esz,
        lane,
        src_lane,
        rn,
        rd,
    })
}

/// Executes one already-decoded instruction: register writes only,
/// no `pc` advance (see [`try_exec_neon_dup_ins`]). Sources are
/// read before the destination is written, so `Rd == Rn` behaves
/// as in C (snapshot semantics).
pub fn exec_neon_dup_ins(cpu: &mut Cpu, decoded: NeonDupInsInsn) {
    let total = if decoded.q { 16 } else { 8 };
    match decoded.op {
        NeonDupInsOp::DupElement => {
            let src = cpu.get_v128(decoded.rn);
            let r = dup_from_element(src, decoded.lane, decoded.esz, total);
            cpu.set_v128(decoded.rd, r);
        }
        NeonDupInsOp::DupGp => {
            let value = gp_source_direct(cpu, decoded.rn, decoded.esz);
            cpu.set_v128(decoded.rd, splat(value, decoded.esz, total));
        }
        NeonDupInsOp::InsElement => {
            let src = cpu.get_v128(decoded.rn);
            let old = cpu.get_v128(decoded.rd);
            let r = ins_element(old, src, decoded.src_lane, decoded.lane, decoded.esz);
            cpu.set_v128(decoded.rd, r);
        }
        NeonDupInsOp::InsGp => {
            let value = gp_source_direct(cpu, decoded.rn, decoded.esz);
            let old = cpu.get_v128(decoded.rd);
            cpu.set_v128(decoded.rd, set_elem(old, decoded.lane, decoded.esz, value));
        }
        NeonDupInsOp::Smov | NeonDupInsOp::Umov => {
            let sign_extend = decoded.op == NeonDupInsOp::Smov;
            let vec = cpu.get_v128(decoded.rn);
            let res = element_to_gp(vec, decoded.lane, decoded.esz, sign_extend);
            cpu.set_reg(decoded.rd, decoded.esz == 8, false, res);
        }
        NeonDupInsOp::ScalarInsElement => {
            let value = get_elem(cpu.get_v128(decoded.rn), decoded.lane, decoded.esz);
            cpu.set_v128(decoded.rd, set_elem(0, 0, decoded.esz, value));
        }
    }
}

/// Outcome of attempting one NEON copy instruction, mirroring the
/// C control flow (`continue`, fallthrough, `goto undef`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeonDupInsStep {
    /// Instruction executed: destination written, `pc` advanced by 4.
    Executed,
    /// Neither the scalar nor the vector guard matched; CPU untouched.
    NotMatched,
    /// A guard matched but C (`p >= 4`) or the reserved-opcode check
    /// goes to `undef`; CPU untouched, including `pc`.
    Undef,
}

/// Executes `insn` on `cpu` if it is a scalar INS or vector copy
/// instruction. The scalar guard is tested first, as in C, though
/// the guards are disjoint. Flags are never touched.
pub fn try_exec_neon_dup_ins(cpu: &mut Cpu, insn: u32) -> NeonDupInsStep {
    let decoded = if matches_scalar_ins(insn) {
        decode_scalar_ins(insn)
    } else if matches_vector_copy(insn) {
        decode_vector_copy(insn)
    } else {
        return NeonDupInsStep::NotMatched;
    };
    let Some(decoded) = decoded else {
        return NeonDupInsStep::Undef;
    };
    exec_neon_dup_ins(cpu, decoded);
    cpu.pc = cpu.pc.wrapping_add(4);
    NeonDupInsStep::Executed
}
