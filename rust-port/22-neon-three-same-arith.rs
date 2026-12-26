//! Slice 22 — `interp.c`: ASIMD three-same integer arithmetic/compare.
//!
//! C sources ported:
//! - `src/interp.c:361-365` — three-same guard and field extraction:
//!   bits 28-24 == `0x0E`, bit 21 == 1, bit 10 == 1; `Q` (bit 30),
//!   `U` (bit 29), `size` (bits 23-22), `Rm` (bits 20-16),
//!   `opc` (bits 15-11), `Rn` (bits 9-5), `Rd` (bits 4-0);
//!   `total = Q ? 16 : 8`, `esz = 1 << size`, `n = total / esz`.
//! - `src/interp.c:407-445` — the integer lane loop (`r` starts as the
//!   old `Rd`, sources are snapshotted before the loop, and the upper
//!   64 bits are zeroed when `Q == 0` at line 444), in particular:
//!   - opc 16 ADD/SUB (line 413), opc 17 CMEQ/CMTST (line 414),
//!   - opc 6 CMGT/CMHI (line 415), opc 7 CMGE/CMHS (line 416),
//!   - opc 12 SMAX/UMAX (line 417), opc 13 SMIN/UMIN (line 418),
//!   - opc 19 MUL (line 439), opc 18 MLA/MLS (line 440).
//! - `src/interp.c:29-40` — `get_v128` / `set_v128` / `get_elem` /
//!   `set_elem` (lane 0 is the low bits), defined locally below.
//! - `src/tl.h:35` — `sext`; `src/tl.h:61-62` — `Cpu` layout.
//! - `agents-next/13-simd-tst-fcmp.md` §2 — encoding evidence for the
//!   opc 17 split: `CMTST` is `U == 0`, `CMEQ` is `U == 1`
//!   (`6E228C23` vs `4E228C23`); the two differ *only* in the U bit.
//!
//! Opcode/U mapping implemented here (bits 15-11 = `opc`, bit 29 = `U`):
//!
//! | opc | U=0 | U=1 |
//! |---|---|---|
//! | 6 | CMGT (signed >) | CMHI (unsigned >) |
//! | 7 | CMGE (signed >=) | CMHS (unsigned >=) |
//! | 12 | SMAX | UMAX |
//! | 13 | SMIN | UMIN |
//! | 14 | SABD | UABD |
//! | 16 | ADD | SUB |
//! | 17 | CMTST (`(a & b) != 0`) | CMEQ (`a == b`) |
//! | 18 | MLA (`old + a*b`) | MLS (`old - a*b`) |
//! | 19 | MUL | MUL (U ignored, as in C — see TODO) |
//!
//! No libc calls are needed by this slice, so there are no
//! `extern "C"` declarations; only `std` is used.
//!
//! TODOs (verify before changing behaviour — C semantics are preserved
//! as written, quirks included, except where noted):
//! - SABD/UABD (opc 14): the C guard at `interp.c:407` does *not*
//!   include opc 14 (nor opc 15, SABA/USABA), so those encodings fall
//!   through to `goto undef` in C. This slice implements SABD/UABD
//!   anyway because the slice brief lists ABD; the integrator must
//!   either add opc 14 to the C guard or drop `Sabd`/`Uabd` to match
//!   the C byte-for-byte. SABA/USABA (opc 15, `old + abs(a-b)`) is
//!   not implemented and reports `Unsupported`.
//! - `.1d` (`size == 3 && Q == 0`): C has no guard, so every op here
//!   executes on a single 64-bit lane (`n == 1`) with the upper half
//!   zeroed. `agents-next/13` §2.2 proposes `undef` for CMTST `.1d`
//!   (the assembler prints `<unknown>`); preserved as-is pending that
//!   decision — do not add the guard silently.
//! - MUL (opc 19): C ignores `U` (`res = av*bv` unconditionally),
//!   although the ARM encoding requires `U == 0`. Preserved.
//! - MLA/MLS product quirk (line 440): for `bits <= 32` the product
//!   is computed in `uint32_t` and zero-extended before the
//!   accumulate; for 64-bit lanes it is a wrapping `uint64_t`
//!   product. Preserved verbatim in `mul_prod` (after the final
//!   lane mask the two are indistinguishable, but the intermediate
//!   C shape is kept so future edits stay honest).
//! - Shift ops opc 8/9/10 share the C block at lines 419-438 but are
//!   *not* ported here (their own slice), as are the logic ops
//!   (opc 3, lines 394-406) and the FP three-same ops (opc >= 24,
//!   lines 366-393). All report `Unsupported` with the CPU untouched;
//!   the integrator must dispatch them to their slices and only then
//!   reproduce the C `undef:` behaviour (diagnostic + exit 126).
//! - The three-different absolute-difference-long ops (SABDL/UABDL,
//!   `opc4 == 5` at `interp.c:465`) belong to the three-different
//!   slice and are not ported here; "ABD" above is three-same
//!   SABD/UABD only.
//! - Replace the local `Cpu`, `CPU`, `get_v128`/`set_v128` and lane
//!   helpers with the shared definitions once all slices are
//!   integrated; every slice currently defines its own copies.
//! - `pc` is advanced by `wrapping_add(4)`, mirroring the C loop's
//!   `next = pc + 4` for `uint64_t`. If the integrator already
//!   computed `next`, adapt the exec functions to take it instead.

