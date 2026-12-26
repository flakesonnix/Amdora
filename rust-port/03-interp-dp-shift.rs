//! Slice 03 — DP register: shifted-register and extended-register forms.
//!
//! C sources ported (Amdora `tl`, `/Users/lucy/Documents/Default Project/TranslationLayer`):
//!   * `src/interp.c:5-18` — `get_reg`/`set_reg`/`mask_sz`/`set_nz`/`do_add`
//!   * `src/interp.c:221-231` — ADD/SUB shifted register
//!   * `src/interp.c:232-245` — ADD/SUB extended register
//!   * `src/interp.c:246-258` — Logical shifted register
//!   * `src/tl.h:35` (`sext`, used by extended register) and `src/tl.h:61`
//!     (`Cpu` layout, redefined locally below; the C `_Thread_local Cpu cpu`
//!     global from `tl.h:62` is passed in as `&mut Cpu` instead).
//!   * `src/interp.c:1154-1156` — the `undef:` fall-through is represented by
//!     [`DpShiftOutcome::Undefined`] (no side effects, `pc` not advanced).
//!
//! TODO(integration): when the slices are merged into one binary, drop the
//! duplicated local `Cpu`/helper definitions here in favour of the shared
//! core slice, and wire [`exec_dp_shift`] into the interpreter loop at the
//! C position (after ADD/SUB-immediate/logical-immediate/move-wide, before
//! ADC/SBC). On `Undefined` the caller must reproduce the C `undef:` path
//! (diagnostic + return 126); on `NotMatched` it continues decoding.
//! TODO(quirks): two C quirks are preserved faithfully for now and flagged
//! inline (32-bit ASR zero-extension, 32-bit ROR via a 64-bit rotate). Fixing
//! them to architectural semantics is a separate, deliberate change.
//! TODO(tests): add unit tests for each shift type at sf=0/1, all extended
//! `opt` values, `S` with `Rd == 31` (SP vs compare), and Rm/Rn==31 handling
//! once the merged core slice exists.

/// Guest CPU state. Layout mirrors `Cpu` in `src/tl.h:61` field-for-field:
/// C `N/Z/C/V` become `n/z/c/v_flag`, and the NEON file `v[32][2]` becomes
/// `v_regs` (unused by this slice, kept so the local type stays complete).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v_flag: bool,
    pub v_regs: [[u64; 2]; 32],
}

/// Result of attempting one of this slice's instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DpShiftOutcome {
    /// Decoded and executed; `cpu.pc` advanced by 4 (C: `cpu.pc = next`).
    Executed,
    /// Mask did not match; nothing was read or written.
    NotMatched,
    /// Mask matched but encoding is undefined (ADD/SUB shifted, shift==3).
    /// C jumps to `undef:` before any register/flag/`pc` side effect.
    Undefined,
}

/// C `get_reg` (`interp.c:5`): register 31 is SP when `use_sp`, else XZR (0);
/// a 32-bit read zero-extends the low half of the stored 64-bit register.
pub fn get_reg(cpu: &Cpu, r: u32, sf: bool, use_sp: bool) -> u64 {
    if r == 31 {
        return if use_sp { cpu.sp } else { 0 };
    }
    let v = cpu.x[r as usize];
    if sf {
        v
    } else {
        v as u32 as u64
    }
}

/// C `set_reg` (`interp.c:6`): register 31 writes SP only when `use_sp`
/// (otherwise XZR — the write is discarded); a 32-bit write zero-extends.
pub fn set_reg(cpu: &mut Cpu, r: u32, sf: bool, use_sp: bool, v: u64) {
    if r == 31 {
        if use_sp {
            cpu.sp = v;
        }
        return;
    }
    cpu.x[r as usize] = if sf { v } else { v as u32 as u64 };
}

/// C `mask_sz` (`interp.c:7`).
pub fn mask_sz(sf: bool) -> u64 {
    if sf {
        u64::MAX
    } else {
        0xFFFF_FFFF
    }
}

/// C `set_nz` (`interp.c:8`): sets only N and Z.
pub fn set_nz(cpu: &mut Cpu, r: u64, sf: bool) {
    let r = r & mask_sz(sf);
    cpu.z = r == 0;
    cpu.n = if sf { (r >> 63) != 0 } else { ((r >> 31) & 1) != 0 };
}

