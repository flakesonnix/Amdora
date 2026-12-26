//! Slice 02 — `interp.c`: AArch64 data-processing (immediate), plus the
//! PC-relative ADR/ADRP forms and ADC/SBC.
//!
//! C sources ported:
//! - `TranslationLayer/src/interp.c:5-18` — `get_reg`, `set_reg`,
//!   `mask_sz`, `set_nz`, `do_add`.
//! - `TranslationLayer/src/interp.c:126-132` — ADR / ADRP
//!   (`(insn & 0x9F000000) == 0x10000000 || == 0x90000000`).
//! - `TranslationLayer/src/interp.c:179-188` — ADD/SUB immediate
//!   (ADD, SUB, ADDS, SUBS; `sh > 1` is UNDEF).
//! - `TranslationLayer/src/interp.c:189-208` — logical immediate
//!   (AND, ORR, EOR, ANDS; bitmask-immediate decode; `len < 1` is UNDEF).
//! - `TranslationLayer/src/interp.c:209-220` — move wide immediate
//!   (MOVN `opc=0`, MOVZ `opc=2`, MOVK `opc=3`; `opc=1` is UNDEF, and
//!   `hw >= 2` with `sf == 0` is UNDEF).
//! - `TranslationLayer/src/interp.c:259-268` — ADC/SBC (register form,
//!   as grouped in the task: carry-in is `cpu.C`, register 31 is XZR).
//! - `TranslationLayer/src/tl.h:35` — `sext`; `tl.h:61` — `Cpu` layout,
//!   reproduced locally as `Cpu` below.
//!
//! No libc/C calls are needed by this slice, so there are no
//! `extern "C"` declarations; only `std` is used (the thread-local
//! wrapper below is `std::thread_local!`, mirroring C
//! `_Thread_local Cpu cpu` at `interp.c:4`).
//!
//! TODOs (C semantics preserved as written, quirks included — verify
//! against the ARM ARM before changing any of them):
//! - Replace the local `Cpu`, `CPU`, `get_reg`, `set_reg`, `mask_sz`,
//!   `set_nz`, `do_add`, and `sext` with the shared definitions once
//!   all slices are integrated; every slice currently defines its own
//!   copies and they must be deduplicated. Bind `CPU` to the C
//!   `_Thread_local Cpu cpu` (or the single shared Rust owner) then.
//! - Wire `try_exec_dp_imm` into the `run_interp` dispatch loop. In C,
//!   ADC/SBC (line 259) sits after the ADD/SUB shifted-register,
//!   extended-register, and logical shifted-register blocks
//!   (lines 221-258, other slices); its mask is disjoint from those
//!   and from the DP-immediate masks, so trying it here cannot change
//!   behaviour, but the integrator should keep the C ordering / UNDEF
//!   precedence if the masks are ever widened.
//! - On `DpImmStep::Undef` the C code jumps to the `undef:` label in
//!   `run_interp` (diagnostic + exit 126). This slice only reports
//!   `Undef` and leaves CPU state (including `pc`) untouched — in C
//!   every UNDEF check happens before any register/flag write and
//!   before `pc` advances. The integrator must reproduce `undef:`.
//! - ADC/SBC with `S == 1` updates only N,Z in C (`set_nz`); C and V
//!   are left unchanged. Real ADCS/SBCS also update C (carry/borrow
//!   out) and V (signed overflow). The C simplification is preserved.
//! - The ADC/SBC mask `0x1FE00000` ignores bits 15-10; preserved.
//!   Confirm whether those bits must be zero (UNDEF otherwise).
//! - Logical immediate: the C rotate-right is not masked down to
//!   `esize` before the element is replicated into `maskv`;
//!   preserved verbatim (see `decode_bitmask_immediate`). Confirm
//!   against the ARM `DecodeBitMasks` pseudo-code for encodings the C
//!   code accepts (e.g. `s == esize - 1`). One deviation: C computes
//!   `(1ULL << (s + 1)) - 1`, which is a shift by 64 (UB) when
//!   `s == 63`; here that case yields `u64::MAX`, the mathematical
//!   value of `(1 << 64) - 1` truncated to 64 bits.
//! - `ADR`/`ADRP` write with `sf == 1`, `use_sp == false`, so
//!   `Rd == 31` discards the result, exactly as in C.
//! - `pc` is snapshotted from `cpu.pc` at entry and executed
//!   instructions set `cpu.pc = pc.wrapping_add(4)`, mirroring the C
//!   loop's `pc = cpu.pc, next = pc + 4` (`interp.c:108`).

