//! Slice 04 — `interp.c`: AArch64 data-processing (1 source).
//!
//! C sources ported:
//! - `src/interp.c:1010-1027` — the `(insn & 0x7FE00000) == 0x5AC00000`
//!   block: RBIT / REV16 / REV32-64 / REV64 / popcount / CLZ / CLS.
//! - `src/interp.c:5-6` — `get_reg` / `set_reg` (used by the block with
//!   `use_sp == 0`, so register 31 reads as XZR and writes are discarded).
//! - `src/tl.h:61` — `Cpu` layout, reproduced locally as `Cpu` below.
//!
//! No libc calls are needed by this slice, so there are no `extern "C"`
//! declarations; only `std` is used.
//!
//! TODOs (verify before changing behaviour — C semantics are preserved
//! as written, quirks included):
//! - Replace the local `Cpu`, `CPU`, `get_reg`, and `set_reg` with the
//!   shared definitions once all slices are integrated; every slice
//!   currently defines its own copies and they must be deduplicated.
//! - Decide the single owner/name for the thread-local CPU: C exports
//!   `_Thread_local Cpu cpu`, this file provides `CPU` via `thread_local!`.
//! - Case 3 (`REV64`) calls `__builtin_bswap64` unconditionally, even
//!   when `sf == 0`; there `a` is the zero-extended low word, so the
//!   64-bit swap puts the result in the high word and `set_reg` then
//!   truncates it to 32 bits, yielding 0. Confirm against the ARM ARM
//!   (REV64 requires `sf == 1`) whether `sf == 0` should be UNDEF.
//! - Case 6 recomputes CLZ exactly like case 5 (its C comment even says
//!   "CLZ approx"), while case 7 implements CLS. In the ARM encoding
//!   opcode 6 is CLS, so one of cases 6/7 is very likely a C bug; both
//!   are preserved verbatim here pending that check.
//! - Case 4's leading Kernighan popcount loop in C is dead code (its
//!   result `n` is discarded and the count recomputed by a bit loop);
//!   only the observable final count is ported.
//! - The C match mask ignores bits 20-16 entirely; preserved as-is.
//!   Confirm whether those bits must be zero (UNDEF otherwise).
//! - On `Undef` the C code jumps to the `undef:` label in `run_interp`
//!   (diagnostic + exit 126). This slice only reports `Dp1Step::Undef`
//!   and leaves CPU state (including `pc`) untouched, as in C the
//!   register write and `pc` advance happen after the switch; the
//!   integrator must reproduce the `undef:` behaviour.
//! - `pc` is advanced by `wrapping_add(4)`, mirroring the C loop's
//!   `next = pc + 4` for `uint64_t`. If the integrator already computed
//!   `next`, adapt `try_exec_dp1` to take it instead.

use std::cell::RefCell;

/// C decode mask for the data-processing (1 source) class.
pub const DP1_MASK: u32 = 0x7FE0_0000;
/// C decode class value for the data-processing (1 source) class.
pub const DP1_CLASS: u32 = 0x5AC0_0000;

/// CPU state, layout-compatible with `Cpu` in `src/tl.h:61`:
/// `x[31]`, `sp`, `pc`, flags `N,Z,C,V`, then `v[32][2]`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    /// C `N` flag.
    pub n: bool,
    /// C `Z` flag.
    pub z: bool,
    /// C `C` flag.
    pub c: bool,
    /// C `V` flag.
    pub v_flag: bool,
    /// C `v`: SIMD registers as two little-endian `u64` limbs (lane 0 low).
    pub v: [[u64; 2]; 32],
}

thread_local! {
}

/// Integration: `CPU` delegates to the canonical glue CPU storage
/// (one Cpu per thread shared by all slices, as C's `_Thread_local cpu`).
pub struct CpuLocalKey;
impl CpuLocalKey {
    pub fn with<R>(&self, f: impl FnOnce(&std::cell::RefCell<Cpu>) -> R) -> R {
        crate::glue::with_cpu_refcell(f)
    }
}
pub static CPU: CpuLocalKey = CpuLocalKey;