/// C `do_add` (`interp.c:9-18`). Operands and result are masked to the
/// operand size first; wrapping arithmetic matches C's unsigned wrap.
pub fn do_add(cpu: &mut Cpu, a: u64, b: u64, sf: bool, set_flags: bool, is_sub: bool) -> u64 {
    let m = mask_sz(sf);
    let a = a & m;
    let b = b & m;
    let r = (if is_sub {
        a.wrapping_sub(b)
    } else {
        a.wrapping_add(b)
    }) & m;
    if set_flags {
        cpu.c = if is_sub { a >= b } else { r < a };
        let sign_bit = if sf { 63 } else { 31 };
        let sa = ((a >> sign_bit) & 1) != 0;
        let sb = ((b >> sign_bit) & 1) != 0;
        let sr = ((r >> sign_bit) & 1) != 0;
        cpu.v_flag = if is_sub {
            sa != sb && sr != sa
        } else {
            sa == sb && sr != sa
        };
        set_nz(cpu, r, sf);
    }
    r
}

/// C `sext` (`src/tl.h:35`), bit-for-bit. Like the C, the caller passes a
/// value already masked to `bits` wide (all callers in this slice do).
pub fn sext(v: u64, bits: u32) -> u64 {
    debug_assert!(bits >= 1);
    if bits >= 64 {
        v
    } else {
        let m = 1u64 << (bits - 1);
        (v ^ m).wrapping_sub(m)
    }
}

// Decode masks/values, transcribed from the C conditions at interp.c:222,
// 233 and 247.
//
// MASK CAVEAT (the fixed shift-field mask — do not "widen" it): the
// ADD/SUB shifted-register mask is 0x1F20_0000. It deliberately *excludes*
// bits 23-22 (the shift type), so LSL/LSR/ASR (00/01/10) all match here and
// the handler range-checks the type, sending 11 (ROR, not an ADD/SUB
// shifted encoding) to `undef`. It *includes* bit 21 == 0, which is what
// keeps the extended-register form (bit 21 == 1, mask 0x1FE0_0000) out of
// this decoder. Putting the shift field into this mask would wrongly
// decode only LSL and drop the other forms to fall-through/undef.
pub const ADD_SUB_SHIFTED_MASK: u32 = 0x1F20_0000;
pub const ADD_SUB_SHIFTED_VALUE: u32 = 0x0B00_0000;
pub const ADD_SUB_EXTENDED_MASK: u32 = 0x1FE0_0000;
pub const ADD_SUB_EXTENDED_VALUE: u32 = 0x0B20_0000;
pub const LOGICAL_SHIFTED_MASK: u32 = 0x1F00_0000;
pub const LOGICAL_SHIFTED_VALUE: u32 = 0x0A00_0000;

pub fn is_add_sub_shifted(insn: u32) -> bool {
    insn & ADD_SUB_SHIFTED_MASK == ADD_SUB_SHIFTED_VALUE
}

pub fn is_add_sub_extended(insn: u32) -> bool {
    insn & ADD_SUB_EXTENDED_MASK == ADD_SUB_EXTENDED_VALUE
}

pub fn is_logical_shifted(insn: u32) -> bool {
    insn & LOGICAL_SHIFTED_MASK == LOGICAL_SHIFTED_VALUE
}

