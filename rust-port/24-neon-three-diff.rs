// Slice 24 -- ASIMD three-different (long) operations.
//
// Ported from Amdora tl (C):
// - `src/interp.c:449-471`: the three-different handler
//   (`SMULL`/`UMULL`/`SMLAL`/`UMLAL`/`SMLSL`/`UMLSL`, `SADDL`/`UADDL`,
//   `SSUBL`/`USUBL`, `SABAL`/`UABAL`, plus their `*2` high-half forms).
// - `src/interp.c:29-40`: `get_v128`/`set_v128`/`get_elem`/`set_elem`
//   (lane 0 is the low bits), reimplemented locally below.
// - `src/tl.h:35`: `sext`, used for signed source extension.
// - `src/tl.h:61`: `Cpu`, and `src/interp.c:1154-1156`: `undef:`
//   (report and return 126 from `run_interp`; `pc` is not advanced).
//
// TODOs / faithful quirks preserved from the C:
// - Not yet wired into a Rust `run_interp` dispatch loop. Insertion point
//   is after the three-same block: the predicates are disjoint
//   (three-same has bit 10 set, three-different has bits 11-10 == 0).
// - `size == 3` (`sesz == 8`, 64-bit sources widening to 128 bits) is
//   rejected with `undef`, exactly as in C (`if (sesz >= 8) goto undef;`),
//   even though the architecture defines forms there. Widening to a
//   128-bit lane cannot go through the `u64` lane helpers anyway.
// - Opcodes outside the C whitelist still go to `undef`:
//   1 = `*ADDW`, 3 = `*SUBW` (first source is already wide, so the
//   uniform loop does not apply), 7 = `*ABDL` (non-accumulating),
//   14 = `PMULL` (carry-less). Do not fold them into this loop silently.
// - `opc4 == 5` accumulates into the old destination
//   (`ov + |sa - sb|`). That is `SABAL`/`UABAL`, not `*ABDL`; keep it.
// - `Q` only selects the source half (`off = Q ? dn : 0`) for both
//   sources alike; the destination is always the full 128 bits.
// - Deduplicate the local `Cpu`, `sext` and lane helpers with the other
//   rust-port slices when they are merged into one binary.

use std::ptr::{addr_of, addr_of_mut};

/// CPU state, layout-identical to `Cpu` in `src/tl.h:61`.
/// Field names/order follow the C struct; `v[r]` is `[lo, hi]`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
#[allow(non_snake_case)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub N: bool,
    pub Z: bool,
    pub C: bool,
    pub V: bool,
    pub v: [[u64; 2]; 32],
}

extern "C" {
    /// `_Thread_local Cpu cpu;` (`src/interp.c:4`).
    ///
    /// TODO(merge): the C symbol is thread-local. Mark this declaration
    /// `#[thread_local]` if the toolchain allows it when the slices are
    /// linked into one binary, so access stays per-thread as in C.
    static mut cpu: Cpu;
}

/// Sign-extend the low `bits` bits of `v`, mirroring `sext` in `src/tl.h:35`.
///
/// The C formula is kept literal (including its behaviour for values with
/// bits set above `bits`); callers here pass `get_elem`-masked values.
/// `bits == 0` is undefined in C and unreachable from this handler.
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

/// Read lane `idx` of `esz` bytes from a 128-bit register value.
/// Mirrors `get_elem` (`src/interp.c:32-35`); lane 0 is the low bits.
pub fn get_elem(v: u128, idx: usize, esz: usize) -> u64 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return 0;
    }
    let m: u64 = if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    };
    ((v >> (sh as u32)) as u64) & m
}

/// Write `val` (masked to `esz` bytes) into lane `idx` of `v`.
/// Mirrors `set_elem` (`src/interp.c:36-40`). The C shift is undefined for
/// `sh >= 128`; such lanes never occur here, and the value is kept as-is.
pub fn set_elem(v: u128, idx: usize, esz: usize, val: u64) -> u128 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return v;
    }
    let m: u64 = if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    };
    let mask = (m as u128) << (sh as u32);
    (v & !mask) | (((val & m) as u128) << (sh as u32))
}