const fn mask_sz(sf: bool) -> u64 {
    if sf { u64::MAX } else { 0xFFFF_FFFF }
}

const fn bits_of(sf: bool) -> u32 {
    if sf { 64 } else { 32 }
}

/// Port of `get_reg(r, sf, use_sp)` (`interp.c:5`).
/// Register 31 reads as `sp` when `use_sp`, otherwise as XZR (0);
/// 32-bit reads zero-extend the low word.
pub fn get_reg(cpu: &Cpu, r: u32, sf: bool, use_sp: bool) -> u64 {
    if r == 31 {
        return if use_sp { cpu.sp } else { 0 };
    }
    let value = cpu.x[r as usize];
    if sf { value } else { value & 0xFFFF_FFFF }
}

/// Port of `set_reg(r, sf, use_sp, v)` (`interp.c:6`).
/// Register 31 writes `sp` only when `use_sp`, otherwise the write is
/// discarded (XZR); 32-bit writes zero-extend.
pub fn set_reg(cpu: &mut Cpu, r: u32, sf: bool, use_sp: bool, v: u64) {
    if r == 31 {
        if use_sp {
            cpu.sp = v;
        }
        return;
    }
    cpu.x[r as usize] = if sf { v } else { v & 0xFFFF_FFFF };
}

/// Decoded data-processing (1 source) fields, as extracted in C.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dp1Insn {
    pub sf: bool,
    /// Bits 15-10.
    pub opc: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

/// Equivalent of the C guard `(insn & 0x7FE00000) == 0x5AC00000`.
pub fn is_dp1_source(insn: u32) -> bool {
    (insn & DP1_MASK) == DP1_CLASS
}

/// Extracts the fields the C block reads; `None` if `insn` is not in
/// the 1-source class.
pub fn decode_dp1(insn: u32) -> Option<Dp1Insn> {
    if !is_dp1_source(insn) {
        return None;
    }
    Some(Dp1Insn {
        sf: ((insn >> 31) & 1) == 1,
        opc: (insn >> 10) & 0x3F,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    })
}

/// Operation selected by bits 15-10, in C `switch` order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dp1Op {
    /// `opc == 0`: RBIT, reverse the bits within the operand width.
    Rbit,
    /// `opc == 1`: REV16, byte-swap within each 16-bit lane.
    Rev16,
    /// `opc == 2`: REV32 when `sf == 0`, REV64 when `sf == 1`.
    Rev,
    /// `opc == 3`: unconditional 64-bit byte swap (see module TODO).
    Rev64,
    /// `opc == 4`: population count (the C comment notes "popcount").
    Popcount,
    /// `opc == 5`: CLZ, count leading zeros within the operand width.
    Clz,
    /// `opc == 6`: C recomputes CLZ identically to case 5; preserved.
    ClzCase6,
    /// `opc == 7`: CLS, count leading sign bits (run length minus one).
    Cls,
}

impl Dp1Op {
    fn from_opcode(opc: u32) -> Option<Self> {
        Some(match opc {
            0 => Self::Rbit,
            1 => Self::Rev16,
            2 => Self::Rev,
            3 => Self::Rev64,
            4 => Self::Popcount,
            5 => Self::Clz,
            6 => Self::ClzCase6,
            7 => Self::Cls,
            _ => return None,
        })
    }

    /// Applies the operation to `a`, already read via [`get_reg`] for
    /// width `sf` (so `a` is zero-extended when `sf == 0`).
    fn apply(self, a: u64, sf: bool) -> u64 {
        match self {
            Self::Rbit => rbit(a, sf),
            Self::Rev16 => rev16(a, sf),
            Self::Rev => rev(a, sf),
            Self::Rev64 => rev64(a),
            Self::Popcount => popcount(a, sf),
            Self::Clz | Self::ClzCase6 => clz(a, sf),
            Self::Cls => cls(a, sf),
        }
    }
}

