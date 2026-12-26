// Slice 26 -- NEON EXT / ZIP1 / ZIP2 / UZP1 / UZP2 / TRN1 / TRN2
//
// C sources ported (faithfully, including quirks noted below):
//   TranslationLayer/src/interp.c, inside run_interp():
//     * EXT block:
//         if ((insn & 0xBFE08000) == 0x2E000000) { ... }
//       Q=(insn>>30)&1, Rm=(insn>>16)&31, imm4=(insn>>11)&15,
//       Rn=(insn>>5)&31, Rd=insn&31; total = Q ? 16 : 8;
//       buf = Rn bytes || Rm bytes (32 bytes); out[i] = buf[imm4+i]
//       for i in 0..total, remaining result bytes zero; Rd = out.
//     * ZIP/UZP/TRN block:
//         if (((insn>>24)&0x1F)==0x0E && ((insn>>21)&1)==0
//             && ((insn>>10)&3)==2 && ((insn>>15)&1)==0) { ... }
//       Q=(insn>>30)&1, size=(insn>>22)&3, Rm=(insn>>16)&31,
//       opc3=(insn>>12)&7, Rn=(insn>>5)&31, Rd=insn&31;
//       total = Q ? 16 : 8, esz = 1<<size, n = total/esz, n < 2 => undef.
//         opc3 1/5 UZP1/UZP2: c = av[0..n] ++ bv[0..n];
//                            Rd[i] = c[base + 2*i], base = opc3==5.
//         opc3 3/7 ZIP1/ZIP2: off = opc3==7 ? n/2 : 0;
//                            Rd[2*i] = av[off+i], Rd[2*i+1] = bv[off+i].
//         opc3 2/6 TRN1/TRN2: base = opc3==6;
//                            Rd[2*i] = av[base+2*i], Rd[2*i+1] = bv[base+2*i].
//         other opc3 (0, 4) => undef.
//   TranslationLayer/src/interp.c:29-40 lane helpers get_v128 / set_v128 /
//   get_elem / set_elem ("lane 0 is low bits"), reimplemented below locally.
//   TranslationLayer/src/tl.h:61 Cpu layout (x[31], sp, pc, N/Z/C/V, v[32][2]),
//   mirrored by `Cpu` below so this slice can share the C register file.
//
// Preserved C semantics / quirks (do not "fix" without checking callers):
//   * EXT: the decode mask does not cover bit 10, and imm4 is not range
//     checked against total. For Q=0 a large imm4 therefore reads past
//     Rn's low 8 bytes into Rm (buf[imm4..imm4+8]); Rd's high 8 bytes are
//     zero. For Q=1, imm4+15 <= 30 always stays inside the 32-byte buffer.
//   * Permute: the gate ignores bits 31 and 29 (e.g. U and the sign bit are
//     not part of the C match); Q is still bit 30 and size is bits 23:22.
//   * Permute when n < 2 (only Q=0 with size=3) or opc3 is 0/4 goes to the
//     C `undef:` trap: no register or pc change in this slice, the caller
//     must report it (see TODOs). It must not fall through to later decode.
//   * Rn/Rm are fully read before Rd is written, so Rd == Rn or Rd == Rm
//     uses the old values (C copies both operands into locals first).
//   * Results are written as a full 128 bits: lanes above `total` (Q=0
//     case) come out zero, because C starts `r = 0` / zero-filled `out`.
//
// TODOs:
//   * Bind `Cpu` to the C `_Thread_local Cpu cpu` from tl.h when the slices
//     are assembled into one interpreter. The `extern "C"` declaration
//     below names that symbol; exec_* take `&mut Cpu` explicitly (instead
//     of touching the global) so this slice stays standalone and testable.
//     Note the C variable is thread-local -- the eventual binding needs
//     the platform TLS attribute/mechanism, not a plain static.
//   * Wire ExecOutcome::Undef to interp.c's `undef:` label (prints insn/pc/
//     x0/x1/sp/lr/x19/x20 and returns 126). Executed already does the C
//     block's `cpu.pc = next; continue;` (pc += 4, wrapping); the future
//     loop keeps its step counting / tracing around these calls.
//   * Call exec_neon_extract_permute in interp.c's order: after the ASIMD
//     two-reg-misc block and before scalar INS. EXT is tried before the
//     permute block, exactly as in C (the gates are disjoint on bit 21,
//     but the order is preserved regardless).
//   * No other validation exists in C for these forms (see quirks above);
//     add ARM-ARM-strict checks only if the C original gains them too.