/// Snapshot vector register `reg` as a `u128` (lane 0 = low bits).
/// The C gathers it with `memcpy` from `cpu.v[r]`; reconstructing from
/// the `[lo, hi]` words gives the same value on the little-endian hosts
/// tl targets, without depending on host byte order.
pub fn get_v128(reg: usize) -> u128 {
    assert!(reg < 32, "NEON register index out of range");
    let words = unsafe { (*addr_of!(cpu)).v[reg] };
    ((words[1] as u128) << 64) | (words[0] as u128)
}

/// Store a `u128` back into vector register `reg` (lane 0 = low bits).
pub fn set_v128(reg: usize, val: u128) {
    assert!(reg < 32, "NEON register index out of range");
    unsafe {
        (*addr_of_mut!(cpu)).v[reg] = [val as u64, (val >> 64) as u64];
    }
}

/// The long operation selected by `opc4` (bits 15-12). Signedness is not
/// part of the opcode: `U` selects sign-extension of both sources below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LongOp {
    /// `opc4 == 0`: `SADDL`/`UADDL` -- widening add.
    AddLong,
    /// `opc4 == 2`: `SSUBL`/`USUBL` -- widening subtract.
    SubLong,
    /// `opc4 == 5`: `SABAL`/`UABAL` -- old dest plus widening absolute diff.
    AbsDiffAccumLong,
    /// `opc4 == 8`: `SMLAL`/`UMLAL` -- widening multiply-accumulate.
    Mlal,
    /// `opc4 == 10`: `SMLSL`/`UMLSL` -- widening multiply-subtract-accumulate.
    Mlsl,
    /// `opc4 == 12`: `SMULL`/`UMULL` -- widening multiply.
    Mull,
}

/// Map `opc4` to an operation, or `None` for the opcodes the C rejects
/// (`goto undef`): anything outside {0, 2, 5, 8, 10, 12}.
pub fn decode_long_op(opc4: u8) -> Option<LongOp> {
    match opc4 {
        0 => Some(LongOp::AddLong),
        2 => Some(LongOp::SubLong),
        5 => Some(LongOp::AbsDiffAccumLong),
        8 => Some(LongOp::Mlal),
        10 => Some(LongOp::Mlsl),
        12 => Some(LongOp::Mull),
        _ => None,
    }
}

/// Mnemonic for an accepted combination, for disassembly/tests.
/// `q` selects the high source half, spelled with a trailing `2`.
pub fn long_mnemonic(opc4: u8, u: bool, q: bool) -> Option<&'static str> {
    let name = match (opc4, u, q) {
        (0, false, false) => "SADDL",
        (0, false, true) => "SADDL2",
        (0, true, false) => "UADDL",
        (0, true, true) => "UADDL2",
        (2, false, false) => "SSUBL",
        (2, false, true) => "SSUBL2",
        (2, true, false) => "USUBL",
        (2, true, true) => "USUBL2",
        (5, false, false) => "SABAL",
        (5, false, true) => "SABAL2",
        (5, true, false) => "UABAL",
        (5, true, true) => "UABAL2",
        (8, false, false) => "SMLAL",
        (8, false, true) => "SMLAL2",
        (8, true, false) => "UMLAL",
        (8, true, true) => "UMLAL2",
        (10, false, false) => "SMLSL",
        (10, false, true) => "SMLSL2",
        (10, true, false) => "UMLSL",
        (10, true, true) => "UMLSL2",
        (12, false, false) => "SMULL",
        (12, false, true) => "SMULL2",
        (12, true, false) => "UMULL",
        (12, true, true) => "UMULL2",
        _ => return None,
    };
    Some(name)
}

/// Outer predicate of the C block (`src/interp.c:449`): bits 28-24 are
/// `01110`, bit 21 is set, bits 11-10 are `00`. Bit 31 is not tested by
/// the C mask and is therefore ignored here too.
pub fn matches_three_diff_long(insn: u32) -> bool {
    ((insn >> 24) & 0x1F) == 0x0E && ((insn >> 21) & 1) == 1 && ((insn >> 10) & 3) == 0
}