use std::cell::RefCell;

/// C decode mask for the ASIMD three-same class: bits 28-24, bit 21,
/// bit 10 (the C test at `interp.c:361`).
pub const THREE_SAME_MASK: u32 = 0x1F20_0400;
/// C decode class value for the ASIMD three-same class.
pub const THREE_SAME_CLASS: u32 = 0x0E20_0400;

/// CPU state, layout-compatible with `Cpu` in `src/tl.h:61`:
/// `x[31]`, `sp`, `pc`, flags `N,Z,C,V`, then `v[32][2]`.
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

impl Cpu {
    /// Port of `get_v128(r)` (`interp.c:30`): lane 0 is the low bits.
    pub fn get_v128(&self, r: u32) -> u128 {
        let limbs = self.v[(r & 31) as usize];
        ((limbs[1] as u128) << 64) | (limbs[0] as u128)
    }

    /// Port of `set_v128(r, v)` (`interp.c:31`): lane 0 is the low bits.
    pub fn set_v128(&mut self, r: u32, v: u128) {
        self.v[(r & 31) as usize] = [v as u64, (v >> 64) as u64];
    }
}

/// Port of `sext(v, bits)` (`src/tl.h:35`): sign-extend the low
/// `bits` bits of `v` to `i64`. `bits >= 64` is the identity cast.
pub fn sext(v: u64, bits: u32) -> i64 {
    if bits >= 64 {
        return v as i64;
    }
    let m = 1u64 << (bits - 1);
    (v ^ m).wrapping_sub(m) as i64
}

/// Lane mask for an element of `bits` bits, as in C:
/// `bits >= 64 ? ~0ULL : ((1ULL << bits) - 1)`.
const fn lane_mask(bits: u32) -> u64 {
    if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    }
}