/// Instruction outcome, mirroring the C control flow of these blocks:
/// `Executed` corresponds to `cpu.pc = next; continue;`, `Undef` to
/// `goto undef;`, and `NotMatched` to the decode mask not matching this
/// slice at all (the interpreter should try its next decode block).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecOutcome {
    Executed,
    NotMatched,
    Undef,
}

/// Mirror of the C `Cpu` in tl.h:
/// `typedef struct { uint64_t x[31]; uint64_t sp, pc; bool N, Z, C, V;
/// uint64_t v[32][2]; } Cpu;`
/// Field order/types are layout-identical under `repr(C)` (the C `V`
/// flag is `v_flag` here because `v` names the vector register file,
/// as in C). Only `pc` and `v` are touched by this slice.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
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

// The C struct and this mirror both occupy 31*8 + 8 + 8 + 4 (padded to
// 272) + 32*2*8 = 784 bytes on the (64-bit, u64-aligned) hosts tl runs on.
const _: () = assert!(core::mem::size_of::<Cpu>() == 784);

unsafe extern "C" {
    /// tl.h: `extern _Thread_local Cpu cpu;` -- declared here so the
    /// eventual single-crate assembly can bind to the C instance.
    /// Unused by this slice's explicit-`&mut Cpu` entry points; see TODOs.
    pub static mut cpu: Cpu;
}

// ---------------------------------------------------------------------------
// Lane helpers, ported from interp.c:29-40. Lane 0 is the low bits, i.e.
// register r's bytes are v[r][0] (low 64) followed by v[r][1] (high 64),
// which is the little-endian memcpy the C helpers perform.
// ---------------------------------------------------------------------------

/// C: `get_v128(r)` -- read vector register `r` as a 128-bit value.
pub fn get_v128(c: &Cpu, r: usize) -> u128 {
    let lo = c.v[r][0];
    let hi = c.v[r][1];
    (u128::from(hi) << 64) | u128::from(lo)
}

/// C: `set_v128(r, v)` -- write a 128-bit value to vector register `r`.
pub fn set_v128(c: &mut Cpu, r: usize, v: u128) {
    c.v[r][0] = v as u64;
    c.v[r][1] = (v >> 64) as u64;
}

/// C: `get_elem(v, idx, esz)` -- element `idx` of `esz` bytes at shift
/// `idx*esz*8`; 0 when the shift reaches bit 128 (C checks `sh >= 128`).
/// `esz` is 1, 2, 4 or 8 in every use here (from a 2-bit size field).
pub fn get_elem(v: u128, idx: usize, esz: usize) -> u64 {
    let sh = idx.saturating_mul(esz).saturating_mul(8);
    if sh >= 128 {
        return 0;
    }
    let mask: u64 = if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    };
    ((v >> sh) as u64) & mask
}

/// C: `set_elem(v, idx, esz, val)` -- insert `val` (masked to `esz` bytes)
/// at element `idx`, preserving all other bits. C shifts by `sh` without
/// a bounds check (undefined behaviour at `sh >= 128`); that case is
/// unreachable from this slice (idx < total/esz), so here it is a no-op
/// rather than a panic.
pub fn set_elem(v: u128, idx: usize, esz: usize, val: u64) -> u128 {
    let sh = idx.saturating_mul(esz).saturating_mul(8);
    if sh >= 128 {
        return v;
    }
    let mask: u64 = if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    };
    let m = u128::from(mask) << sh;
    (v & !m) | (u128::from(val & mask) << sh)
}

// ---------------------------------------------------------------------------
// EXT
// ---------------------------------------------------------------------------