/// Pure core: execute one three-different (long) instruction on snapshots
/// of `Vn`, `Vm` and the old `Vd`, returning the new 128-bit `Vd`.
///
/// Returns `None` if the outer predicate does not match (handled by
/// another block in the dispatcher), and exactly where the C goes to
/// `undef`: `sesz >= 8` (i.e. `size == 3`), or `opc4` is outside
/// {0, 2, 5, 8, 10, 12}. Destination lanes are always double-width
/// (`desz = 2 * sesz`, `dn = 16 / desz` lanes, covering all 128 bits);
/// `Q` picks the low (`off = 0`) or high (`off = dn`) source half of both
/// sources. `sa`/`sb` are the sources sign-extended via [`sext`] when
/// `U == 0`, zero-extended when `U == 1`, matching the C `__int128`
/// values; the result lane is `(uint64_t)rr` masked by `set_elem`.
/// All intermediate values fit comfortably in `i128` for `sesz <= 4`:
/// sources are below 2^32 in magnitude and `ov` is a zero-extended
/// destination lane below 2^64.
pub fn exec_three_diff_long(insn: u32, a: u128, b: u128, old: u128) -> Option<u128> {
    if !matches_three_diff_long(insn) {
        return None;
    }
    let q = ((insn >> 30) & 1) != 0;
    let u = ((insn >> 29) & 1) != 0;
    let size = ((insn >> 22) & 3) as usize;
    let opc4 = ((insn >> 12) & 0xF) as u8;

    let sesz: usize = 1 << size;
    if sesz >= 8 {
        return None;
    }
    let op = decode_long_op(opc4)?;

    let desz = sesz * 2;
    let dn = 16 / desz;
    let off = if q { dn } else { 0 };

    let mut r = old;
    for i in 0..dn {
        let av = get_elem(a, off + i, sesz);
        let bv = get_elem(b, off + i, sesz);
        let ov = get_elem(old, i, desz);
        let sa: i128 = if u {
            av as i128
        } else {
            sext(av, (sesz * 8) as u32) as i128
        };
        let sb: i128 = if u {
            bv as i128
        } else {
            sext(bv, (sesz * 8) as u32) as i128
        };
        let rr: i128 = match op {
            LongOp::AddLong => sa + sb,
            LongOp::SubLong => sa - sb,
            LongOp::Mull => sa * sb,
            LongOp::AbsDiffAccumLong => {
                let mut d = sa - sb;
                if d < 0 {
                    d = -d;
                }
                ov as i128 + d
            }
            LongOp::Mlal => ov as i128 + sa * sb,
            LongOp::Mlsl => ov as i128 - sa * sb,
        };
        r = set_elem(r, i, desz, rr as u64);
    }
    Some(r)
}

/// Outcome of [`step_three_diff_long`], mirroring the C control flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    /// Executed; destination written and `cpu.pc` set to the next pc.
    Executed,
    /// Matched the outer predicate but the C goes to `undef`
    /// (`size == 3` or an unlisted `opc4`); `pc` is left unchanged,
    /// as in C where `run_interp` returns 126 without advancing.
    Undef,
    /// The outer predicate did not match; nothing was touched.
    NotMatched,
}

/// Interpreter step for this block, operating on the global `cpu` exactly
/// as `src/interp.c:449-471` does. All three registers are snapshotted
/// (`Vn`, `Vm`, then old `Vd`) before anything is written, so forms that
/// alias `Vd` with a source (`smull v1.8h, v1.8b, v2.8b`) behave as in C.
pub fn step_three_diff_long(insn: u32, next_pc: u64) -> StepOutcome {
    if !matches_three_diff_long(insn) {
        return StepOutcome::NotMatched;
    }
    let rm = ((insn >> 16) & 31) as usize;
    let rn = ((insn >> 5) & 31) as usize;
    let rd = (insn & 31) as usize;

    let a = get_v128(rn);
    let b = get_v128(rm);
    let old = get_v128(rd);

    match exec_three_diff_long(insn, a, b, old) {
        Some(r) => {
            set_v128(rd, r);
            unsafe {
                (*addr_of_mut!(cpu)).pc = next_pc;
            }
            StepOutcome::Executed
        }
        None => StepOutcome::Undef,
    }
}