/// RBIT: reverses the bit order within the operand width.
pub fn rbit(a: u64, sf: bool) -> u64 {
    if sf {
        a.reverse_bits()
    } else {
        (a as u32).reverse_bits() as u64
    }
}

/// REV16: swaps the two bytes of each 16-bit lane within the width.
pub fn rev16(a: u64, sf: bool) -> u64 {
    let bits = bits_of(sf);
    let a = a & mask_sz(sf);
    let mut r = 0u64;
    for i in 0..bits / 16 {
        let g = (a >> (i * 16)) & 0xFFFF;
        r |= (((g & 0xFF) << 8) | (g >> 8)) << (i * 16);
    }
    r
}

/// Case 2: `__builtin_bswap32` when `sf == 0`, `__builtin_bswap64`
/// when `sf == 1`.
pub fn rev(a: u64, sf: bool) -> u64 {
    if sf {
        a.swap_bytes()
    } else {
        (a as u32).swap_bytes() as u64
    }
}

/// Case 3: unconditional `__builtin_bswap64(a)`, whatever `sf` is.
/// With `sf == 0` the caller truncates the result to 32 bits in
/// [`set_reg`], which makes the stored value always 0 (see TODO).
pub fn rev64(a: u64) -> u64 {
    a.swap_bytes()
}

/// Case 4: count of set bits within the operand width.
pub fn popcount(a: u64, sf: bool) -> u64 {
    if sf {
        a.count_ones() as u64
    } else {
        (a as u32).count_ones() as u64
    }
}

/// Cases 5 and 6: count leading zeros within the operand width
/// (64 for an all-zero 64-bit operand, 32 for an all-zero 32-bit one).
pub fn clz(a: u64, sf: bool) -> u64 {
    if sf {
        a.leading_zeros() as u64
    } else {
        (a as u32).leading_zeros() as u64
    }
}

/// Case 7: CLS — number of leading bits equal to the sign bit, minus
/// one, within the operand width. Ranges from 0 (sign bit differs
/// from the next bit) to `bits - 1` (all bits equal).
pub fn cls(a: u64, sf: bool) -> u64 {
    let bits = bits_of(sf);
    let a = a & mask_sz(sf);
    // Run of sign-equal bits = leading zeros of `a` if the sign bit is
    // 0, else leading zeros of `!a`; that run always includes the sign
    // bit itself, hence the `- 1`.
    let run_source = if a & (1u64 << (bits - 1)) != 0 { !a } else { a };
    let run = if sf {
        run_source.leading_zeros()
    } else {
        (run_source as u32).leading_zeros()
    };
    (run - 1) as u64
}

/// Outcome of attempting one data-processing (1 source) instruction,
/// mirroring the C control flow (`continue`, fallthrough, `undef`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dp1Step {
    /// Instruction executed: destination written, `pc` advanced by 4.
    Executed,
    /// `insn` is not in the 1-source class; CPU untouched.
    NotMatched,
    /// In-class encoding with `opc > 7`: C would `goto undef`;
    /// CPU untouched, including `pc`.
    Undef,
}

/// Executes `insn` on `cpu` if it is a data-processing (1 source)
/// instruction. Flags are never touched; register 31 is XZR
/// (`use_sp == false`), matching the C block.
pub fn try_exec_dp1(cpu: &mut Cpu, insn: u32) -> Dp1Step {
    let Some(decoded) = decode_dp1(insn) else {
        return Dp1Step::NotMatched;
    };
    let Some(op) = Dp1Op::from_opcode(decoded.opc) else {
        return Dp1Step::Undef;
    };
    let a = get_reg(cpu, decoded.rn, decoded.sf, false);
    let r = op.apply(a, decoded.sf);
    set_reg(cpu, decoded.rd, decoded.sf, false, r);
    cpu.pc = cpu.pc.wrapping_add(4);
    Dp1Step::Executed
}

/// [`try_exec_dp1`] on the thread-local [`CPU`].
pub fn try_exec_dp1_on_thread_cpu(insn: u32) -> Dp1Step {
    CPU.with(|cpu| try_exec_dp1(&mut cpu.borrow_mut(), insn))
}