/// Pure EXT core: bytes of `a` followed by bytes of `b`, taking `total`
/// bytes starting at `imm4` (the C `buf[imm+i]` loop; `total` is 16 when
/// Q is set, else 8). Bytes above `total` in the result are zero.
/// Precondition (from the 4-bit decode): `imm4 + total <= 32`.
pub fn ext(a: u128, b: u128, imm4: usize, q: bool) -> u128 {
    let total: usize = if q { 16 } else { 8 };
    debug_assert!(imm4 + total <= 32);
    let mut buf = [0u8; 32];
    buf[..16].copy_from_slice(&a.to_le_bytes());
    buf[16..].copy_from_slice(&b.to_le_bytes());
    let mut out = [0u8; 16];
    for i in 0..total {
        out[i] = buf[imm4 + i];
    }
    u128::from_le_bytes(out)
}

/// EXT block: `if ((insn & 0xBFE08000) == 0x2E000000)`.
/// Never Undef: every insn matching the mask executes, as in C.
pub fn exec_ext(cx: &mut Cpu, insn: u32) -> ExecOutcome {
    if insn & 0xBFE0_8000 != 0x2E00_0000 {
        return ExecOutcome::NotMatched;
    }
    let q = ((insn >> 30) & 1) != 0;
    let rm = ((insn >> 16) & 31) as usize;
    let imm4 = ((insn >> 11) & 15) as usize;
    let rn = ((insn >> 5) & 31) as usize;
    let rd = (insn & 31) as usize;
    // Snapshot both operands before writing Rd (Rd may alias Rn/Rm).
    let a = get_v128(cx, rn);
    let b = get_v128(cx, rm);
    let r = ext(a, b, imm4, q);
    set_v128(cx, rd, r);
    cx.pc = cx.pc.wrapping_add(4);
    ExecOutcome::Executed
}

// ---------------------------------------------------------------------------
// ZIP1/ZIP2, UZP1/UZP2, TRN1/TRN2
// ---------------------------------------------------------------------------

/// Permute operation selected by opc3 (bits 14:12); 0 and 4 do not exist
/// in the C dispatch and go to `undef:`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermuteOp {
    Uzp1,
    Uzp2,
    Zip1,
    Zip2,
    Trn1,
    Trn2,
}

/// Pure permute core. `size` is the 2-bit field (esz = 1<<size bytes),
/// `q` selects 16- vs 8-byte vectors. Returns `None` exactly where C
/// would `goto undef` for operand-shape reasons (`n = total/esz < 2`);
/// an out-of-range `size` (> 3, unreachable from decode) also yields
/// `None` instead of shifting wildly.
pub fn permute(op: PermuteOp, a: u128, b: u128, size: u32, q: bool) -> Option<u128> {
    if size > 3 {
        return None;
    }
    let total: usize = if q { 16 } else { 8 };
    let esz: usize = 1usize << size;
    let n: usize = total / esz;
    if n < 2 {
        return None;
    }
    // C: av[i] = get_elem(a, i, esz), bv[i] = get_elem(b, i, esz), i < n.
    let mut av = [0u64; 16];
    let mut bv = [0u64; 16];
    for i in 0..n {
        av[i] = get_elem(a, i, esz);
        bv[i] = get_elem(b, i, esz);
    }
    let mut r: u128 = 0;
    match op {
        PermuteOp::Uzp1 | PermuteOp::Uzp2 => {
            // C: c = av ++ bv; r[i] = c[base + 2*i], base = (opc3 == 5).
            let mut c = [0u64; 32];
            for i in 0..n {
                c[i] = av[i];
                c[n + i] = bv[i];
            }
            let base = if op == PermuteOp::Uzp2 { 1 } else { 0 };
            for i in 0..n {
                r = set_elem(r, i, esz, c[base + 2 * i]);
            }
        }
        PermuteOp::Zip1 | PermuteOp::Zip2 => {
            // C: off = (opc3 == 7) ? n/2 : 0; interleaves av/bv[off..off+n/2].
            let off = if op == PermuteOp::Zip2 { n / 2 } else { 0 };
            for i in 0..n / 2 {
                r = set_elem(r, 2 * i, esz, av[off + i]);
                r = set_elem(r, 2 * i + 1, esz, bv[off + i]);
            }
        }
        PermuteOp::Trn1 | PermuteOp::Trn2 => {
            // C: base = (opc3 == 6); interleaves av/bv[base], av/bv[base+2], ...
            let base = if op == PermuteOp::Trn2 { 1 } else { 0 };
            for i in 0..n / 2 {
                r = set_elem(r, 2 * i, esz, av[base + 2 * i]);
                r = set_elem(r, 2 * i + 1, esz, bv[base + 2 * i]);
            }
        }
    }
    Some(r)
}