/// ADD/SUB shifted register (`interp.c:222-231`).
///
/// Field layout: sf:31 op:30 S:29 `01011` shift:23-22 (excluded from mask,
/// see caveat above) 0:21 Rm:20-16 imm6:15-10 Rn:9-5 Rd:4-0. shift==3 is
/// undefined for this form — unlike the logical form below, there is no
/// ROR variant — and is reported before any side effect, as in C.
pub fn exec_add_sub_shifted(cpu: &mut Cpu, insn: u32) -> DpShiftOutcome {
    if !is_add_sub_shifted(insn) {
        return DpShiftOutcome::NotMatched;
    }
    let sf = ((insn >> 31) & 1) != 0;
    let sub = ((insn >> 30) & 1) != 0;
    let set_flags = ((insn >> 29) & 1) != 0; // C: S
    let shift = (insn >> 22) & 3;
    let rm = (insn >> 16) & 31;
    let mut amt = (insn >> 10) & 0x3F;
    let rn = (insn >> 5) & 31;
    let rd = insn & 31;

    // Rm is read with use_sp=false (register 31 is XZR, never SP).
    let mut b = get_reg(cpu, rm, sf, false);
    if !sf {
        amt &= 31;
    }
    match shift {
        0 => b = b.wrapping_shl(amt), // LSL
        1 => b = b.wrapping_shr(amt), // LSR
        2 => {
            // C: b = (uint64_t)((int64_t)(sf ? b : (uint32_t)b) >> amt)
            // Quirk preserved: at 32 bits the (uint32_t) is *zero*-extended
            // to int64_t (not sign-extended from bit 31), so this C "ASR"
            // drops the sign fill the architecture requires. See TODO.
            let signed = if sf { b as i64 } else { (b as u32) as i64 };
            b = signed.wrapping_shr(amt) as u64;
        }
        _ => return DpShiftOutcome::Undefined, // shift == 3: C `goto undef`
    }
    // Rn/Rd use SP for register 31; ADDS/SUBS with Rd==31 is a compare
    // (flags set by do_add, result write suppressed), exactly as in C.
    let r = do_add(cpu, get_reg(cpu, rn, sf, true), b, sf, set_flags, sub);
    if !(set_flags && rd == 31) {
        set_reg(cpu, rd, sf, true, r);
    }
    cpu.pc = cpu.pc.wrapping_add(4);
    DpShiftOutcome::Executed
}

/// ADD/SUB extended register (`interp.c:233-245`).
///
/// Field layout: sf:31 op:30 S:29 `01011` `001` Rm:20-16 option:15-13
/// imm3:12-10 Rn:9-5 Rd:4-0. Rm is taken as the full stored 64-bit register
/// (`cpu.x[rm]`, register 31 reads 0) and only then truncated/extended per
/// `option` — it is *not* read through `get_reg`, so `sf` does not apply to
/// the Rm read. All eight `option` values are defined (3 and 7 pass the
/// full register through unmodified, as in C).
pub fn exec_add_sub_extended(cpu: &mut Cpu, insn: u32) -> DpShiftOutcome {
    if !is_add_sub_extended(insn) {
        return DpShiftOutcome::NotMatched;
    }
    let sf = ((insn >> 31) & 1) != 0;
    let sub = ((insn >> 30) & 1) != 0;
    let set_flags = ((insn >> 29) & 1) != 0; // C: S
    let rm = (insn >> 16) & 31;
    let opt = (insn >> 13) & 7;
    let amt = (insn >> 10) & 7;
    let rn = (insn >> 5) & 31;
    let rd = insn & 31;

    let raw = if rm == 31 { 0 } else { cpu.x[rm as usize] };
    let mut b = match opt {
        0 => raw & 0xFF,               // UXTB
        1 => raw & 0xFFFF,             // UXTH
        2 => raw & 0xFFFF_FFFF,        // UXTW
        3 => raw,                      // LSL (UXTX)
        4 => sext(raw & 0xFF, 8),      // SXTB
        5 => sext(raw & 0xFFFF, 16),   // SXTH
        6 => sext(raw & 0xFFFF_FFFF, 32), // SXTW
        _ => raw,                      // 7: SXTX
    };
    b = b.wrapping_shl(amt);
    let r = do_add(cpu, get_reg(cpu, rn, sf, true), b, sf, set_flags, sub);
    if !(set_flags && rd == 31) {
        set_reg(cpu, rd, sf, true, r);
    }
    cpu.pc = cpu.pc.wrapping_add(4);
    DpShiftOutcome::Executed
}