/// Port of `get_elem(v, idx, esz)` (`interp.c:32-35`).
/// Returns 0 when the lane shift reaches past the 128-bit value.
pub fn get_elem(v: u128, idx: u32, esz: u32) -> u64 {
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

/// Port of `set_elem(v, idx, esz, val)` (`interp.c:36-40`): `val` is
/// truncated to the lane width. C has no `sh >= 128` guard here (that
/// shift would be undefined behaviour); such lanes are unreachable
/// from the exec loop (`idx < n`), so the value is returned unchanged
/// instead of shifting a `u128` by >= 128.
pub fn set_elem(v: u128, idx: u32, esz: u32, val: u64) -> u128 {
    let sh = idx * esz * 8;
    if sh >= 128 {
        return v;
    }
    let m = if esz >= 8 {
        u64::MAX
    } else {
        (1u64 << (esz * 8)) - 1
    };
    let mask = (m as u128) << sh;
    (v & !mask) | (((val & m) as u128) << sh)
}

/// Integer operation selected by bits 15-11 (`opc`) and the U bit
/// (bit 29), for the ops in this slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeonThreeSameArithOp {
    /// opc 6, U=0: signed greater-than mask.
    Cmgt,
    /// opc 6, U=1: unsigned greater-than mask.
    Cmhi,
    /// opc 7, U=0: signed greater-or-equal mask.
    Cmge,
    /// opc 7, U=1: unsigned greater-or-equal mask.
    Cmhs,
    /// opc 12, U=0: signed per-lane maximum.
    Smax,
    /// opc 12, U=1: unsigned per-lane maximum.
    Umax,
    /// opc 13, U=0: signed per-lane minimum.
    Smin,
    /// opc 13, U=1: unsigned per-lane minimum.
    Umin,
    /// opc 14, U=0: signed per-lane absolute difference (see TODO).
    Sabd,
    /// opc 14, U=1: unsigned per-lane absolute difference (see TODO).
    Uabd,
    /// opc 16, U=0: per-lane addition (wrapping).
    Add,
    /// opc 16, U=1: per-lane subtraction (wrapping).
    Sub,
    /// opc 17, U=0: per-lane test `(a & b) != 0` -> all-ones mask.
    /// Distinguished from CMEQ *only* by U (`agents-next/13` §2).
    Cmtst,
    /// opc 17, U=1: per-lane equality -> all-ones mask.
    Cmeq,
    /// opc 18, U=0: `old + a*b` per lane (old = destination before write).
    Mla,
    /// opc 18, U=1: `old - a*b` per lane.
    Mls,
    /// opc 19 (U ignored, as in C): per-lane `a*b`, truncated.
    Mul,
}

impl NeonThreeSameArithOp {
    /// Maps the C `opc`/`U` pair to an op; `None` for opc values this
    /// slice does not handle (FP, logic, shifts, SABA, halving, ...).
    pub const fn from_opc_u(opc: u32, u: bool) -> Option<Self> {
        Some(match opc {
            6 => {
                if u {
                    Self::Cmhi
                } else {
                    Self::Cmgt
                }
            }
            7 => {
                if u {
                    Self::Cmhs
                } else {
                    Self::Cmge
                }
            }
            12 => {
                if u {
                    Self::Umax
                } else {
                    Self::Smax
                }
            }
            13 => {
                if u {
                    Self::Umin
                } else {
                    Self::Smin
                }
            }
            14 => {
                if u {
                    Self::Uabd
                } else {
                    Self::Sabd
                }
            }
            16 => {
                if u {
                    Self::Sub
                } else {
                    Self::Add
                }
            }
            17 => {
                if u {
                    Self::Cmeq
                } else {
                    Self::Cmtst
                }
            }
            18 => {
                if u {
                    Self::Mls
                } else {
                    Self::Mla
                }
            }
            19 => Self::Mul,
            _ => return None,
        })
    }

    /// Assembly mnemonic for this op.
    pub const fn mnemonic(self) -> &'static str {
        match self {
            Self::Cmgt => "CMGT",
            Self::Cmhi => "CMHI",
            Self::Cmge => "CMGE",
            Self::Cmhs => "CMHS",
            Self::Smax => "SMAX",
            Self::Umax => "UMAX",
            Self::Smin => "SMIN",
            Self::Umin => "UMIN",
            Self::Sabd => "SABD",
            Self::Uabd => "UABD",
            Self::Add => "ADD",
            Self::Sub => "SUB",
            Self::Cmtst => "CMTST",
            Self::Cmeq => "CMEQ",
            Self::Mla => "MLA",
            Self::Mls => "MLS",
            Self::Mul => "MUL",
        }
    }
}