/// ZIP/UZP/TRN block gate:
/// `((insn>>24)&0x1F)==0x0E && ((insn>>21)&1)==0 && ((insn>>10)&3)==2
///  && ((insn>>15)&1)==0`
/// Inside the gate, `n < 2` or opc3 outside {1,2,3,5,6,7} is Undef.
pub fn exec_permute(cx: &mut Cpu, insn: u32) -> ExecOutcome {
    let gate = ((insn >> 24) & 0x1F) == 0x0E
        && ((insn >> 21) & 1) == 0
        && ((insn >> 10) & 3) == 2
        && ((insn >> 15) & 1) == 0;
    if !gate {
        return ExecOutcome::NotMatched;
    }
    let q = ((insn >> 30) & 1) != 0;
    let size = (insn >> 22) & 3;
    let rm = ((insn >> 16) & 31) as usize;
    let opc3 = (insn >> 12) & 7;
    let rn = ((insn >> 5) & 31) as usize;
    let rd = (insn & 31) as usize;
    // C checks the shape before dispatching on opc3; both failures are
    // the same `goto undef`, so the relative order is not observable.
    let total: usize = if q { 16 } else { 8 };
    let esz: usize = 1usize << size;
    if total / esz < 2 {
        return ExecOutcome::Undef;
    }
    let op = match opc3 {
        1 => PermuteOp::Uzp1,
        5 => PermuteOp::Uzp2,
        3 => PermuteOp::Zip1,
        7 => PermuteOp::Zip2,
        2 => PermuteOp::Trn1,
        6 => PermuteOp::Trn2,
        _ => return ExecOutcome::Undef,
    };
    // Snapshot both operands before writing Rd (Rd may alias Rn/Rm).
    let a = get_v128(cx, rn);
    let b = get_v128(cx, rm);
    match permute(op, a, b, size, q) {
        Some(r) => {
            set_v128(cx, rd, r);
            cx.pc = cx.pc.wrapping_add(4);
            ExecOutcome::Executed
        }
        None => ExecOutcome::Undef,
    }
}