use std::cell::RefCell;

/// CPU state, layout-compatible with `Cpu` in `src/tl.h:61`:
/// `x[31]`, `sp`, `pc`, flags `N,Z,C,V`, then `v[32][2]`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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
    /// Overflow flag; spelled `V` in C, where `v` is the vector file.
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

/// C `mask_sz(sf)` (`interp.c:7`): all ones for 64-bit, low 32 for 32-bit.
pub const fn mask_sz(sf: bool) -> u64 {
    if sf {
        u64::MAX
    } else {
        0xFFFF_FFFF
    }
}

/// C `sext(v, bits)` (`src/tl.h:35`): sign-extend `v` from `bits` bits
/// using the same `(v ^ m) - m` formula. `bits >= 64` returns `v` as
/// `i64`; `bits == 0` (unreachable here) returns 0 instead of C's
/// shift by `bits - 1`.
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

/// Port of `get_reg(r, sf, use_sp)` (`interp.c:5`).
/// Register 31 reads as `sp` when `use_sp`, otherwise as XZR (0);
/// 32-bit reads zero-extend the low word.
pub fn get_reg(cpu: &Cpu, r: u32, sf: bool, use_sp: bool) -> u64 {
    if r == 31 {
        return if use_sp { cpu.sp } else { 0 };
    }
    let value = cpu.x[r as usize];
    if sf {
        value
    } else {
        value as u32 as u64
    }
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
    cpu.x[r as usize] = if sf { v } else { v as u32 as u64 };
}

/// Port of `set_nz(r, sf)` (`interp.c:8`): sets only N and Z;
/// C and V are untouched.
pub fn set_nz(cpu: &mut Cpu, r: u64, sf: bool) {
    let r = r & mask_sz(sf);
    cpu.z = r == 0;
    cpu.n = if sf {
        (r >> 63) != 0
    } else {
        ((r >> 31) & 1) != 0
    };
}

/// Port of `do_add(a, b, sf, setf, issub)` (`interp.c:9-18`).
/// Returns the masked result; when `setf`, sets C (not-borrow for
/// subtract, carry-out for add), V (signed overflow), and N,Z
/// via `set_nz`, exactly as in C.
pub fn do_add(cpu: &mut Cpu, a: u64, b: u64, sf: bool, setf: bool, issub: bool) -> u64 {
    let m = mask_sz(sf);
    let a = a & m;
    let b = b & m;
    let r = (if issub {
        a.wrapping_sub(b)
    } else {
        a.wrapping_add(b)
    }) & m;
    if setf {
        cpu.c = if issub { a >= b } else { r < a };
        let sign_bit = if sf { 63 } else { 31 };
        let sa = ((a >> sign_bit) & 1) != 0;
        let sb = ((b >> sign_bit) & 1) != 0;
        let sr = ((r >> sign_bit) & 1) != 0;
        cpu.v_flag = if issub {
            sa != sb && sr != sa
        } else {
            sa == sb && sr != sa
        };
        set_nz(cpu, r, sf);
    }
    r
}

/// Outcome of attempting a data-processing (immediate) instruction,
/// mirroring the C control flow (`continue`, fallthrough, `undef`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DpImmStep {
    /// Instruction executed: result/flags written, `pc` advanced by 4.
    Executed,
    /// `insn` is not in any DP-immediate class here; CPU untouched.
    NotMatched,
    /// Matched a class but the encoding is UNDEF in C
    /// (`goto undef`); CPU untouched, including `pc`.
    Undef,
}

// ---------------------------------------------------------------------
// ADR / ADRP (PC-relative) — interp.c:126-132
// ---------------------------------------------------------------------

/// C decode mask for ADR/ADRP.
pub const ADR_ADRP_MASK: u32 = 0x9F00_0000;

/// Equivalent of the C guard
/// `(insn & 0x9F000000) == 0x10000000 || == 0x90000000`.
pub const fn is_adr_adrp(insn: u32) -> bool {
    let class = insn & ADR_ADRP_MASK;
    class == 0x1000_0000 || class == 0x9000_0000
}