/// Decoded ASIMD three-same fields, as extracted in C at
/// `interp.c:363-364`, plus the resolved operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeonThreeSameArithInsn {
    /// Bit 30: 128-bit (16-byte) arrangement when set, else 64-bit.
    pub q: bool,
    /// Bit 29: selects the unsigned/subtract/CMEQ/... variant.
    pub u: bool,
    /// Bits 23-22: element size is `1 << size` bytes.
    pub size: u32,
    /// Bits 20-16.
    pub rm: u32,
    /// Bits 15-11.
    pub opc: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
    /// Operation resolved from `opc` and `u`.
    pub op: NeonThreeSameArithOp,
}

/// Equivalent of the C outer guard at `interp.c:361`:
/// `((insn >> 24) & 0x1F) == 0x0E && ((insn >> 21) & 1) == 1
///   && ((insn >> 10) & 1) == 1`.
pub const fn is_neon_three_same(insn: u32) -> bool {
    insn & THREE_SAME_MASK == THREE_SAME_CLASS
}

/// Decodes `insn` if it is a three-same integer arith/compare op in
/// this slice; `None` otherwise (including other three-same ops,
/// which [`try_exec_neon_three_same_arith`] reports as `Unsupported`).
pub fn decode_neon_three_same_arith(insn: u32) -> Option<NeonThreeSameArithInsn> {
    if !is_neon_three_same(insn) {
        return None;
    }
    let u = (insn >> 29) & 1 == 1;
    let opc = (insn >> 11) & 31;
    let op = NeonThreeSameArithOp::from_opc_u(opc, u)?;
    Some(NeonThreeSameArithInsn {
        q: (insn >> 30) & 1 == 1,
        u,
        size: (insn >> 22) & 3,
        rm: (insn >> 16) & 31,
        opc,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
        op,
    })
}

/// The C MLA/MLS product (`interp.c:440`): computed in `uint32_t`
/// (wrapping, zero-extended) for lanes of at most 32 bits, else as a
/// wrapping product of the full 64-bit lane values.
fn mul_prod(av: u64, bv: u64, bits: u32) -> u64 {
    if bits <= 32 {
        (av as u32).wrapping_mul(bv as u32) as u64
    } else {
        av.wrapping_mul(bv)
    }
}

/// One lane of the C loop (`interp.c:410-441`): `av`/`bv` are the
/// already-masked source lanes (`get_elem` output), `ov` is the old
/// destination lane (used only by MLA/MLS), and `bits` is the lane
/// width in bits. The result is masked to `bits`, exactly as
/// `set_elem` truncates it in C. All arithmetic wraps, mirroring
/// C `uint64_t` operations; signed compares/max/min go through
/// [`sext`], with strict `>`/`<` matching the C ternaries (on a tie
/// C yields `bv`, whose bits then equal `av` anyway).
pub fn eval_three_same_arith_lane(
    op: NeonThreeSameArithOp,
    av: u64,
    bv: u64,
    ov: u64,
    bits: u32,
) -> u64 {
    let em = lane_mask(bits);
    let res = match op {
        NeonThreeSameArithOp::Add => av.wrapping_add(bv),
        NeonThreeSameArithOp::Sub => av.wrapping_sub(bv),
        NeonThreeSameArithOp::Cmeq => {
            if av == bv {
                em
            } else {
                0
            }
        }
        NeonThreeSameArithOp::Cmtst => {
            if av & bv != 0 {
                em
            } else {
                0
            }
        }
        NeonThreeSameArithOp::Cmgt => {
            if sext(av, bits) > sext(bv, bits) {
                em
            } else {
                0
            }
        }
        NeonThreeSameArithOp::Cmhi => {
            if av > bv {
                em
            } else {
                0
            }
        }
        NeonThreeSameArithOp::Cmge => {
            if sext(av, bits) >= sext(bv, bits) {
                em
            } else {
                0
            }
        }
        NeonThreeSameArithOp::Cmhs => {
            if av >= bv {
                em
            } else {
                0
            }
        }
        NeonThreeSameArithOp::Smax => {
            if sext(av, bits) > sext(bv, bits) {
                av
            } else {
                bv
            }
        }
        NeonThreeSameArithOp::Umax => {
            if av > bv {
                av
            } else {
                bv
            }
        }
        NeonThreeSameArithOp::Smin => {
            if sext(av, bits) < sext(bv, bits) {
                av
            } else {
                bv
            }
        }
        NeonThreeSameArithOp::Umin => {
            if av < bv {
                av
            } else {
                bv
            }
        }
        NeonThreeSameArithOp::Sabd => {
            // Wide signed difference, so e.g. int8 -128 vs 127 gives
            // 255, which the lane mask then truncates to 0xFF.
            let d = (sext(av, bits) as i128) - (sext(bv, bits) as i128);
            d.abs() as u64
        }
        NeonThreeSameArithOp::Uabd => {
            if av >= bv {
                av - bv
            } else {
                bv - av
            }
        }
        NeonThreeSameArithOp::Mla => ov.wrapping_add(mul_prod(av, bv, bits)),
        NeonThreeSameArithOp::Mls => ov.wrapping_sub(mul_prod(av, bv, bits)),
        NeonThreeSameArithOp::Mul => av.wrapping_mul(bv),
    };
    res & em
}