/// This slice's dispatcher, in interp.c's order: EXT first, then the
/// ZIP/UZP/TRN block. An Undef from either is final (no fall-through).
pub fn exec_neon_extract_permute(cx: &mut Cpu, insn: u32) -> ExecOutcome {
    let outcome = exec_ext(cx, insn);
    if outcome != ExecOutcome::NotMatched {
        return outcome;
    }
    exec_permute(cx, insn)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_ext(q: bool, rm: u32, imm4: u32, rn: u32, rd: u32) -> u32 {
        0x2E00_0000
            | ((q as u32) << 30)
            | (rm << 16)
            | (imm4 << 11)
            | (rn << 5)
            | rd
    }

    fn encode_permute(q: bool, size: u32, rm: u32, opc3: u32, rn: u32, rd: u32) -> u32 {
        (0x0Eu32 << 24)
            | ((q as u32) << 30)
            | (size << 22)
            | (rm << 16)
            | (opc3 << 12)
            | (2 << 10)
            | (rn << 5)
            | rd
    }

    fn set_bytes(cx: &mut Cpu, r: usize, bytes: [u8; 16]) {
        set_v128(cx, r, u128::from_le_bytes(bytes));
    }

    fn get_bytes(cx: &Cpu, r: usize) -> [u8; 16] {
        get_v128(cx, r).to_le_bytes()
    }

    fn bytes16(base: u8) -> [u8; 16] {
        let mut out = [0u8; 16];
        for i in 0..16 {
            out[i] = base + i as u8;
        }
        out
    }

    #[test]
    fn ext_16b_imm4_reads_across_rn_rm() {
        let mut cpu = Cpu::default();
        cpu.pc = 0x1000;
        set_bytes(&mut cpu, 1, bytes16(0)); // Rn = 0..=15
        set_bytes(&mut cpu, 2, bytes16(16)); // Rm = 16..=31
        let insn = encode_ext(true, 2, 4, 1, 3);
        assert_eq!(exec_ext(&mut cpu, insn), ExecOutcome::Executed);
        assert_eq!(cpu.pc, 0x1004);
        // buf[4..20] = 4..=15 (Rn tail) followed by 16..=19 (Rm head).
        let mut expected = [0u8; 16];
        expected[..12].copy_from_slice(&bytes16(4)[..12]);
        expected[12..].copy_from_slice(&bytes16(16)[..4]);
        assert_eq!(get_bytes(&cpu, 3), expected);
        // Source registers untouched.
        assert_eq!(get_bytes(&cpu, 1), bytes16(0));
        assert_eq!(get_bytes(&cpu, 2), bytes16(16));
    }

    #[test]
    fn ext_8b_large_imm_c_quirk_and_zero_high() {
        // C does not reject imm4 > 7 for Q=0: buf[12..20] is taken, and
        // the high half of Rd comes out zero (out[] was zero-filled).
        let mut cpu = Cpu::default();
        set_bytes(&mut cpu, 1, bytes16(0));
        set_bytes(&mut cpu, 2, bytes16(16));
        let insn = encode_ext(false, 2, 12, 1, 3);
        assert_eq!(exec_ext(&mut cpu, insn), ExecOutcome::Executed);
        let mut expected = [0u8; 16];
        expected[..8].copy_from_slice(&bytes16(12)[..8]); // 12..=19
        assert_eq!(get_bytes(&cpu, 3), expected);
    }

    #[test]
    fn ext_alias_rd_eq_rn_uses_old_operands() {
        let mut cpu = Cpu::default();
        set_bytes(&mut cpu, 1, bytes16(0));
        set_bytes(&mut cpu, 2, bytes16(16));
        let insn = encode_ext(true, 2, 8, 1, 1); // Rd == Rn
        assert_eq!(exec_ext(&mut cpu, insn), ExecOutcome::Executed);
        let mut expected = [0u8; 16];
        expected[..8].copy_from_slice(&bytes16(8)[..8]); // 8..=15
        expected[8..].copy_from_slice(&bytes16(16)[..8]); // 16..=23
        assert_eq!(get_bytes(&cpu, 1), expected);
    }

    #[test]
    fn zip1_zip2_8h() {
        // size=1 (esz=2), Q=1: n=8 lanes.
        let mut cpu = Cpu::default();
        for r in 0..2 {
            let base = (r * 100) as u64;
            let mut v: u128 = 0;
            for i in 0..8 {
                v = set_elem(v, i, 2, base + i as u64);
            }
            set_v128(&mut cpu, 1 + r, v);
        }
        // ZIP1 (opc3=3): av[0],bv[0],av[1],bv[1],av[2],bv[2],av[3],bv[3].
        let insn = encode_permute(true, 1, 2, 3, 1, 3);
        assert_eq!(exec_permute(&mut cpu, insn), ExecOutcome::Executed);
        let got: Vec<u64> = (0..8).map(|i| get_elem(get_v128(&cpu, 3), i, 2)).collect();
        assert_eq!(got, vec![0, 100, 1, 101, 2, 102, 3, 103]);
        // ZIP2 (opc3=7): av[4],bv[4],av[5],bv[5],av[6],bv[6],av[7],bv[7].
        let insn = encode_permute(true, 1, 2, 7, 1, 3);
        assert_eq!(exec_permute(&mut cpu, insn), ExecOutcome::Executed);
        let got: Vec<u64> = (0..8).map(|i| get_elem(get_v128(&cpu, 3), i, 2)).collect();
        assert_eq!(got, vec![4, 104, 5, 105, 6, 106, 7, 107]);
    }

    #[test]
    fn uzp1_uzp2_16b() {
        // size=0 (esz=1), Q=1: n=16; c = 0..=15 ++ 16..=31.
        let mut cpu = Cpu::default();
        set_bytes(&mut cpu, 1, bytes16(0));
        set_bytes(&mut cpu, 2, bytes16(16));
        // UZP1 (opc3=1): even elements of the concatenation.
        let insn = encode_permute(true, 0, 2, 1, 1, 3);
        assert_eq!(exec_permute(&mut cpu, insn), ExecOutcome::Executed);
        let mut expected = [0u8; 16];
        for i in 0..16 {
            expected[i] = (2 * i) as u8;
        }
        assert_eq!(get_bytes(&cpu, 3), expected);
        // UZP2 (opc3=5): odd elements of the concatenation.
        let insn = encode_permute(true, 0, 2, 5, 1, 4);
        assert_eq!(exec_permute(&mut cpu, insn), ExecOutcome::Executed);
        for i in 0..16 {
            expected[i] = (2 * i + 1) as u8;
        }
        assert_eq!(get_bytes(&cpu, 4), expected);
    }

    #[test]
    fn trn1_trn2_4s() {
        // size=2 (esz=4), Q=1: n=4 lanes.
        let mut cpu = Cpu::default();
        let mut a: u128 = 0;
        let mut b: u128 = 0;
        for i in 0..4 {
            a = set_elem(a, i, 4, i as u64); // 0,1,2,3
            b = set_elem(b, i, 4, 10 + i as u64); // 10,11,12,13
        }
        set_v128(&mut cpu, 1, a);
        set_v128(&mut cpu, 2, b);
        // TRN1 (opc3=2): av[0],bv[0],av[2],bv[2].
        let insn = encode_permute(true, 2, 2, 2, 1, 3);
        assert_eq!(exec_permute(&mut cpu, insn), ExecOutcome::Executed);
        let got: Vec<u64> = (0..4).map(|i| get_elem(get_v128(&cpu, 3), i, 4)).collect();
        assert_eq!(got, vec![0, 10, 2, 12]);
        // TRN2 (opc3=6): av[1],bv[1],av[3],bv[3].
        let insn = encode_permute(true, 2, 2, 6, 1, 3);
        assert_eq!(exec_permute(&mut cpu, insn), ExecOutcome::Executed);
        let got: Vec<u64> = (0..4).map(|i| get_elem(get_v128(&cpu, 3), i, 4)).collect();
        assert_eq!(got, vec![1, 11, 3, 13]);
    }

    #[test]
    fn permute_undef_cases_leave_state_unchanged() {
        let mut cpu = Cpu::default();
        cpu.pc = 0x2000;
        set_bytes(&mut cpu, 1, bytes16(0));
        set_bytes(&mut cpu, 2, bytes16(16));
        set_bytes(&mut cpu, 3, bytes16(32));
        // n < 2: Q=0, size=3 (esz=8, total=8).
        let insn = encode_permute(false, 3, 2, 3, 1, 3);
        assert_eq!(exec_permute(&mut cpu, insn), ExecOutcome::Undef);
        // opc3 = 0 does not exist in the C dispatch.
        let insn = encode_permute(true, 1, 2, 0, 1, 3);
        assert_eq!(exec_permute(&mut cpu, insn), ExecOutcome::Undef);
        // opc3 = 4 likewise.
        let insn = encode_permute(true, 1, 2, 4, 1, 3);
        assert_eq!(exec_permute(&mut cpu, insn), ExecOutcome::Undef);
        assert_eq!(cpu.pc, 0x2000);
        assert_eq!(get_bytes(&cpu, 3), bytes16(32));
    }

    #[test]
    fn not_matched_when_no_gate_matches() {
        let mut cpu = Cpu::default();
        cpu.pc = 0x3000;
        assert_eq!(
            exec_neon_extract_permute(&mut cpu, 0),
            ExecOutcome::NotMatched
        );
        assert_eq!(cpu.pc, 0x3000);
    }

    #[test]
    fn lane_helpers_match_c() {
        // get_elem beyond the register is 0; set_elem masks to esz bytes
        // and leaves neighbouring lanes alone.
        let v = set_elem(0, 1, 2, 0x1_FFFF);
        assert_eq!(get_elem(v, 1, 2), 0xFFFF);
        assert_eq!(get_elem(v, 0, 2), 0);
        assert_eq!(get_elem(v, 8, 2), 0);
        assert_eq!(get_elem(v, 100, 8), 0);
        let v = set_elem(v, 0, 1, 0xAB);
        assert_eq!(get_elem(v, 0, 1), 0xAB);
        assert_eq!(get_elem(v, 1, 2), 0xFFFF);
    }
}