/// Decoded ADR/ADRP fields, as extracted in C.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdrAdrpInsn {
    /// Bit 31: `true` = ADRP, `false` = ADR.
    pub is_adrp: bool,
    /// Sign-extended 21-bit immediate (`immhi:immlo`, bits 23-5:30-29).
    pub imm: i64,
    /// Bits 4-0.
    pub rd: u32,
}

/// Extracts the ADR/ADRP fields; `None` if `insn` is not ADR/ADRP.
pub fn decode_adr_adrp(insn: u32) -> Option<AdrAdrpInsn> {
    if !is_adr_adrp(insn) {
        return None;
    }
    let imm21 = (((insn >> 5) & 0x7_FFFF) << 2) | ((insn >> 29) & 3);
    Some(AdrAdrpInsn {
        is_adrp: ((insn >> 31) & 1) != 0,
        imm: sext(u64::from(imm21), 21),
        rd: insn & 31,
    })
}

/// Executes ADR/ADRP if `insn` is one. `Rd` is written with
/// `sf == true`, `use_sp == false` (XZR discards), as in C.
pub fn try_exec_adr_adrp(cpu: &mut Cpu, insn: u32) -> DpImmStep {
    let Some(decoded) = decode_adr_adrp(insn) else {
        return DpImmStep::NotMatched;
    };
    let pc = cpu.pc;
    let next = pc.wrapping_add(4);
    let v = if decoded.is_adrp {
        (pc & !0xFFF).wrapping_add((decoded.imm << 12) as u64)
    } else {
        pc.wrapping_add(decoded.imm as u64)
    };
    set_reg(cpu, decoded.rd, true, false, v);
    cpu.pc = next;
    DpImmStep::Executed
}

// ---------------------------------------------------------------------
// ADD / SUB immediate — interp.c:179-188
// ---------------------------------------------------------------------

/// C decode mask for ADD/SUB immediate.
pub const ADD_SUB_IMM_MASK: u32 = 0x1F00_0000;
/// C decode class value for ADD/SUB immediate.
pub const ADD_SUB_IMM_CLASS: u32 = 0x1100_0000;

/// Equivalent of the C guard `(insn & 0x1F000000) == 0x11000000`.
pub const fn is_add_sub_imm(insn: u32) -> bool {
    insn & ADD_SUB_IMM_MASK == ADD_SUB_IMM_CLASS
}

/// Decoded ADD/SUB immediate fields, as extracted in C.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddSubImmInsn {
    pub sf: bool,
    /// Bit 30: `true` = SUB, `false` = ADD.
    pub subtract: bool,
    /// Bit 29 (`S`): ADDS/SUBS — set flags, and `Rd == 31` is the
    /// discarded-result (CMP/CMN) form rather than SP.
    pub set_flags: bool,
    /// Bits 23-22 (`sh`); only 0 and 1 are defined (`imm12 << 12`).
    pub sh: u32,
    /// Bits 21-10, before the `sh` shift.
    pub imm12: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

/// Extracts the ADD/SUB immediate fields; `None` if `insn` is not
/// in the class. (`sh > 1` still decodes; execution reports
/// `Undef`, as in C where the check follows field extraction.)
pub fn decode_add_sub_imm(insn: u32) -> Option<AddSubImmInsn> {
    if !is_add_sub_imm(insn) {
        return None;
    }
    Some(AddSubImmInsn {
        sf: ((insn >> 31) & 1) != 0,
        subtract: ((insn >> 30) & 1) != 0,
        set_flags: ((insn >> 29) & 1) != 0,
        sh: (insn >> 22) & 3,
        imm12: (insn >> 10) & 0xFFF,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    })
}