/// Logical shifted register (`interp.c:247-258`): AND/ORR/EOR/ANDS.
///
/// Field layout: sf:31 opc:30-29 `01010` shift:23-22 N:21 Rm:20-16
/// imm6:15-10 Rn:9-5 Rd:4-0. Unlike ADD/SUB shifted, all four shift types
/// decode here (shift==3 is ROR) and register 31 is XZR for both register
/// operands and the destination. opc==3 (ANDS) computes `a & b` exactly
/// like AND in C, then sets N/Z and suppresses the Rd==31 write. The `neg`
/// bit (C `neg`, the N field) inverts the shifted Rm operand before the
/// logical operation (BIC/ORN/EON forms).
pub fn exec_logical_shifted(cpu: &mut Cpu, insn: u32) -> DpShiftOutcome {
    if !is_logical_shifted(insn) {
        return DpShiftOutcome::NotMatched;
    }
    let sf = ((insn >> 31) & 1) != 0;
    let opc = (insn >> 29) & 3;
    let shift = (insn >> 22) & 3;
    let neg = ((insn >> 21) & 1) != 0;
    let rm = (insn >> 16) & 31;
    let mut amt = (insn >> 10) & 0x3F;
    let rn = (insn >> 5) & 31;
    let rd = insn & 31;

    let mut b = get_reg(cpu, rm, sf, false);
    if !sf {
        amt &= 31;
    }
    match shift {
        0 => b = b.wrapping_shl(amt), // LSL
        1 => b = b.wrapping_shr(amt), // LSR
        2 => {
            // Same C ASR expression (and 32-bit zero-extension quirk) as
            // in the ADD/SUB shifted handler above.
            let signed = if sf { b as i64 } else { (b as u32) as i64 };
            b = signed.wrapping_shr(amt) as u64;
        }
        _ => {
            // shift == 3: ROR. C: a = amt % (sf ? 64 : 32);
            // b = a ? ((b >> a) | (b << (64 - a))) : b; if (!sf) b = (uint32_t)b;
            // Quirk preserved: the 32-bit form rotates in 64 bits and then
            // truncates, which drops the wrapped bits (effective LSR).
            let a_amt = amt % (if sf { 64 } else { 32 });
            if a_amt != 0 {
                b = b.wrapping_shr(a_amt) | b.wrapping_shl(64 - a_amt);
            }
            if !sf {
                b = b as u32 as u64;
            }
        }
    }
    if neg {
        b = !b;
    }
    let a = get_reg(cpu, rn, sf, false);
    let mut res = match opc {
        0 => a & b, // AND
        1 => a | b, // ORR
        2 => a ^ b, // EOR
        _ => a & b, // 3: ANDS (C computes a&b, then sets flags below)
    };
    res &= mask_sz(sf);
    if opc == 3 {
        set_nz(cpu, res, sf);
        if rd != 31 {
            set_reg(cpu, rd, sf, false, res);
        }
    } else {
        set_reg(cpu, rd, sf, false, res);
    }
    cpu.pc = cpu.pc.wrapping_add(4);
    DpShiftOutcome::Executed
}

/// Try this slice's three forms in the C interpreter's order
/// (`interp.c:222`, then 233, then 247). The masks are in fact disjoint
/// (extended has bit 21 set where shifted requires 0; logical differs in
/// bit 24), but the order is kept so an `Undefined` shifted encoding stops
/// here exactly like the C `goto undef` instead of falling through.
pub fn exec_dp_shift(cpu: &mut Cpu, insn: u32) -> DpShiftOutcome {
    match exec_add_sub_shifted(cpu, insn) {
        DpShiftOutcome::NotMatched => {}
        done => return done,
    }
    match exec_add_sub_extended(cpu, insn) {
        DpShiftOutcome::NotMatched => {}
        done => return done,
    }
    exec_logical_shifted(cpu, insn)
}

// C-ABI return codes for the shim below (kept distinct from the C `undef`
// exit code 126, which the eventual caller maps `Undefined` to).
pub const DP_SHIFT_EXECUTED: i32 = 1;
pub const DP_SHIFT_NOT_MATCHED: i32 = 0;
pub const DP_SHIFT_UNDEFINED: i32 = -1;
pub const DP_SHIFT_NULL_CPU: i32 = -2;

/// C-ABI entry point for a not-yet-merged core: decode/execute one
/// instruction against caller-owned `Cpu` state (in C, the
/// `_Thread_local Cpu cpu` global, `src/tl.h:62`).
///
/// # Safety
/// `cpu` must be null or point to a valid, exclusively borrowed
/// [`Cpu`] for the duration of the call (the C global is thread-local,
/// so call on the owning thread).
#[no_mangle]
pub extern "C" fn tl_exec_dp_shift03(cpu: *mut Cpu, insn: u32) -> i32 {
    if cpu.is_null() {
        return DP_SHIFT_NULL_CPU;
    }
    // SAFETY: non-null and, per this function's contract, exclusively
    // borrowed for the call; no other reference aliases it meanwhile.
    let cpu = unsafe { &mut *cpu };
    match exec_dp_shift(cpu, insn) {
        DpShiftOutcome::Executed => DP_SHIFT_EXECUTED,
        DpShiftOutcome::NotMatched => DP_SHIFT_NOT_MATCHED,
        DpShiftOutcome::Undefined => DP_SHIFT_UNDEFINED,
    }
}