/// Outcome of attempting one ASIMD three-same instruction,
/// mirroring the C control flow (`continue` / fallthrough / `undef`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeonThreeSameArithStep {
    /// Instruction executed: destination written, `pc` advanced by 4.
    Executed,
    /// Outer three-same guard did not match; CPU untouched.
    NotMatched,
    /// Three-same class matched but the opcode belongs to another
    /// slice (FP opc >= 24, logic opc 3, shifts opc 8-10, SABA
    /// opc 15, ...) or is `undef` in C; CPU untouched, including
    /// `pc`. The integrator must dispatch these elsewhere and only
    /// then reproduce the C `undef:` behaviour.
    Unsupported,
}

/// Executes `insn` on `cpu` if it is an ASIMD three-same integer
/// arithmetic/compare instruction in this slice. Sources (including
/// the old destination, for MLA/MLS) are snapshotted before the
/// write, so `Rd == Rn`/`Rd == Rm` aliasing is safe, as in C. No
/// flags are touched. When `Q == 0` the upper 64 bits of `Rd` are
/// zeroed (`interp.c:444`), whatever they held before.
pub fn try_exec_neon_three_same_arith(cpu: &mut Cpu, insn: u32) -> NeonThreeSameArithStep {
    let Some(decoded) = decode_neon_three_same_arith(insn) else {
        return if is_neon_three_same(insn) {
            NeonThreeSameArithStep::Unsupported
        } else {
            NeonThreeSameArithStep::NotMatched
        };
    };
    let total: u32 = if decoded.q { 16 } else { 8 };
    let esz: u32 = 1 << decoded.size;
    let n: u32 = total / esz;
    let bits: u32 = esz * 8;

    let a = cpu.get_v128(decoded.rn);
    let b = cpu.get_v128(decoded.rm);
    let old = cpu.get_v128(decoded.rd);

    let mut r = old;
    for i in 0..n {
        let av = get_elem(a, i, esz);
        let bv = get_elem(b, i, esz);
        let ov = get_elem(old, i, esz);
        let res = eval_three_same_arith_lane(decoded.op, av, bv, ov, bits);
        r = set_elem(r, i, esz, res);
    }
    if !decoded.q {
        r &= 0xFFFF_FFFF_FFFF_FFFFu128;
    }
    cpu.set_v128(decoded.rd, r);
    cpu.pc = cpu.pc.wrapping_add(4);
    NeonThreeSameArithStep::Executed
}

/// [`try_exec_neon_three_same_arith`] on the thread-local [`CPU`].
pub fn try_exec_neon_three_same_arith_on_thread_cpu(
    insn: u32,
) -> NeonThreeSameArithStep {
    CPU.with(|cpu| try_exec_neon_three_same_arith(&mut cpu.borrow_mut(), insn))
}