/// Executes ADD/SUB/ADDS/SUBS immediate if `insn` is one.
/// `Rn` reads SP when `Rn == 31` (`use_sp == true`); the result
/// writes SP when `Rd == 31`, except for the flag-setting forms
/// (`S == 1` and `Rd == 31`), where the result is discarded after
/// `do_add` has set the flags — exactly as in C.
pub fn try_exec_add_sub_imm(cpu: &mut Cpu, insn: u32) -> DpImmStep {
    let Some(decoded) = decode_add_sub_imm(insn) else {
        return DpImmStep::NotMatched;
    };
    let imm = match decoded.sh {
        0 => decoded.imm12,
        1 => decoded.imm12 << 12,
        _ => return DpImmStep::Undef,
    };
    let next = cpu.pc.wrapping_add(4);
    let a = get_reg(cpu, decoded.rn, decoded.sf, true);
    let r = do_add(
        cpu,
        a,
        u64::from(imm),
        decoded.sf,
        decoded.set_flags,
        decoded.subtract,
    );
    if !(decoded.set_flags && decoded.rd == 31) {
        set_reg(cpu, decoded.rd, decoded.sf, true, r);
    }
    cpu.pc = next;
    DpImmStep::Executed
}

// ---------------------------------------------------------------------
// Logical immediate — interp.c:189-208
// ---------------------------------------------------------------------

/// C decode: bits 28-23 equal `0x24` (`100100`).
pub const fn is_logical_imm(insn: u32) -> bool {
    ((insn >> 23) & 0x3F) == 0x24
}

/// Decoded logical-immediate fields, as extracted in C.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalImmInsn {
    pub sf: bool,
    /// Bits 30-29: 0 = AND, 1 = ORR, 2 = EOR, 3 = ANDS. (Bit 29 is
    /// also the `S` bit; C's separate `S` variable is unused —
    /// ANDS is exactly `opc == 3`.)
    pub opc: u32,
    /// Bit 22.
    pub n: u32,
    /// Bits 21-16.
    pub immr: u32,
    /// Bits 15-10.
    pub imms: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

/// Extracts the logical-immediate fields; `None` if `insn` is not
/// in the class.
pub fn decode_logical_imm(insn: u32) -> Option<LogicalImmInsn> {
    if !is_logical_imm(insn) {
        return None;
    }
    Some(LogicalImmInsn {
        sf: ((insn >> 31) & 1) != 0,
        opc: (insn >> 29) & 3,
        n: (insn >> 22) & 1,
        immr: (insn >> 16) & 0x3F,
        imms: (insn >> 10) & 0x3F,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    })
}

/// Bitmask-immediate decode, ported line-for-line from C
/// (`interp.c:194-202`). Returns `None` when C would `goto undef`
/// (`len < 1`).
///
/// `len` is the index of the highest set bit of
/// `n << 6 | ~imms & 0x3F` (C scans 6 down to 0, starting from 0).
/// The rotate-right of the element is *not* masked to `esize`
/// before replication, exactly as in C (see module TODO).
pub fn decode_bitmask_immediate(sf: bool, n: u32, immr: u32, imms: u32) -> Option<u64> {
    let x = (n << 6) | (!imms & 0x3F);
    let len = if x == 0 {
        0
    } else {
        31 - x.leading_zeros()
    };
    if len < 1 {
        return None;
    }
    let levels = (1u32 << len) - 1;
    let s = imms & levels;
    let rot = immr & levels;
    let esize = 1u32 << len;
    // C: `(1ULL << (s + 1)) - 1`; guarded shift (see module TODO).
    let mut welem = if s >= 63 {
        u64::MAX
    } else {
        (1u64 << (s + 1)) - 1
    };
    // Rotate right by `rot` within `esize`, unmasked as in C.
    if rot != 0 {
        welem = (welem >> rot) | (welem << (esize - rot));
    }
    let maskv = if sf || esize < 64 {
        let reps = 64 / esize;
        let mut maskv = 0u64;
        for i in 0..reps {
            maskv |= welem << (i * esize);
        }
        maskv
    } else {
        welem
    };
    Some(maskv)
}

/// Executes AND/ORR/EOR/ANDS immediate if `insn` is one.
/// Both source and destination use register 31 as XZR
/// (`use_sp == false`). ANDS (`opc == 3`) sets only N,Z (via
/// `set_nz`) and writes `Rd` only when `Rd != 31`; the C and V
/// flags are untouched. The result is masked to the operand
/// width before flags/result write, as in C.
pub fn try_exec_logical_imm(cpu: &mut Cpu, insn: u32) -> DpImmStep {
    let Some(decoded) = decode_logical_imm(insn) else {
        return DpImmStep::NotMatched;
    };
    let Some(maskv) = decode_bitmask_immediate(
        decoded.sf,
        decoded.n,
        decoded.immr,
        decoded.imms,
    ) else {
        return DpImmStep::Undef;
    };
    let next = cpu.pc.wrapping_add(4);
    let a = get_reg(cpu, decoded.rn, decoded.sf, false);
    let mut res = match decoded.opc {
        0 => a & maskv,
        1 => a | maskv,
        2 => a ^ maskv,
        _ => a & maskv,
    };
    res &= mask_sz(decoded.sf);
    if decoded.opc == 3 {
        set_nz(cpu, res, decoded.sf);
        if decoded.rd != 31 {
            set_reg(cpu, decoded.rd, decoded.sf, false, res);
        }
    } else {
        set_reg(cpu, decoded.rd, decoded.sf, false, res);
    }
    cpu.pc = next;
    DpImmStep::Executed
}

// ---------------------------------------------------------------------
// Move wide immediate — interp.c:209-220
// ---------------------------------------------------------------------

/// C decode: bits 28-23 equal `0x25` (`100101`).
pub const fn is_move_wide(insn: u32) -> bool {
    ((insn >> 23) & 0x3F) == 0x25
}

/// Decoded move-wide fields, as extracted in C.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoveWideInsn {
    pub sf: bool,
    /// Bits 30-29: 0 = MOVN, 2 = MOVZ (the MOV alias), 3 = MOVK;
    /// 1 is UNDEF in C.
    pub opc: u32,
    /// Bits 22-21; shift amount is `hw * 16`.
    pub hw: u32,
    /// Bits 20-5.
    pub imm16: u32,
    /// Bits 4-0.
    pub rd: u32,
}

/// Extracts the move-wide fields; `None` if `insn` is not in the
/// class. (UNDEF conditions — `opc == 1`, `!sf && hw >= 2` — are
/// checked at execution, as in C.)
pub fn decode_move_wide(insn: u32) -> Option<MoveWideInsn> {
    if !is_move_wide(insn) {
        return None;
    }
    Some(MoveWideInsn {
        sf: ((insn >> 31) & 1) != 0,
        opc: (insn >> 29) & 3,
        hw: (insn >> 21) & 3,
        imm16: (insn >> 5) & 0xFFFF,
        rd: insn & 31,
    })
}

/// Executes MOVN/MOVZ/MOVK if `insn` is one. MOVK reads the old
/// `Rd` (`use_sp == false`, so `Rd == 31` reads 0 and the write is
/// discarded); MOVZ/MOVN do not depend on it (C reads `cur`
/// unconditionally, but the read is pure). The result is masked
/// to the operand width before writing, as in C — notably MOVN
/// of a 32-bit form complements within 32 bits.
pub fn try_exec_move_wide(cpu: &mut Cpu, insn: u32) -> DpImmStep {
    let Some(decoded) = decode_move_wide(insn) else {
        return DpImmStep::NotMatched;
    };
    if !decoded.sf && decoded.hw >= 2 {
        return DpImmStep::Undef;
    }
    let sh = u64::from(decoded.hw) * 16;
    let imm = u64::from(decoded.imm16);
    let v = match decoded.opc {
        2 => imm << sh, // MOVZ (MOV)
        0 => !(imm << sh), // MOVN
        3 => {
            // MOVK: insert `imm16` into the old destination value.
            let cur = get_reg(cpu, decoded.rd, decoded.sf, false);
            (cur & !(0xFFFFu64 << sh)) | (imm << sh)
        }
        _ => return DpImmStep::Undef,
    };
    let next = cpu.pc.wrapping_add(4);
    set_reg(cpu, decoded.rd, decoded.sf, false, v & mask_sz(decoded.sf));
    cpu.pc = next;
    DpImmStep::Executed
}

// ---------------------------------------------------------------------
// ADC / SBC — interp.c:259-268
// ---------------------------------------------------------------------

/// C decode mask for ADC/SBC.
pub const ADC_SBC_MASK: u32 = 0x1FE0_0000;

/// Equivalent of the C guard
/// `(insn & 0x1FE00000) == 0x1A000000 || == 0x3A000000`.
/// (Bit 30 — the subtract bit — is outside the mask, hence both
/// class values pass; it is extracted separately below.)
pub const fn is_adc_sbc(insn: u32) -> bool {
    let class = insn & ADC_SBC_MASK;
    class == 0x1A00_0000 || class == 0x3A00_0000
}

/// Decoded ADC/SBC fields, as extracted in C. Bits 15-10 are not
/// examined by the C mask and are ignored here, as in C.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdcSbcInsn {
    pub sf: bool,
    /// Bit 30: `true` = SBC, `false` = ADC.
    pub subtract: bool,
    /// Bit 29 (`S`): ADCS/SBCS. In C this sets only N,Z (see the
    /// `do_add`-free path in `try_exec_adc_sbc`); the result is
    /// still written to `Rd`, as in C.
    pub set_flags: bool,
    /// Bits 20-16.
    pub rm: u32,
    /// Bits 9-5.
    pub rn: u32,
    /// Bits 4-0.
    pub rd: u32,
}

/// Extracts the ADC/SBC fields; `None` if `insn` is not ADC/SBC.
pub fn decode_adc_sbc(insn: u32) -> Option<AdcSbcInsn> {
    if !is_adc_sbc(insn) {
        return None;
    }
    Some(AdcSbcInsn {
        sf: ((insn >> 31) & 1) != 0,
        subtract: ((insn >> 30) & 1) != 0,
        set_flags: ((insn >> 29) & 1) != 0,
        rm: (insn >> 16) & 31,
        rn: (insn >> 5) & 31,
        rd: insn & 31,
    })
}

/// Executes ADC/SBC (and ADCS/SBCS) if `insn` is one.
/// Carry-in is the current `C` flag; register 31 is XZR on both
/// sides (`use_sp == false`). Arithmetic wraps at 64 bits and is
/// then masked to the operand width, as in C. When `S == 1`, only
/// N,Z are updated (`set_nz`) — the C simplification preserved in
/// the module TODO; C and V are NOT recomputed here.
pub fn try_exec_adc_sbc(cpu: &mut Cpu, insn: u32) -> DpImmStep {
    let Some(decoded) = decode_adc_sbc(insn) else {
        return DpImmStep::NotMatched;
    };
    let next = cpu.pc.wrapping_add(4);
    let a = get_reg(cpu, decoded.rn, decoded.sf, false);
    let b = get_reg(cpu, decoded.rm, decoded.sf, false);
    let carry_in = cpu.c;
    let mut r = if decoded.subtract {
        // C: `a - b - (cpu.C ? 0 : 1)`
        a.wrapping_sub(b)
            .wrapping_sub(if carry_in { 0 } else { 1 })
    } else {
        // C: `a + b + (cpu.C ? 1 : 0)`
        a.wrapping_add(b)
            .wrapping_add(if carry_in { 1 } else { 0 })
    };
    r &= mask_sz(decoded.sf);
    if decoded.set_flags {
        set_nz(cpu, r, decoded.sf);
    }
    set_reg(cpu, decoded.rd, decoded.sf, false, r);
    cpu.pc = next;
    DpImmStep::Executed
}

// ---------------------------------------------------------------------
// Dispatcher
// ---------------------------------------------------------------------

/// Executes `insn` on `cpu` if it belongs to any class in this
/// slice, trying the blocks in C order: ADR/ADRP, ADD/SUB
/// immediate, logical immediate, move wide, ADC/SBC. An `Undef`
/// from a matched class is returned immediately (C `goto undef`);
/// `NotMatched` means no class here claimed the instruction and
/// the caller should fall through to the next decode block.
pub fn try_exec_dp_imm(cpu: &mut Cpu, insn: u32) -> DpImmStep {
    let step = try_exec_adr_adrp(cpu, insn);
    if step != DpImmStep::NotMatched {
        return step;
    }
    let step = try_exec_add_sub_imm(cpu, insn);
    if step != DpImmStep::NotMatched {
        return step;
    }
    let step = try_exec_logical_imm(cpu, insn);
    if step != DpImmStep::NotMatched {
        return step;
    }
    let step = try_exec_move_wide(cpu, insn);
    if step != DpImmStep::NotMatched {
        return step;
    }
    try_exec_adc_sbc(cpu, insn)
}

/// [`try_exec_dp_imm`] on the thread-local [`CPU`].
pub fn try_exec_dp_imm_on_thread_cpu(insn: u32) -> DpImmStep {
    CPU.with(|cpu| try_exec_dp_imm(&mut cpu.borrow_mut(), insn))
}
